//! Encore firmware — main entry point for the Harman Kardon Invoke community firmware.
//!
//! Initializes hardware (MCU, DAC, DSP, IO expander), starts subsystems
//! (audio, Spotify, Bluetooth, Wyoming, web server, network), and runs
//! the WebSocket command dispatch loop.

// Works around rustc 1.93.1 ICE in check_mod_deathness on cross-compile.
#![allow(dead_code)]

mod audio;
#[cfg(target_os = "linux")]
mod bluetooth;
mod crashlog;
#[cfg(target_os = "linux")]
mod debug;
mod debugger;
mod esphome;
mod group;
#[cfg(target_os = "linux")]
mod homeassistant;
#[cfg(target_os = "linux")]
mod led;
mod manager;
#[cfg(target_os = "linux")]
mod mcu;
#[cfg(target_os = "linux")]
mod network;
#[cfg(target_os = "linux")]
mod sendspin;
#[cfg(target_os = "linux")]
mod sense;
#[cfg(target_os = "linux")]
mod spotify;
mod subsystem;
mod voice;
#[cfg(target_os = "linux")]
mod vpn;
mod wakeword;
#[cfg(target_os = "linux")]
mod watchdog;
#[cfg(target_os = "linux")]
mod web;
mod wyoming;

use manager::SubsystemManager;
use tracing::info;
#[cfg(target_os = "linux")]
use tracing::warn;

/// Local-time formatter for tracing logs.
/// Uses libc::localtime_r (thread-safe) to read /etc/localtime.
#[cfg(target_os = "linux")]
struct LocalTime;

#[cfg(target_os = "linux")]
impl tracing_subscriber::fmt::time::FormatTime for LocalTime {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        #[allow(deprecated)]
        let secs = now.as_secs() as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe { libc::localtime_r(&secs, &mut tm) };
        write!(
            w,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
        )
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    // Record uncaught panics (with file:line) durably before anything else runs.
    #[cfg(target_os = "linux")]
    crashlog::install_panic_hook(std::path::PathBuf::from("/lsync/encore"));

    // On Linux, create the WebSocket broadcast channel BEFORE tracing init
    // so the log layer can capture all events from the start.
    #[cfg(target_os = "linux")]
    let ws_tx = {
        use tracing_subscriber::filter::LevelFilter;
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        use tracing_subscriber::Layer as _;

        let (ws_tx, _ws_rx) = tokio::sync::broadcast::channel::<String>(256);

        let (log_layer, log_rx) = web::log_layer::WsBroadcastLayer::new();
        web::log_layer::spawn_log_broadcaster(log_rx, ws_tx.clone());

        // Persistent file log to /lsync/encore/encore.log (survives watchdog reboot).
        // RotatingWriter caps the active log and rotates to encore.log.prev, so a
        // chatty run can never fill the ~123 MB /lsync partition (which once blocked
        // OTA / crash-recovery staging). Combined footprint stays under 2x the cap.
        // Preserve the previous run's log (the one that may have crashed) as
        // encore.log.prev before starting a fresh log for this run.
        if let Err(e) = crashlog::rotate_log(std::path::Path::new("/lsync/encore/encore.log")) {
            eprintln!("Warning: could not rotate encore.log: {}", e);
        }
        let file_layer = match crashlog::RotatingWriter::new(
            std::path::PathBuf::from("/lsync/encore/encore.log"),
            crashlog::LOG_MAX_BYTES,
        ) {
            Ok(writer) => Some(
                tracing_subscriber::fmt::layer()
                    .with_timer(LocalTime)
                    .with_ansi(false)
                    .with_writer(std::sync::Mutex::new(writer))
                    .with_filter(LevelFilter::INFO),
            ),
            Err(e) => {
                eprintln!("Warning: could not open /lsync/encore/encore.log: {}", e);
                None
            }
        };

        // The file_layer is the single INFO sink. We deliberately do NOT add a
        // stdout fmt layer: the supervisor redirects stdout/stderr to encore.log,
        // but it opens that fd before we rotate at startup, so a stdout layer's
        // events land in the (renamed) .prev inode and grow it without bound —
        // exactly what filled /lsync. stderr (panics, eprintln warnings) still
        // reaches the supervisor for a crash trail; the dashboard reads logs via
        // the WS log_layer, not stdout.
        //
        // Both remaining layers filter to INFO+ so the registry sets the global
        // max to INFO — TRACE/DEBUG events are never even created. This is
        // critical on the dual-core Cortex-A7: without this filter, tokio/
        // hyper/rustls TRACE events caused 100% CPU and a watchdog reboot.
        tracing_subscriber::registry()
            .with(log_layer.with_filter(LevelFilter::INFO))
            .with(file_layer)
            .init();

        ws_tx
    };

    #[cfg(not(target_os = "linux"))]
    tracing_subscriber::fmt::init();

    info!("Encore v{} starting", encore_common::VERSION);

    // Check if supervisor flagged safe mode (OTA binary crashed, running fallback)
    #[cfg(target_os = "linux")]
    let safe_mode = std::fs::read_to_string("/lsync/encore/safe_mode")
        .map(|s| s.trim() == "1")
        .unwrap_or(false);
    #[cfg(not(target_os = "linux"))]
    let safe_mode = false;

    // Detect boot source from /proc/self/exe symlink
    #[cfg(target_os = "linux")]
    let boot_source = std::fs::read_link("/proc/self/exe")
        .ok()
        .and_then(|p| {
            p.to_str().map(|s| {
                match s {
                    "/lsync/encore/encore_next" => "next",
                    "/lsync/encore/encore" => "lsync",
                    "/usr/bin/encore" => "rootfs",
                    _ => "unknown",
                }
                .to_string()
            })
        })
        .unwrap_or_else(|| "unknown".to_string());
    #[cfg(not(target_os = "linux"))]
    let boot_source = "dev".to_string();

    if safe_mode {
        info!("SAFE MODE: running fallback binary (OTA binary crashed)");
    }
    info!("Boot source: {}", boot_source);

    #[allow(unused_mut)]
    let mut mgr = SubsystemManager::new();
    #[cfg(target_os = "linux")]
    mgr.set_ws_tx(ws_tx.clone());
    let shutdown = mgr.shutdown_handle();
    let mut shutdown_rx = mgr.shutdown_handle().subscribe();

    // Signal handler — sends shutdown on first Ctrl+C
    tokio::spawn(async move {
        tokio::signal::ctrl_c().await.ok();
        info!("Received shutdown signal");
        let _ = shutdown.send(());
    });

    #[cfg(target_os = "linux")]
    {
        use std::sync::Arc;
        use std::time::Duration;
        use tokio::sync::mpsc;

        // ── MCU (I2C hardware driver, shared with LED subsystem) ──
        let mcu = match mcu::Mcu::open() {
            Ok(mut m) => {
                info!("MCU: opened I2C bus");
                if let Err(e) = m.init() {
                    warn!("MCU: init failed ({}), continuing anyway", e);
                }
                Some(Arc::new(std::sync::Mutex::new(m)))
            }
            Err(e) => {
                warn!("MCU: failed to open ({}), LED subsystem disabled", e);
                None
            }
        };

        // ── Prepare web dashboard channels ──
        // ws_tx was created above (before tracing init) so the log layer
        // can broadcast from the very first event.
        let ap_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (network_cmd_tx, network_cmd_rx) = mpsc::channel::<network::NetworkCmd>(32);
        let (voice_sub_cmd_tx, voice_sub_cmd_rx) = mpsc::channel::<voice::VoiceSubsystemCmd>(16);
        let mut web = web::WebSubsystem::new(None);
        web.set_ws_tx(ws_tx.clone());
        web.set_ap_active(ap_active.clone());
        web.set_safe_mode(safe_mode);
        web.set_boot_source(boot_source.clone());
        web.set_voice_cmd_tx(voice_sub_cmd_tx.clone());
        web.set_network_cmd_tx(network_cmd_tx.clone());
        let debug_state = Arc::new(debug::DebugState::new());
        web.set_debug_state(debug_state);
        let client_rx = web.take_client_rx();
        let status_rx = mgr.take_status_rx();
        web.set_status_rx(status_rx);

        // LED command channel — created early so the audio and network subsystems can
        // drive the ring (mic-mute indicator, wifi-setup feedback) before the
        // LedSubsystem itself is started (it takes led_rx further down). Only present
        // when the MCU is available.
        let (led_tx, led_rx): (
            Option<mpsc::Sender<led::LedCmd>>,
            Option<mpsc::Receiver<led::LedCmd>>,
        ) = if mcu.is_some() {
            let (tx, rx) = mpsc::channel::<led::LedCmd>(32);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        // ── Audio subsystem (mixer thread + hardware init) ──
        let (audio_cmd_tx, audio_cmd_rx) = mpsc::channel::<audio::subsystem::AudioCmd>(32);
        let mut audio = audio::subsystem::AudioSubsystem::new(audio_cmd_rx);
        audio.set_ws_tx(ws_tx.clone());
        if let Some(ref tx) = led_tx {
            audio.set_led_tx(tx.clone());
        }
        {
            let cfg = encore_common::config::EncoreConfigFile::load(std::path::Path::new(
                "/lsync/encore/config.toml",
            ))
            .unwrap_or_default();
            audio.apply_power_config(&cfg.audio);
            audio.apply_eq_config(&cfg.eq);
            audio.apply_drc_config(&cfg.drc);
        }

        // Create MixerSlots for each audio consumer BEFORE starting audio subsystem
        let spotify_slot = audio.add_source().slot;
        let spotify_slot_btn = spotify_slot.clone();
        let bt_slot = audio.add_source().slot;
        let wyoming_slot = audio.add_source().slot;
        // Mark Wyoming as the voice/TTS source so the mixer ducks music while it plays.
        wyoming_slot.set_voice(true);
        let network_slot = audio.add_source().slot; // group follower writes here
        let sendspin_slot = audio.add_source().slot;

        // Network tap: mixer writes post-EQ/DRC audio here when active (leader reads)
        let network_tap = crate::audio::mixer::MixerSlot::new();
        let tap_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
        audio.set_network_tap(
            network_tap.clone(),
            tap_active.clone(),
            network_slot.clone(),
        );

        // Create capture consumers for mic audio (16kHz mono S16 from DSP left channel)
        let wyoming_mic = audio.add_capture_consumer(audio::capture::CaptureChannel::Left);
        let wakeword_mic = audio.add_capture_consumer(audio::capture::CaptureChannel::Left);

        // Mic monitor consumers (one per beamformed channel for VU meters)
        let mic_monitor_l = audio.add_capture_consumer(audio::capture::CaptureChannel::Left);
        let mic_monitor_r = audio.add_capture_consumer(audio::capture::CaptureChannel::Right);
        // Acoustic-sense consumer + playback-idle gate flag (must be grabbed before
        // the audio subsystem starts, like the other capture consumers).
        let sense_mic = audio.add_capture_consumer(audio::capture::CaptureChannel::Left);
        let playback_flag = audio.playback_active_flag();
        let mic_test_active = audio.mic_test_flag();
        let thermal_flag = audio.thermal_flag();
        let audio_mic_muted = audio.mic_muted_flag();

        mgr.start(Box::new(audio));

        // ── Thermal protection ──
        // Stock device_auto_recovery.sh rebooted the speaker on overheat. We take the
        // gentler, recoverable action: mute the amp (the main heat source) on sustained
        // overheat and unmute once it cools. No auto-reboot, which avoids a boot loop if
        // a sensor read is bad (read_temperature_mc already range-checks the value).
        {
            let audio_tx = audio_cmd_tx.clone();
            let throttle = thermal_flag;
            tokio::spawn(async move {
                // ponytail: stock thresholds (90/95C). Raise CRIT_C if the sealed
                // enclosure idles hot; CLEAR_C gives hysteresis so it will not flap.
                const WARN_C: i32 = 90;
                const CRIT_C: i32 = 95;
                const CLEAR_C: i32 = 85;
                let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
                loop {
                    ticker.tick().await;
                    let Some(mc) = web::api::read_temperature_mc() else {
                        continue;
                    };
                    let c = mc / 1000;
                    let protecting = throttle.load(std::sync::atomic::Ordering::Relaxed);
                    if !protecting && c >= CRIT_C {
                        tracing::warn!(
                            "Thermal: SoC {}C >= {}C, muting amp to protect hardware",
                            c,
                            CRIT_C
                        );
                        throttle.store(true, std::sync::atomic::Ordering::Relaxed);
                        let _ = audio_tx.try_send(audio::subsystem::AudioCmd::Mute);
                    } else if protecting && c <= CLEAR_C {
                        info!("Thermal: SoC {}C back under {}C, unmuting", c, CLEAR_C);
                        throttle.store(false, std::sync::atomic::Ordering::Relaxed);
                        let _ = audio_tx.try_send(audio::subsystem::AudioCmd::Unmute);
                    } else if !protecting && c >= WARN_C {
                        tracing::warn!("Thermal: SoC temperature {}C (warn at {}C)", c, WARN_C);
                    }
                }
            });
        }

        // ── Mic monitor task (computes levels from capture, sends to dashboard) ──
        {
            let ws_tx_mic = ws_tx.clone();
            let active = mic_test_active;
            let mut left_rx = mic_monitor_l.rx;
            let mut right_rx = mic_monitor_r.rx;
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        Some(l_chunk) = left_rx.recv() => {
                            if !active.load(std::sync::atomic::Ordering::Relaxed) { continue; }
                            let r_chunk = right_rx.try_recv().ok();
                            let (l_rms, l_peak) = mic_compute_levels(&l_chunk);
                            let (r_rms, r_peak) = r_chunk.map(|c| mic_compute_levels(&c)).unwrap_or((0.0, 0.0));
                            let msg = encore_common::protocol::ServerMsg::MicLevels {
                                left_rms: l_rms, right_rms: r_rms,
                                left_peak: l_peak, right_peak: r_peak,
                            };
                            let _ = ws_tx_mic.send(serde_json::to_string(&msg).unwrap_or_default());
                        }
                        Some(_) = right_rx.recv() => { /* drain R when L hasn't arrived */ }
                        else => break,
                    }
                }
            });
        }

        // ── Watchdog (feeds both Linux /dev/watchdog AND MCU I2C heartbeat) ──
        let mut wdt = watchdog::WatchdogSubsystem::new();
        if let Some(ref mcu) = mcu {
            wdt.set_mcu(mcu.clone());
        }
        mgr.start(Box::new(wdt));

        // ── Resolve group peer_id early (before mDNS starts advertising) ──
        let group_peer_id = {
            let cfg = encore_common::config::EncoreConfigFile::load(std::path::Path::new(
                "/lsync/encore/config.toml",
            ))
            .unwrap_or_default();
            cfg.group.peer_id.clone().unwrap_or_else(|| {
                let id = format!(
                    "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
                    rand_u32(),
                    rand_u16(),
                    rand_u16(),
                    rand_u16(),
                    rand_u48()
                );
                let mut save_cfg = cfg;
                save_cfg.group.peer_id = Some(id.clone());
                let _ = save_cfg.save(std::path::Path::new("/lsync/encore/config.toml"));
                id
            })
        };

        // ── Network ──
        let mdns_services = {
            let cfg = encore_common::config::EncoreConfigFile::load(std::path::Path::new(
                "/lsync/encore/config.toml",
            ))
            .unwrap_or_default();
            let group_txt = group::discovery::format_txt_records(
                &group_peer_id,
                &cfg.group.group_name,
                match cfg.group.channel.as_str() {
                    "left" => group::wire::ChannelAssignment::Left,
                    "right" => group::wire::ChannelAssignment::Right,
                    _ => group::wire::ChannelAssignment::Stereo,
                },
            );
            let mut services = vec![
                network::mdns::MdnsService {
                    service_type: "_encore._tcp".into(),
                    instance_name: cfg.device.name.clone(),
                    port: 80,
                    txt: vec!["VERSION=1.0".into()],
                },
                network::mdns::MdnsService {
                    service_type: "_spotify-connect._tcp".into(),
                    instance_name: cfg.device.name.clone(),
                    port: spotify::ZEROCONF_PORT,
                    txt: vec!["VERSION=1.0".into(), "CPath=/".into()],
                },
                network::mdns::MdnsService {
                    service_type: "_encore-group._tcp".into(),
                    instance_name: cfg.device.name.clone(),
                    port: group::peer::GROUP_PORT,
                    txt: group_txt,
                },
            ];
            if cfg.sendspin.enabled {
                let port = if cfg.sendspin.port == 0 {
                    sendspin::DEFAULT_PORT
                } else {
                    cfg.sendspin.port
                };
                services.push(network::mdns::MdnsService {
                    service_type: "_sendspin._tcp".into(),
                    instance_name: cfg.device.name.clone(),
                    port,
                    txt: vec![
                        format!("path={}", sendspin::WS_PATH),
                        format!("name={}", cfg.device.name),
                    ],
                });
            }
            let voice_spec = voice_mdns_spec_for_config(&cfg);
            let hostname = network::sanitize_hostname(&cfg.device.name);
            if let Some(voice_svc) = network::build_voice_mdns_service(&voice_spec, &hostname) {
                services.push(voice_svc);
            }
            services
        };
        // Discovery channels: mDNS → forwarding task → group subsystem
        let (mdns_discovery_tx, mut mdns_discovery_rx) =
            mpsc::channel::<network::mdns::MdnsDiscovery>(32);
        let (group_discovery_tx, group_discovery_rx) =
            mpsc::channel::<group::discovery::DiscoveryEvent>(32);

        // Forward mDNS discoveries to group-compatible type
        tokio::spawn(async move {
            while let Some(disc) = mdns_discovery_rx.recv().await {
                let _ = group_discovery_tx.try_send(group::discovery::DiscoveryEvent {
                    peer_id: disc.peer_id,
                    name: disc.name,
                    address: disc.address,
                    port: disc.port,
                    group_name: disc.group_name,
                    channel: disc.channel,
                });
            }
        });

        let mut net_sub = network::NetworkSubsystem::new(
            Some(ws_tx.clone()),
            Some(network_cmd_rx),
            ap_active.clone(),
            mdns_services,
        );
        web.set_wifi_result_cache(net_sub.wifi_result_cache());
        web.set_network_state_cache(net_sub.network_state_cache());
        net_sub.set_discovery(mdns_discovery_tx, group_peer_id.clone());
        if let Some(ref tx) = led_tx {
            net_sub.set_led_tx(tx.clone());
        }
        mgr.start(Box::new(net_sub));

        // ── VPN (WireGuard tunnel) ──
        {
            let cfg = encore_common::config::EncoreConfigFile::load(std::path::Path::new(
                "/lsync/encore/config.toml",
            ))
            .unwrap_or_default();
            if cfg.vpn.enabled && cfg.vpn.private_key.is_some() {
                mgr.start(Box::new(vpn::VpnSubsystem::new(cfg.vpn)));
            } else {
                info!("VPN: disabled or not configured, skipping");
            }
        }

        // ── Web dashboard ──
        mgr.start(Box::new(web));

        // ── Spotify + BT command channels (created early for group wiring) ──
        let (spotify_cmd_tx, spotify_cmd_rx) = mpsc::channel(8);
        let (bt_cmd_tx, bt_cmd_rx) = mpsc::channel(8);

        // ── Group (multi-speaker sync) ──
        let (group_cmd_tx, group_cmd_rx) = mpsc::channel::<group::GroupCmd>(32);

        // Suspend channels: group → audio sources (true = suspend, false = resume).
        // watch, not mpsc: the group signals the *latest* desired state and must
        // never block on a source that isn't draining (idle Spotify / a busy
        // Wyoming session) — a blocking send there would wedge the group loop.
        let (spotify_suspend_tx, spotify_suspend_rx) = tokio::sync::watch::channel(false);
        let (bt_suspend_tx, bt_suspend_rx) = tokio::sync::watch::channel(false);
        let (wyoming_suspend_tx, wyoming_suspend_rx) = tokio::sync::watch::channel(false);
        let (sendspin_suspend_tx, sendspin_suspend_rx) = tokio::sync::watch::channel(false);
        // Mesh signal: group → BT (advertised name + coordinator-only
        // discoverability when meshed).
        let (bt_name_tx, bt_name_rx) = mpsc::channel::<group::BtMeshSignal>(8);

        let group_vol_sync_rx: Option<mpsc::Receiver<u8>>;
        {
            let cfg = encore_common::config::EncoreConfigFile::load(std::path::Path::new(
                "/lsync/encore/config.toml",
            ))
            .unwrap_or_default();

            let channel = match cfg.group.channel.as_str() {
                "left" => group::wire::ChannelAssignment::Left,
                "right" => group::wire::ChannelAssignment::Right,
                _ => group::wire::ChannelAssignment::Stereo,
            };

            let mut group_sub = group::GroupSubsystem::new(
                group_peer_id.clone(),
                cfg.device.name.clone(),
                cfg.group.group_name.clone(),
                channel,
                cfg.group.enabled,
                network_slot.clone(),
                network_tap.clone(),
                tap_active.clone(),
                group_cmd_rx,
                cfg.group.peers.clone(),
                cfg.group.party_mode,
            );
            group_sub.set_ws_tx(ws_tx.clone());
            group_sub.set_spotify_tx(spotify_cmd_tx.clone());
            group_sub.set_discovery_rx(group_discovery_rx);
            // Volume sync: group sends u8 → forward to audio subsystem (spawned after led_tx exists)
            let (vol_sync_tx, vol_sync_rx) = mpsc::channel::<u8>(8);
            group_sub.set_volume_tx(vol_sync_tx);
            group_vol_sync_rx = Some(vol_sync_rx);
            group_sub.add_suspend_tx(spotify_suspend_tx);
            group_sub.add_suspend_tx(bt_suspend_tx);
            group_sub.add_suspend_tx(wyoming_suspend_tx);
            group_sub.add_suspend_tx(sendspin_suspend_tx);
            // BT mesh: the group tells the BT subsystem the mesh name to advertise.
            group_sub.set_bt_name_tx(bt_name_tx);
            group_sub.set_mesh_enabled(cfg.bluetooth.mesh_enabled);

            // Spotify-zone signal: group decides (advertise, zone_name); forward it
            // to the network subsystem as a NetworkCmd. Mirrors the mDNS→group
            // forwarder above. Keeps GroupSubsystem free of cfg(linux) network types.
            let (zone_tx, mut zone_rx) = mpsc::channel::<(bool, String)>(4);
            group_sub.set_zone_tx(zone_tx);
            {
                let net_tx = network_cmd_tx.clone();
                tokio::spawn(async move {
                    while let Some((advertise, name)) = zone_rx.recv().await {
                        let _ = net_tx
                            .try_send(network::NetworkCmd::SetSpotifyZone { advertise, name });
                    }
                });
            }

            mgr.start(Box::new(group_sub));
        }

        let (sendspin_cmd_tx, sendspin_cmd_rx) = mpsc::channel::<sendspin::SendspinCmd>(16);

        // ── Music source arbitration ("last-source-wins") ──
        // When one music source starts playing, pause other active music sources
        // so Bluetooth, Spotify, and Sendspin never play over each other. Voice
        // (Wyoming) is unaffected and continues to duck whichever music source is active.
        let (source_started_tx, mut source_started_rx) = mpsc::channel::<&'static str>(8);
        {
            let spotify_tx_arb = spotify_cmd_tx.clone();
            let bt_tx_arb = bt_cmd_tx.clone();
            let sendspin_tx_arb = sendspin_cmd_tx.clone();
            tokio::spawn(async move {
                use encore_common::protocol::{BtAction, SendspinAction, SpotifyAction};
                while let Some(source) = source_started_rx.recv().await {
                    match source {
                        "bluetooth" => {
                            info!("Audio focus: Bluetooth started — pausing Spotify & Sendspin");
                            let _ = spotify_tx_arb.try_send(SpotifyAction::Pause);
                            let _ = sendspin_tx_arb
                                .try_send(sendspin::SendspinCmd::Control(SendspinAction::Pause));
                        }
                        "spotify" => {
                            info!("Audio focus: Spotify started — pausing Bluetooth & Sendspin");
                            let _ = bt_tx_arb.try_send(BtAction::Transport {
                                key: "pause".into(),
                            });
                            let _ = sendspin_tx_arb
                                .try_send(sendspin::SendspinCmd::Control(SendspinAction::Pause));
                        }
                        "sendspin" => {
                            info!("Audio focus: Sendspin started — pausing Bluetooth & Spotify");
                            let _ = bt_tx_arb.try_send(BtAction::Transport {
                                key: "pause".into(),
                            });
                            let _ = spotify_tx_arb.try_send(SpotifyAction::Pause);
                        }
                        _ => {}
                    }
                }
            });
        }

        // ── Spotify Connect ──
        {
            let cfg = encore_common::config::EncoreConfigFile::load(std::path::Path::new(
                "/lsync/encore/config.toml",
            ))
            .unwrap_or_default();
            if cfg.spotify.enabled {
                let mut spotify_sub = spotify::SpotifySubsystem::new(
                    spotify_slot,
                    Some(cfg.device.name.clone()),
                    Some(spotify_cmd_rx),
                    Some(ws_tx.clone()),
                );
                spotify_sub.set_suspend_rx(spotify_suspend_rx);
                spotify_sub.set_group_tx(group_cmd_tx.clone());
                spotify_sub.set_source_started_tx(source_started_tx.clone());
                mgr.start(Box::new(spotify_sub));
            } else {
                info!("Spotify: disabled in config, skipping");
            }
        }

        // ── Bluetooth A2DP sink ──
        let bt_connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let cfg = encore_common::config::EncoreConfigFile::load(std::path::Path::new(
                "/lsync/encore/config.toml",
            ))
            .unwrap_or_default();
            if cfg.bluetooth.enabled {
                let mut bt_sub = bluetooth::BluetoothSubsystem::new(
                    bt_slot,
                    Some(cfg.device.name.clone()),
                    Some(bt_cmd_rx),
                    Some(ws_tx.clone()),
                );
                bt_sub.set_connected_flag(bt_connected.clone());
                bt_sub.set_latency_target_ms(cfg.bluetooth.latency_target_ms);
                bt_sub.set_suspend_rx(bt_suspend_rx);
                bt_sub.set_group_tx(group_cmd_tx.clone());
                bt_sub.set_source_started_tx(source_started_tx.clone());
                bt_sub.set_bt_name_rx(bt_name_rx);
                // AVRCP absolute volume: source's volume slider -> our master
                // volume, routed through the LED subsystem (the volume authority
                // that applies to audio, group, dashboard and the LED ring).
                if let Some(ref ltx) = led_tx {
                    let (avrcp_vol_tx, mut avrcp_vol_rx) = mpsc::channel::<u8>(8);
                    let ltx = ltx.clone();
                    tokio::spawn(async move {
                        while let Some(level) = avrcp_vol_rx.recv().await {
                            let _ = ltx.try_send(led::LedCmd::SetVolume(level));
                        }
                    });
                    bt_sub.set_avrcp_vol_tx(avrcp_vol_tx);
                }
                mgr.start(Box::new(bt_sub));
            } else {
                info!("Bluetooth: disabled in config, skipping");
            }
        }

        // ── Sendspin (Music Assistant synchronized audio player) ──
        // Always spawn the subsystem so toggling Sendspin on/off in the dashboard
        // takes effect live without a reboot (idles cleanly when disabled).
        let sendspin_playing = {
            let cfg = encore_common::config::EncoreConfigFile::load(std::path::Path::new(
                "/lsync/encore/config.toml",
            ))
            .unwrap_or_default();
            let mut ss_sub = sendspin::SendspinSubsystem::new(
                cfg.sendspin,
                cfg.device.name.clone(),
                cfg.audio.master_volume,
                sendspin_slot,
                Some(sendspin_cmd_rx),
            );
            let playing_flag = ss_sub.playing_flag();
            ss_sub.set_ws_tx(ws_tx.clone());
            ss_sub.set_suspend_rx(sendspin_suspend_rx);
            ss_sub.set_source_started_tx(source_started_tx);
            // Forward Sendspin server/command volume updates to Encore's volume authority.
            let (ss_vol_tx, mut ss_vol_rx) = mpsc::channel::<u8>(8);
            let led_tx_ss = led_tx.clone();
            let audio_tx_ss = audio_cmd_tx.clone();
            tokio::spawn(async move {
                while let Some(level) = ss_vol_rx.recv().await {
                    if let Some(ref ltx) = led_tx_ss {
                        let _ = ltx.try_send(led::LedCmd::SetVolume(level));
                    } else {
                        let _ = audio_tx_ss.try_send(audio::subsystem::AudioCmd::SetVolume(level));
                    }
                }
            });
            ss_sub.set_vol_tx(ss_vol_tx);
            mgr.start(Box::new(ss_sub));
            playing_flag
        };

        // ── LED ring ──
        let vol_step = {
            let cfg = encore_common::config::EncoreConfigFile::load(std::path::Path::new(
                "/lsync/encore/config.toml",
            ))
            .unwrap_or_default();
            cfg.audio.volume_ring_step
        };
        let button_rx = if let (Some(mcu), Some(led_rx)) = (mcu, led_rx) {
            let (button_tx, button_rx) = mpsc::channel::<led::ButtonAction>(32);
            let mut led_sub =
                led::LedSubsystem::new(led_rx, audio_cmd_tx.clone(), button_tx, mcu, vol_step);
            led_sub.set_ws_tx(ws_tx.clone());
            led_sub.set_group_tx(group_cmd_tx.clone());
            mgr.start(Box::new(led_sub));
            Some(button_rx)
        } else {
            None
        };

        // ── Group volume sync (deferred until led_tx exists) ──
        if let Some(mut vol_sync_rx) = group_vol_sync_rx {
            let led_tx_vol = led_tx.clone();
            let audio_tx_vol = audio_cmd_tx.clone();
            tokio::spawn(async move {
                while let Some(level) = vol_sync_rx.recv().await {
                    if let Some(ref tx) = led_tx_vol {
                        let _ = tx.try_send(led::LedCmd::SetVolume(level));
                    } else {
                        let _ = audio_tx_vol.try_send(audio::subsystem::AudioCmd::SetVolume(level));
                    }
                }
            });
        }

        // ── Voice satellite (ESPHome Native API or Wyoming, mutually exclusive) ──
        let voice_led_tx = led_tx.clone();

        // Voice session channels (VoiceCmd feedback from voice satellite → voice session)
        let (voice_cmd_tx, voice_cmd_rx) = mpsc::channel::<wakeword::VoiceCmd>(8);
        let (voice_event_tx, _voice_event_rx) = mpsc::channel::<wakeword::VoiceEvent>(8);

        let wyoming_interruptible = {
            let cfg = encore_common::config::EncoreConfigFile::load(std::path::Path::new(
                "/lsync/encore/config.toml",
            ))
            .unwrap_or_default();
            let runtime_cfg = voice_runtime_config_from_file(&cfg);
            let mut voice_sub = voice::VoiceSubsystem::new(
                runtime_cfg,
                wyoming_slot,
                Some(wyoming_mic),
                Some(voice_sub_cmd_rx),
                Some(voice_cmd_tx),
                voice_led_tx,
                Some(ws_tx.clone()),
                cfg.audio.master_volume,
            );
            let (voice_vol_tx, mut voice_vol_rx) = mpsc::channel::<u8>(8);
            let led_tx_voice_vol = led_tx.clone();
            let audio_tx_voice_vol = audio_cmd_tx.clone();
            tokio::spawn(async move {
                while let Some(level) = voice_vol_rx.recv().await {
                    if let Some(ref ltx) = led_tx_voice_vol {
                        let _ = ltx.try_send(led::LedCmd::SetVolume(level));
                    } else {
                        let _ = audio_tx_voice_vol
                            .try_send(audio::subsystem::AudioCmd::SetVolume(level));
                    }
                }
            });
            voice_sub.set_vol_tx(voice_vol_tx);
            let flag = voice_sub.interruptible_flag();
            voice_sub.set_suspend_rx(wyoming_suspend_rx);
            mgr.start(Box::new(voice_sub));
            flag
        };

        // Voice session task — wake word detection + session state machine
        {
            let led_tx_voice = led_tx.clone();
            let detector = Box::new(wakeword::detector::StubDetector);
            tokio::spawn(async move {
                wakeword::voice_session_task(
                    wakeword_mic,
                    voice_cmd_rx,
                    voice_event_tx,
                    led_tx_voice,
                    detector,
                )
                .await;
            });
        }

        // ── Acoustic sensing (optional — gated on [sense] enabled) ──
        // Channel to the HA bridge: the SenseSubsystem emits SenseUpdate, HA publishes
        // encore/<device>/sense/*. `sense_rx_for_ha` is only Some when sense is enabled,
        // so the HA bridge uses its safe `pending()` path otherwise.
        let (sense_device_name, sense_rx_for_ha) = {
            let cfg = encore_common::config::EncoreConfigFile::load(std::path::Path::new(
                "/lsync/encore/config.toml",
            ))
            .unwrap_or_default();
            let device_name = cfg.device.name.clone();
            let (sense_tx, sense_rx) = mpsc::channel::<sense::SenseUpdate>(32);
            let rx_for_ha = if cfg.sense.enabled {
                let mut sense_sub = sense::SenseSubsystem::new(
                    cfg.sense.clone(),
                    sense_mic,
                    playback_flag,
                    sense_tx,
                );
                if let Some(ref tx) = led_tx {
                    sense_sub.set_led_tx(tx.clone());
                }
                mgr.start(Box::new(sense_sub));
                Some(sense_rx)
            } else {
                info!("Sense: disabled in config, skipping");
                // Drop the unused capture handles so they don't warn.
                let _ = (sense_mic, playback_flag, sense_tx);
                None
            };
            (device_name, rx_for_ha)
        };

        // ── Home Assistant (optional — requires MQTT config) ──
        match load_ha_config() {
            Some((host, port, user, pass)) => {
                let (ha_tx, mut ha_rx) = mpsc::channel::<encore_common::protocol::ClientMsg>(32);
                let mut ha_sub =
                    homeassistant::HomeAssistantSubsystem::new(host, port, user, pass, Some(ha_tx));
                ha_sub.set_ws_rx(ws_tx.subscribe());
                if let Some(sense_rx) = sense_rx_for_ha {
                    ha_sub.set_sense_rx(sense_rx, &sense_device_name);
                }
                mgr.start(Box::new(ha_sub));
                // Forward HA commands into the main routing pipeline
                let audio_tx_ha = audio_cmd_tx.clone();
                let led_tx_ha = led_tx.clone();
                let spotify_tx_ha = spotify_cmd_tx.clone();
                let group_tx_ha = group_cmd_tx.clone();
                tokio::spawn(async move {
                    while let Some(msg) = ha_rx.recv().await {
                        use encore_common::protocol::ClientMsg;
                        match msg {
                            ClientMsg::SetMasterVolume(level) => {
                                if let Some(ref tx) = led_tx_ha {
                                    let _ = tx.try_send(led::LedCmd::SetVolume(level));
                                } else {
                                    let _ = audio_tx_ha
                                        .try_send(audio::subsystem::AudioCmd::SetVolume(level));
                                }
                            }
                            ClientMsg::SetLed(anim) => {
                                if let Some(ref tx) = led_tx_ha {
                                    let _ = tx.try_send(led::LedCmd::Animate(anim));
                                }
                            }
                            ClientMsg::SpotifyControl(action) => {
                                let _ = spotify_tx_ha.try_send(action);
                            }
                            // The HA discovery advertises a Group Mode switch and a
                            // Group Volume number; forward them like the WS router
                            // does (they were silently dropped by the _ => {} arm).
                            ClientMsg::SetGroupEnabled(enabled) => {
                                let _ = group_tx_ha.try_send(group::GroupCmd::SetEnabled(enabled));
                            }
                            ClientMsg::SetGroupVolume(vol) => {
                                let _ = group_tx_ha.try_send(group::GroupCmd::SetVolume(vol));
                            }
                            _ => {}
                        }
                    }
                });
            }
            None => {
                info!("HA: no MQTT config found, skipping HomeAssistant subsystem");
                // No HA bridge to publish sense updates — drop the receiver/name.
                let _ = (sense_rx_for_ha, sense_device_name);
            }
        }

        // ── 1Hz subsystem status broadcaster ──
        mgr.start_status_broadcaster();

        // Signal boot complete to LED subsystem after a settling delay
        if let Some(ref led_tx) = led_tx {
            let boot_tx = led_tx.clone();
            let boot_cmd = if safe_mode {
                led::LedCmd::SafeBootComplete
            } else {
                led::LedCmd::BootComplete
            };
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let _ = boot_tx.send(boot_cmd).await;
            });
        }

        // ── Button routing task ──
        if let Some(mut button_rx) = button_rx {
            let spotify_tx_btn = spotify_cmd_tx.clone();
            let sendspin_tx_btn = sendspin_cmd_tx.clone();
            let sendspin_playing_btn = sendspin_playing.clone();
            let mut btn_ws_rx = ws_tx.subscribe();
            let initial_spotify_enabled = encore_common::config::EncoreConfigFile::load(
                std::path::Path::new("/lsync/encore/config.toml"),
            )
            .map(|c| c.spotify.enabled)
            .unwrap_or(true);
            let bt_tx_btn = bt_cmd_tx.clone();
            let bt_connected_btn = bt_connected.clone();
            let audio_tx_btn = audio_cmd_tx.clone();
            let network_cmd_tx_btn = network_cmd_tx.clone();
            let group_tx_btn = group_cmd_tx.clone();
            let wyoming_tx_btn = voice_sub_cmd_tx.clone();
            let wyoming_interruptible_btn = wyoming_interruptible.clone();
            let mic_muted = audio_mic_muted.clone();
            tokio::spawn(async move {
                use encore_common::protocol::{BtAction, ServerMsg, SpotifyAction};
                let mut last_play_pause: Option<std::time::Instant> = None;
                let mut last_playing = ActiveMusicSource::None;
                let mut sendspin_connected = false;
                let mut spotify_enabled = initial_spotify_enabled;
                loop {
                    tokio::select! {
                        ws_res = btn_ws_rx.recv() => {
                            if let Ok(json) = ws_res {
                                match serde_json::from_str::<ServerMsg>(&json) {
                                    Ok(ServerMsg::SendspinStatus(st)) => {
                                        sendspin_connected = st.connected;
                                        if st.is_playing {
                                            last_playing = ActiveMusicSource::Sendspin;
                                        }
                                    }
                                    Ok(ServerMsg::SpotifyStatus(st)) => {
                                        if st.is_playing {
                                            last_playing = ActiveMusicSource::Spotify;
                                        }
                                    }
                                    Ok(ServerMsg::ConfigLoaded(cfg)) => {
                                        spotify_enabled = cfg.spotify_enabled;
                                    }
                                    _ => {}
                                }
                            }
                            continue;
                        }
                        maybe_action = button_rx.recv() => {
                            let Some(action) = maybe_action else {
                                break;
                            };
                            let interrupted_voice =
                                wyoming_interruptible_btn.load(std::sync::atomic::Ordering::Acquire);
                            // Any button press dismisses a ringing voice timer alert or interrupts TTS
                            let _ = wyoming_tx_btn.try_send(voice::VoiceSubsystemCmd::CancelAlert);
                            match action {
                                led::ButtonAction::PlayPause => {
                                    let now = std::time::Instant::now();
                                    if last_play_pause
                                        .is_some_and(|t| now.duration_since(t) < Duration::from_millis(600))
                                    {
                                        continue;
                                    }
                                    last_play_pause = Some(now);
                                    if interrupted_voice {
                                        info!("Button: play/pause consumed (interrupted voice)");
                                        continue;
                                    }
                                    if sendspin_playing_btn.load(std::sync::atomic::Ordering::Acquire) {
                                        info!("Button: play/pause (Sendspin)");
                                        let _ = sendspin_tx_btn.try_send(sendspin::SendspinCmd::PlayPause);
                                    } else if bt_connected_btn.load(std::sync::atomic::Ordering::Acquire) {
                                        info!("Button: play/pause (Bluetooth)");
                                        let _ = bt_tx_btn.try_send(BtAction::Transport {
                                            key: "play_pause".into(),
                                        });
                                    } else {
                                        let target = select_play_pause_target(
                                            false,
                                            spotify_slot_btn.is_active(),
                                            sendspin_connected,
                                            spotify_enabled,
                                            last_playing,
                                        );
                                        match target {
                                            PlayPauseTarget::Sendspin => {
                                                info!("Button: play/pause (Sendspin)");
                                                let _ = sendspin_tx_btn
                                                    .try_send(sendspin::SendspinCmd::PlayPause);
                                            }
                                            PlayPauseTarget::SpotifyAndGroup => {
                                                info!("Button: play/pause (Spotify)");
                                                let _ = spotify_tx_btn.try_send(SpotifyAction::Play);
                                                let _ = group_tx_btn.try_send(group::GroupCmd::PlayPause {
                                                    action: "play".into(),
                                                });
                                            }
                                        }
                                    }
                                }
                                led::ButtonAction::VoiceTrigger => {
                                    info!("Button: voice trigger (push-to-talk)");
                                    let _ = wyoming_tx_btn.try_send(voice::VoiceSubsystemCmd::Trigger);
                                }
                                led::ButtonAction::MicToggle => {
                                    let current = mic_muted.load(std::sync::atomic::Ordering::Acquire);
                                    let toggled = !current;
                                    mic_muted.store(toggled, std::sync::atomic::Ordering::Release);
                                    info!("Button: mic mute = {}", toggled);
                                    let _ = audio_tx_btn
                                        .try_send(audio::subsystem::AudioCmd::SetMicMute(toggled));
                                }
                                led::ButtonAction::WifiSetup => {
                                    info!("Button: WiFi setup requested");
                                    let _ = network_cmd_tx_btn.try_send(network::NetworkCmd::EnterApMode);
                                }
                                led::ButtonAction::BluetoothToggle => {
                                    info!("Button: BT pairing not available on this hardware");
                                }
                            }
                        }
                    }
                }
            });
        }

        // ── ClientMsg routing task ──
        if let Some(mut client_rx) = client_rx {
            let audio_tx = audio_cmd_tx.clone();
            let led_tx_clone = led_tx.clone();
            let ws_tx_route = ws_tx.clone();
            let group_tx = group_cmd_tx.clone();
            let wyoming_tx = voice_sub_cmd_tx.clone();
            let debug_modes = mgr.debug_modes();
            tokio::spawn(async move {
                use encore_common::protocol::{ClientMsg, EncoreConfig, ServerMsg};
                let config_path = std::path::Path::new("/lsync/encore/config.toml");

                // Helper: load config and broadcast ConfigLoaded
                let broadcast_config = |tx: &tokio::sync::broadcast::Sender<String>| {
                    let cfg_file = encore_common::config::EncoreConfigFile::load(config_path)
                        .unwrap_or_default();
                    let mut proto = EncoreConfig::from_file(&cfg_file);
                    // /ws has no auth: never let a WiFi/AP/MQTT password or VPN
                    // key leave the device in this broadcast. to_file_merge
                    // preserves the stored value on the next save, so this
                    // can't clobber anything.
                    proto.redact_secrets();
                    let (has_key, fp) = esphome::noise::psk_status(std::path::Path::new(
                        esphome::noise::DEFAULT_KEY_PATH,
                    ));
                    proto.esphome_has_key = has_key;
                    proto.esphome_key_fingerprint = fp;
                    let msg = ServerMsg::ConfigLoaded(Box::new(proto));
                    if let Ok(json) = serde_json::to_string(&msg) {
                        let _ = tx.send(json);
                    }
                };

                while let Some(msg) = client_rx.recv().await {
                    match msg {
                        ClientMsg::SetMasterVolume(level) => {
                            // Route through LED subsystem: updates volume, shows arc, forwards to audio
                            if let Some(ref tx) = led_tx_clone {
                                let _ = tx.try_send(led::LedCmd::SetVolume(level));
                            } else {
                                // No LED subsystem — send directly to audio
                                let _ =
                                    audio_tx.try_send(audio::subsystem::AudioCmd::SetVolume(level));
                            }
                            // Notify group for volume sync
                            let _ = group_tx.try_send(group::GroupCmd::SetVolume(level));
                        }
                        ClientMsg::SetVolume { source, level } => {
                            // Per-source volume — controls the source's internal volume,
                            // NOT the hardware DAC. Master volume (SetMasterVolume) controls DAC.
                            match source {
                                encore_common::protocol::SourceId::Spotify => {
                                    let _ = spotify_cmd_tx.try_send(
                                        encore_common::protocol::SpotifyAction::SetVolume { level },
                                    );
                                }
                                encore_common::protocol::SourceId::Sendspin => {
                                    let _ =
                                        sendspin_cmd_tx.try_send(sendspin::SendspinCmd::Control(
                                            encore_common::protocol::SendspinAction::SetVolume {
                                                level,
                                            },
                                        ));
                                }
                                _ => {
                                    // BT/Wyoming/System: no per-source volume yet
                                    info!(
                                        "ClientMsg: SetVolume({:?}, {}) — not implemented",
                                        source, level
                                    );
                                }
                            }
                        }
                        ClientMsg::SetLed(anim) => {
                            if let Some(ref tx) = led_tx_clone {
                                let _ = tx.try_send(led::LedCmd::Animate(anim));
                            }
                        }
                        ClientMsg::SaveConfig(config) => {
                            let vol_step = config.volume_ring_step;
                            let device_name = config.device_name.clone();
                            let spotify_enabled = config.spotify_enabled;
                            let existing =
                                encore_common::config::EncoreConfigFile::load(config_path)
                                    .unwrap_or_default();
                            let old_spotify_enabled = existing.spotify.enabled;
                            let old_mesh_enabled = existing.bluetooth.mesh_enabled;
                            let old_sendspin = existing.sendspin.clone();
                            let mesh_enabled = config.bluetooth_mesh_enabled;
                            let cfg = config.to_file_merge(&existing);
                            if let Err(e) = cfg.save(config_path) {
                                warn!("ClientMsg: config save failed: {}", e);
                            } else {
                                info!("ClientMsg: config saved");
                                broadcast_config(&ws_tx_route);
                                if let Some(ref tx) = led_tx_clone {
                                    let _ = tx.try_send(led::LedCmd::SetVolStep(vol_step));
                                }
                                // Notify network and Sendspin subsystems if device name changed
                                let _ = sendspin_cmd_tx.try_send(
                                    sendspin::SendspinCmd::SetDeviceName(device_name.clone()),
                                );
                                let _ = network_cmd_tx.try_send(
                                    network::NetworkCmd::SetDeviceName(device_name.clone()),
                                );
                                // Apply Sendspin config changes live (enable/disable, port, unpaired, delay)
                                if cfg.sendspin != old_sendspin {
                                    let _ = sendspin_cmd_tx.try_send(
                                        sendspin::SendspinCmd::UpdateConfig {
                                            enabled: cfg.sendspin.enabled,
                                            port: cfg.sendspin.port,
                                            unpaired_access: cfg.sendspin.unpaired_access,
                                            output_delay_ms: cfg.sendspin.output_delay_ms,
                                        },
                                    );
                                    let _ = network_cmd_tx.try_send(
                                        network::NetworkCmd::SetSendspinService {
                                            advertise: cfg.sendspin.enabled,
                                            name: device_name,
                                            port: cfg.sendspin.port,
                                        },
                                    );
                                }
                                // Live-update voice satellite settings + mDNS advertisement
                                let _ =
                                    wyoming_tx.try_send(voice::VoiceSubsystemCmd::UpdateConfig(
                                        voice_runtime_config_from_file(&cfg),
                                    ));
                                let _ =
                                    network_cmd_tx.try_send(network::NetworkCmd::SetVoiceService(
                                        voice_mdns_spec_for_config(&cfg),
                                    ));
                                // Notify Spotify subsystem if enabled state changed
                                if spotify_enabled != old_spotify_enabled {
                                    let _ = spotify_cmd_tx.try_send(
                                        encore_common::protocol::SpotifyAction::SetEnabled {
                                            enabled: spotify_enabled,
                                        },
                                    );
                                }
                                // Apply a BT mesh-mode change live (the group
                                // re-broadcasts to BT), so it takes effect without
                                // a reboot.
                                if mesh_enabled != old_mesh_enabled {
                                    let _ = group_tx
                                        .try_send(group::GroupCmd::SetMeshEnabled(mesh_enabled));
                                }
                            }
                        }
                        ClientMsg::RequestConfig => {
                            broadcast_config(&ws_tx_route);
                        }
                        ClientMsg::SpotifyControl(action) => {
                            info!("ClientMsg: SpotifyControl({:?})", action);
                            let _ = spotify_cmd_tx.try_send(action);
                        }
                        ClientMsg::SendspinControl(action) => {
                            tracing::debug!("ClientMsg: SendspinControl({:?})", action);
                            if let encore_common::protocol::SendspinAction::SetEnabled { enabled } =
                                action
                            {
                                let cur =
                                    encore_common::config::EncoreConfigFile::load(config_path)
                                        .unwrap_or_default();
                                let _ = network_cmd_tx.try_send(
                                    network::NetworkCmd::SetSendspinService {
                                        advertise: enabled,
                                        name: cur.device.name,
                                        port: cur.sendspin.port,
                                    },
                                );
                            }
                            let _ =
                                sendspin_cmd_tx.try_send(sendspin::SendspinCmd::Control(action));
                        }
                        ClientMsg::BluetoothControl(action) => {
                            info!("ClientMsg: BluetoothControl({:?})", action);
                            let _ = bt_cmd_tx.try_send(action);
                        }
                        ClientMsg::RestartSubsystem(name) => {
                            warn!(
                                "ClientMsg: RestartSubsystem({}) — requires subsystem restart API",
                                name
                            );
                        }
                        ClientMsg::SetWifi(creds) => {
                            info!("ClientMsg: SetWifi(ssid={})", creds.ssid);
                            if let Err(e) =
                                network_cmd_tx.try_send(network::NetworkCmd::ConnectWifi {
                                    ssid: creds.ssid,
                                    password: creds.password,
                                })
                            {
                                warn!(
                                    "ClientMsg: SetWifi failed to send to network subsystem: {}",
                                    e
                                );
                            }
                        }
                        ClientMsg::SetApRequested(on) => {
                            info!("ClientMsg: SetApRequested({})", on);
                            let _ =
                                network_cmd_tx.try_send(network::NetworkCmd::SetApRequested(on));
                        }
                        ClientMsg::RequestNetworkState => {
                            let _ = network_cmd_tx.try_send(network::NetworkCmd::RequestState);
                        }
                        ClientMsg::RequestAudioState => {
                            let _ = audio_tx.try_send(audio::subsystem::AudioCmd::BroadcastState);
                        }
                        ClientMsg::SetDebugMode { subsystem, mode } => {
                            info!("ClientMsg: SetDebugMode({}, {:?})", subsystem, mode);
                            debug_modes.set(&subsystem, mode);
                        }
                        // EQ controls → audio subsystem
                        ClientMsg::SetEqBand { band, config } => {
                            let _ = audio_tx
                                .try_send(audio::subsystem::AudioCmd::SetEqBand { band, config });
                        }
                        ClientMsg::SetEqPreset(preset) => {
                            let _ =
                                audio_tx.try_send(audio::subsystem::AudioCmd::SetEqPreset(preset));
                        }
                        ClientMsg::SetEqEnabled(enabled) => {
                            let _ = audio_tx
                                .try_send(audio::subsystem::AudioCmd::SetEqEnabled(enabled));
                        }
                        // DRC controls → audio subsystem
                        ClientMsg::SetDrc { band, config } => {
                            let _ = audio_tx
                                .try_send(audio::subsystem::AudioCmd::SetDrc { band, config });
                        }
                        ClientMsg::SetDrcEnabled(enabled) => {
                            let _ = audio_tx
                                .try_send(audio::subsystem::AudioCmd::SetDrcEnabled(enabled));
                        }
                        ClientMsg::SetDrcPreset(preset) => {
                            let _ =
                                audio_tx.try_send(audio::subsystem::AudioCmd::SetDrcPreset(preset));
                        }
                        // DSP controls → audio subsystem
                        ClientMsg::SetDspVolume(level) => {
                            let _ =
                                audio_tx.try_send(audio::subsystem::AudioCmd::SetDspVolume(level));
                        }
                        ClientMsg::SetMicMute(muted) => {
                            let _ =
                                audio_tx.try_send(audio::subsystem::AudioCmd::SetMicMute(muted));
                        }
                        // Hardware explorer: DAC register read (async with oneshot reply)
                        ClientMsg::DacRegRead { page, reg } => {
                            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                            let _ = audio_tx.try_send(audio::subsystem::AudioCmd::DacRegRead {
                                page,
                                reg,
                                reply: reply_tx,
                            });
                            let ws = ws_tx_route.clone();
                            tokio::spawn(async move {
                                if let Ok(Ok(value)) = reply_rx.await {
                                    let msg = ServerMsg::DacRegValue { page, reg, value };
                                    if let Ok(json) = serde_json::to_string(&msg) {
                                        let _ = ws.send(json);
                                    }
                                }
                            });
                        }
                        ClientMsg::DacRegWrite { page, reg, value } => {
                            let _ = audio_tx.try_send(audio::subsystem::AudioCmd::DacRegWrite {
                                page,
                                reg,
                                value,
                            });
                        }
                        ClientMsg::DspSpiSend { msg_type, data } => {
                            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                            let _ = audio_tx.try_send(audio::subsystem::AudioCmd::DspSpiSend {
                                msg_type,
                                data,
                                reply: reply_tx,
                            });
                            let ws = ws_tx_route.clone();
                            tokio::spawn(async move {
                                if let Ok(Ok(data)) = reply_rx.await {
                                    let msg = ServerMsg::DspSpiResponse { data };
                                    if let Ok(json) = serde_json::to_string(&msg) {
                                        let _ = ws.send(json);
                                    }
                                }
                            });
                        }
                        ClientMsg::DspMemoryDump {
                            start_page,
                            num_pages,
                        } => {
                            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                            let _ = audio_tx.try_send(audio::subsystem::AudioCmd::DspMemoryDump {
                                start_page,
                                num_pages,
                                reply: reply_tx,
                            });
                            let ws = ws_tx_route.clone();
                            tokio::spawn(async move {
                                match reply_rx.await {
                                    Ok(Ok(data)) => {
                                        let msg = ServerMsg::DspMemoryDump { start_page, data };
                                        if let Ok(json) = serde_json::to_string(&msg) {
                                            let _ = ws.send(json);
                                        }
                                    }
                                    Ok(Err(e)) => {
                                        let msg = ServerMsg::DspEvent {
                                            description: format!("Memory dump failed: {}", e),
                                        };
                                        if let Ok(json) = serde_json::to_string(&msg) {
                                            let _ = ws.send(json);
                                        }
                                    }
                                    _ => {}
                                }
                            });
                        }
                        ClientMsg::DspDumpToFile { path: _ } => {
                            // Trust boundary: /ws is unauthenticated and this runs
                            // as root, so a client-supplied path would be an
                            // arbitrary create/truncate primitive (config, WiFi
                            // creds, OTA staging). No legitimate caller needs a
                            // custom path — this is a diagnostic dump — so ignore
                            // the requested path and write a fixed file on the
                            // non-persistent /run tmpfs.
                            let path = "/run/dsp_dump.bin".to_string();
                            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                            let _ = audio_tx.try_send(audio::subsystem::AudioCmd::DspDumpToFile {
                                path: path.clone(),
                                reply: reply_tx,
                            });
                            let ws = ws_tx_route.clone();
                            tokio::spawn(async move {
                                match reply_rx.await {
                                    Ok(Ok(bytes)) => {
                                        let msg = ServerMsg::DspEvent {
                                            description: format!(
                                                "Memory dump complete: {} bytes written to {}",
                                                bytes, path
                                            ),
                                        };
                                        if let Ok(json) = serde_json::to_string(&msg) {
                                            let _ = ws.send(json);
                                        }
                                    }
                                    Ok(Err(e)) => {
                                        let msg = ServerMsg::DspEvent {
                                            description: format!("Memory dump failed: {}", e),
                                        };
                                        if let Ok(json) = serde_json::to_string(&msg) {
                                            let _ = ws.send(json);
                                        }
                                    }
                                    _ => {}
                                }
                            });
                        }
                        ClientMsg::SetCustomAnimation { frames } => {
                            if let Some(ref tx) = led_tx_clone {
                                let _ = tx.try_send(led::LedCmd::Animate(
                                    encore_common::protocol::LedAnimation::Custom { frames },
                                ));
                            }
                        }
                        ClientMsg::DspPollEvents => {
                            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                            let _ = audio_tx.try_send(audio::subsystem::AudioCmd::DspPollEvents {
                                reply: reply_tx,
                            });
                            let ws = ws_tx_route.clone();
                            tokio::spawn(async move {
                                if let Ok(Ok(events)) = reply_rx.await {
                                    for desc in events {
                                        let msg = ServerMsg::DspEvent { description: desc };
                                        if let Ok(json) = serde_json::to_string(&msg) {
                                            let _ = ws.send(json);
                                        }
                                    }
                                }
                            });
                        }
                        // Group controls
                        ClientMsg::SetGroupEnabled(enabled) => {
                            let _ = group_tx.try_send(group::GroupCmd::SetEnabled(enabled));
                        }
                        ClientMsg::SetGroupChannel(ch) => {
                            let channel = match ch.as_str() {
                                "left" => group::wire::ChannelAssignment::Left,
                                "right" => group::wire::ChannelAssignment::Right,
                                _ => group::wire::ChannelAssignment::Stereo,
                            };
                            let _ = group_tx.try_send(group::GroupCmd::SetChannel(channel));
                        }
                        ClientMsg::SetGroupName(name) => {
                            let _ = group_tx.try_send(group::GroupCmd::SetGroupName(name));
                        }
                        ClientMsg::SetGroupVolume(vol) => {
                            let _ = group_tx.try_send(group::GroupCmd::SetVolume(vol));
                        }
                        ClientMsg::SetPartyMode(enabled) => {
                            let _ = group_tx.try_send(group::GroupCmd::SetPartyMode(enabled));
                        }
                        ClientMsg::RequestGroupStatus => {
                            let _ = group_tx.try_send(group::GroupCmd::RequestStatus);
                        }
                        ClientMsg::StartMicTest => {
                            let _ = audio_tx.try_send(audio::subsystem::AudioCmd::StartMicTest);
                        }
                        ClientMsg::StopMicTest => {
                            let _ = audio_tx.try_send(audio::subsystem::AudioCmd::StopMicTest);
                        }
                        ClientMsg::VoiceTrigger => {
                            let _ = wyoming_tx.try_send(voice::VoiceSubsystemCmd::Trigger);
                        }
                        ClientMsg::RequestVoiceStatus => {
                            let _ = wyoming_tx.try_send(voice::VoiceSubsystemCmd::RequestStatus);
                        }
                    }
                }
            });
        }

        info!("Encore running -- all subsystems started");

        // Keep channel senders alive + wait for shutdown
        // (audio_cmd_tx must stay alive or audio subsystem's cmd_rx closes)
        let _keep = (audio_cmd_tx, led_tx, group_cmd_tx, voice_sub_cmd_tx);
        shutdown_rx.recv().await.ok();
        mgr.shutdown().await;

        info!("Encore stopped");
        Ok(())
    }

    // Non-Linux: no subsystems to start (cfg-gated so it is not dead code on Linux)
    #[cfg(not(target_os = "linux"))]
    {
        info!("Encore running (no subsystems on this platform)");
        shutdown_rx.recv().await.ok();
        mgr.shutdown().await;
        info!("Encore stopped");
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn voice_runtime_config_from_file(
    cfg: &encore_common::config::EncoreConfigFile,
) -> voice::VoiceRuntimeConfig {
    let wyoming_port = cfg
        .wyoming
        .server_port
        .filter(|&p| p > 0)
        .unwrap_or(wyoming::DEFAULT_PORT);
    let esphome_port = if cfg.voice.esphome_port == 0 {
        esphome::DEFAULT_PORT
    } else {
        cfg.voice.esphome_port
    };
    voice::VoiceRuntimeConfig {
        enabled: cfg.voice.enabled,
        protocol: cfg.voice.normalized_protocol().to_string(),
        device_name: cfg.device.name.clone(),
        wyoming_port,
        esphome_port,
        allowed_ip: cfg.voice.allowed_client(),
        led_style: voice::audio::normalize_led_style(&cfg.voice.led_style),
        local_vad: cfg.voice.local_vad,
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn voice_mdns_spec_for_config(
    cfg: &encore_common::config::EncoreConfigFile,
) -> network::VoiceMdnsSpec {
    if !cfg.voice.enabled {
        return network::VoiceMdnsSpec::Disabled;
    }
    if cfg.voice.normalized_protocol() == "wyoming" {
        if cfg.voice.allowed_client().is_some() {
            let port = cfg
                .wyoming
                .server_port
                .filter(|&p| p > 0)
                .unwrap_or(wyoming::DEFAULT_PORT);
            network::VoiceMdnsSpec::Wyoming {
                name: cfg.device.name.clone(),
                port,
            }
        } else {
            network::VoiceMdnsSpec::Disabled
        }
    } else if esphome::noise::load_psk(std::path::Path::new(esphome::noise::DEFAULT_KEY_PATH))
        .is_some()
    {
        let port = if cfg.voice.esphome_port == 0 {
            esphome::DEFAULT_PORT
        } else {
            cfg.voice.esphome_port
        };
        network::VoiceMdnsSpec::Esphome {
            friendly_name: cfg.device.name.clone(),
            port,
        }
    } else {
        network::VoiceMdnsSpec::Disabled
    }
}

/// Pseudo-random u32 using system time (no crate dependency).
#[cfg(target_os = "linux")]
fn rand_u32() -> u32 {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (t.as_nanos() as u32).wrapping_mul(2654435761)
}

/// Pseudo-random u16.
#[cfg(target_os = "linux")]
fn rand_u16() -> u16 {
    rand_u32() as u16
}

/// Pseudo-random u48 (for UUID last segment).
#[cfg(target_os = "linux")]
fn rand_u48() -> u64 {
    let a = rand_u32() as u64;
    let b = rand_u16() as u64;
    (a << 16) | b
}

/// Compute RMS and peak levels from 16kHz mono S16 samples.
#[cfg(target_os = "linux")]
fn mic_compute_levels(samples: &[i16]) -> (f32, f32) {
    let n = samples.len().max(1) as f64;
    let scale = 1.0 / 32768.0;
    let (mut sum_sq, mut peak) = (0.0_f64, 0.0_f64);
    for &s in samples {
        let v = s as f64 * scale;
        sum_sq += v * v;
        peak = peak.max(v.abs());
    }
    ((sum_sq / n).sqrt() as f32, peak as f32)
}

/// Load the dashboard's MQTT settings, with a fallback for older [mqtt] files.
#[cfg(target_os = "linux")]
fn load_ha_config() -> Option<(String, Option<u16>, Option<String>, Option<String>)> {
    let content = std::fs::read_to_string("/lsync/encore/config.toml").ok()?;
    parse_ha_config(&content)
}

#[cfg(any(target_os = "linux", test))]
fn parse_ha_config(content: &str) -> Option<(String, Option<u16>, Option<String>, Option<String>)> {
    let table: toml::Table = content.parse().ok()?;
    if let Some(settings) = table.get("homeassistant") {
        let settings: encore_common::config::HomeAssistantConfig =
            settings.clone().try_into().ok()?;
        if settings.enabled {
            return Some((
                settings.mqtt_host.filter(|host| !host.trim().is_empty())?,
                settings.mqtt_port,
                settings.mqtt_user,
                settings.mqtt_password,
            ));
        }
        if settings.mqtt_host.is_some() {
            return None;
        }
        // An unconfigured dashboard table can coexist with a legacy MQTT setup.
    }

    let mqtt = table.get("mqtt")?.as_table()?;
    let host = mqtt.get("host")?.as_str()?.to_string();
    let port = mqtt
        .get("port")
        .and_then(|v| v.as_integer())
        .and_then(|v| u16::try_from(v).ok());
    let user = mqtt
        .get("user")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let password = mqtt
        .get("password")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    Some((host, port, user, password))
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveMusicSource {
    None,
    Spotify,
    Sendspin,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlayPauseTarget {
    Sendspin,
    SpotifyAndGroup,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn select_play_pause_target(
    sendspin_playing: bool,
    spotify_active: bool,
    sendspin_connected: bool,
    spotify_enabled: bool,
    last_playing: ActiveMusicSource,
) -> PlayPauseTarget {
    if sendspin_playing {
        PlayPauseTarget::Sendspin
    } else if spotify_active {
        PlayPauseTarget::SpotifyAndGroup
    } else if last_playing == ActiveMusicSource::Sendspin && sendspin_connected {
        PlayPauseTarget::Sendspin
    } else if last_playing == ActiveMusicSource::Spotify {
        PlayPauseTarget::SpotifyAndGroup
    } else if !spotify_enabled && sendspin_connected {
        PlayPauseTarget::Sendspin
    } else {
        PlayPauseTarget::SpotifyAndGroup
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_ha_config, select_play_pause_target, ActiveMusicSource, PlayPauseTarget};

    #[test]
    fn uses_dashboard_mqtt_settings_after_save() {
        let mut config = encore_common::config::EncoreConfigFile::default();
        config.homeassistant.enabled = true;
        config.homeassistant.mqtt_host = Some("broker.example".into());
        config.homeassistant.mqtt_port = Some(1884);
        config.homeassistant.mqtt_user = Some("example-user".into());
        config.homeassistant.mqtt_password = Some("example-password".into());
        let mut content = toml::to_string_pretty(&config).unwrap();
        assert_eq!(
            parse_ha_config(&content),
            Some((
                "broker.example".into(),
                Some(1884),
                Some("example-user".into()),
                Some("example-password".into()),
            ))
        );

        content.push_str("\n[mqtt]\nhost = \"legacy.example\"\n");
        assert_eq!(parse_ha_config(&content).unwrap().0, "broker.example");
    }

    #[test]
    fn respects_disabled_dashboard_mqtt_settings() {
        let content = r#"
[homeassistant]
enabled = false
mqtt_host = "broker.example"

[mqtt]
host = "legacy.example"
"#;
        assert_eq!(parse_ha_config(content), None);
    }

    #[test]
    fn supports_legacy_mqtt_with_unconfigured_dashboard_settings() {
        let content = r#"
[homeassistant]
enabled = false

[mqtt]
host = "legacy.example"
"#;
        assert_eq!(
            parse_ha_config(content),
            Some(("legacy.example".into(), None, None, None))
        );
    }

    #[test]
    fn play_pause_target_follows_active_or_last_source() {
        assert_eq!(
            select_play_pause_target(true, true, true, true, ActiveMusicSource::Spotify),
            PlayPauseTarget::Sendspin
        );
        assert_eq!(
            select_play_pause_target(false, true, true, true, ActiveMusicSource::Sendspin),
            PlayPauseTarget::SpotifyAndGroup
        );
        assert_eq!(
            select_play_pause_target(false, false, true, true, ActiveMusicSource::Sendspin),
            PlayPauseTarget::Sendspin
        );
        assert_eq!(
            select_play_pause_target(false, false, false, true, ActiveMusicSource::Sendspin),
            PlayPauseTarget::SpotifyAndGroup
        );
        assert_eq!(
            select_play_pause_target(false, false, true, true, ActiveMusicSource::Spotify),
            PlayPauseTarget::SpotifyAndGroup
        );
        assert_eq!(
            select_play_pause_target(false, false, true, false, ActiveMusicSource::None),
            PlayPauseTarget::Sendspin
        );
        assert_eq!(
            select_play_pause_target(false, false, true, true, ActiveMusicSource::None),
            PlayPauseTarget::SpotifyAndGroup
        );
    }
}
