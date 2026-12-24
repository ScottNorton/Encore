//! ESPHome Native API Voice Satellite (Option B2).
//!
//! Advertised via mDNS as `_esphomelib._tcp` on port 6053 (configurable).
//! Matches Home Assistant Voice Preview Edition / `linux-voice-assistant` / EchoMuse:
//! - Mandatory `Noise_NNpsk0_25519_ChaChaPoly_SHA256` encryption (`0600` PSK keystore).
//! - `VoiceAssistantFeature`: `VOICE_ASSISTANT | API_AUDIO | TIMERS | ANNOUNCE | START_CONVERSATION`
//!   (`SPEAKER` is off so Home Assistant serves native 48 kHz mono PCM WAV via the scoped
//!   `media_player` entity and enables early LLM->TTS streaming).
//! - Scoped `media_player` (`VOLUME_SET | VOLUME_MUTE | PLAY_MEDIA | STOP | MEDIA_ANNOUNCE`,
//!   empty display name so HA labels it with the device name alone, omitting PLAY/PAUSE/NEXT/PREV
//!   to avoid colliding with Sendspin / Music Assistant).
//! - Full support for HA-side wake word (openWakeWord), push-to-talk, `continue_conversation`,
//!   `ask_question`, `start_conversation`, announcements (with local chime fallback if the HA
//!   `media_player` entity is disabled), and timers.

pub mod http_audio;
pub mod noise;
pub mod proto;

#[cfg(target_os = "linux")]
use crate::led::LedCmd;
#[cfg(target_os = "linux")]
use crate::subsystem::SubsystemContext;
#[cfg(target_os = "linux")]
use crate::voice::audio::{
    format_mac_lower_no_sep, format_mac_upper_colons, generate_preannounce_chime,
    generate_timer_chime_cycle, normalize_led_style, pcm_i32_speech_level, read_wlan_mac_bytes,
    set_tcp_keepalive, LocalVad, MAX_TTS_QUEUE_SAMPLES,
};
#[cfg(target_os = "linux")]
use crate::voice::{VoiceLoopExit, VoiceResources, VoiceRuntimeConfig, VoiceSubsystemCmd};
#[cfg(target_os = "linux")]
use crate::wakeword::VoiceCmd;
#[cfg(target_os = "linux")]
use anyhow::{Context, Result};
#[cfg(target_os = "linux")]
use encore_common::protocol::{LedAnimation, ServerMsg, VoiceStatus};
#[cfg(target_os = "linux")]
use http_audio::AudioStreamError;
#[cfg(target_os = "linux")]
use noise::{accept_handshake, psk_status, NoiseWriter};
#[cfg(target_os = "linux")]
use proto::*;
#[cfg(target_os = "linux")]
use std::collections::VecDeque;
#[cfg(target_os = "linux")]
use std::net::IpAddr;
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;
#[cfg(target_os = "linux")]
use tokio::net::tcp::OwnedWriteHalf;
#[cfg(target_os = "linux")]
use tokio::sync::{mpsc, oneshot};
#[cfg(target_os = "linux")]
use tokio::task::JoinHandle;
#[cfg(target_os = "linux")]
use tokio::time::{Duration, Instant};
#[cfg(target_os = "linux")]
use tracing::{debug, info, warn};

/// Default ESPHome Native API TCP port.
pub const DEFAULT_PORT: u16 = 6053;

#[cfg(target_os = "linux")]
const MIC_FRAME_SAMPLES: usize = 512; // 32 ms @ 16 kHz mono S16_LE (1024 bytes)
#[cfg(target_os = "linux")]
const TARGET_SLOT_SAMPLES: usize = 14_400; // ~150 ms @ 48 kHz stereo
#[cfg(target_os = "linux")]
const LISTENING_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(target_os = "linux")]
const THINKING_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(target_os = "linux")]
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
#[cfg(target_os = "linux")]
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(75);
#[cfg(target_os = "linux")]
const REFUSED_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Return the mDNS hostname stem (`ServerHello.name`, `HelloResponse.name`, `DeviceInfoResponse.name`).
#[cfg(target_os = "linux")]
pub fn node_name_for_device(device_name: &str) -> String {
    crate::network::dhcp_name(&crate::network::sanitize_hostname(device_name))
}

/// Main ESPHome Voice Satellite accept loop managed by [`crate::voice::VoiceSubsystem`].
#[cfg(target_os = "linux")]
pub async fn run_esphome_loop(
    mut cfg: VoiceRuntimeConfig,
    res: &mut VoiceResources,
    key_path: &Path,
    ctx: &SubsystemContext,
    suspend_rx: &mut tokio::sync::watch::Receiver<bool>,
    mut suspended: bool,
) -> VoiceLoopExit {
    let mut refused_logged: Option<Instant> = None;
    let mut shutdown_rx = ctx.shutdown.resubscribe();

    // Open TCP listener only when enabled, unsuspended, and a valid 32-byte PSK exists.
    let (psk, listener) = loop {
        let psk = noise::load_psk(key_path);
        let (has_key, fp) = psk_status(key_path);
        if suspended {
            broadcast_idle_status(
                res,
                &cfg,
                false,
                "disabled",
                has_key,
                &fp,
                "Suspended by group",
            );
            tokio::select! {
                biased;
                _ = shutdown_rx.recv() => return VoiceLoopExit::Shutdown,
                Ok(()) = suspend_rx.changed() => {
                    suspended = *suspend_rx.borrow_and_update();
                    if !suspended {
                        return VoiceLoopExit::Reload(cfg);
                    }
                }
                cmd = recv_cmd(res) => {
                    if let Some(exit) = handle_idle_cmd(cmd, &mut cfg, res, has_key, &fp) {
                        return exit;
                    }
                }
            }
            continue;
        }

        let Some(psk) = psk else {
            info!(
                "ESPHome: no Noise PSK at {:?}, keeping port {} closed",
                key_path, cfg.esphome_port
            );
            broadcast_idle_status(
                res,
                &cfg,
                false,
                "idle",
                false,
                "",
                "Generate or set a Noise encryption key to enable ESPHome",
            );
            tokio::select! {
                biased;
                _ = shutdown_rx.recv() => return VoiceLoopExit::Shutdown,
                Ok(()) = suspend_rx.changed() => {
                    suspended = *suspend_rx.borrow_and_update();
                }
                cmd = recv_cmd(res) => {
                    if let Some(exit) = handle_idle_cmd(cmd, &mut cfg, res, false, "") {
                        return exit;
                    }
                }
            }
            continue;
        };

        let port = effective_port(&cfg);
        match bind_listener(port) {
            Ok(l) => {
                info!(
                    "ESPHome: listening on TCP port {} (node='{}', fp={}, local_vad={}, allowed_ip={:?})",
                    port,
                    node_name_for_device(&cfg.device_name),
                    fp,
                    cfg.local_vad,
                    cfg.allowed_ip
                );
                let detail = if let Some(ip) = cfg.allowed_ip {
                    format!("Waiting for Home Assistant ({ip} only)")
                } else {
                    "Waiting for Home Assistant (Noise encrypted)".to_string()
                };
                broadcast_idle_status(res, &cfg, false, "idle", true, &fp, &detail);
                break (psk, l);
            }
            Err(e) => {
                warn!("ESPHome: failed to bind TCP port {}: {}", port, e);
                broadcast_idle_status(
                    res,
                    &cfg,
                    false,
                    "error",
                    true,
                    &fp,
                    &format!("Bind port {port} failed: {e}"),
                );
                tokio::select! {
                    biased;
                    _ = shutdown_rx.recv() => return VoiceLoopExit::Shutdown,
                    Ok(()) = suspend_rx.changed() => {
                        suspended = *suspend_rx.borrow_and_update();
                    }
                    cmd = recv_cmd(res) => {
                        if let Some(exit) = handle_idle_cmd(cmd, &mut cfg, res, true, &fp) {
                            return exit;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }
        }
    };

    let mac = read_wlan_mac_bytes();
    let mac_lower = format_mac_lower_no_sep(&mac);
    let mac_upper = format_mac_upper_colons(&mac);

    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.recv() => {
                info!("ESPHome: shutdown");
                return VoiceLoopExit::Shutdown;
            }
            Ok(()) = suspend_rx.changed() => {
                if *suspend_rx.borrow_and_update() {
                    info!("ESPHome: suspended by group");
                    return VoiceLoopExit::Reload(cfg);
                }
            }
            cmd = recv_cmd(res) => {
                let (_, fp) = psk_status(key_path);
                if let Some(exit) = handle_idle_cmd(cmd, &mut cfg, res, true, &fp) {
                    return exit;
                }
            }
            accept = listener.accept() => {
                match accept {
                    Ok((stream, addr)) => {
                        // Optional defense-in-depth IP gate before touching Noise handshake.
                        if let Some(allowed) = cfg.allowed_ip {
                            let peer_v4 = match addr.ip() {
                                IpAddr::V4(v4) => Some(v4),
                                IpAddr::V6(v6) => v6.to_ipv4_mapped(),
                            };
                            if peer_v4 != Some(allowed) {
                                let should_log = refused_logged
                                    .is_none_or(|t| t.elapsed() >= REFUSED_LOG_INTERVAL);
                                if should_log {
                                    warn!("ESPHome: refused connection from {} (allowed={})", addr, allowed);
                                    refused_logged = Some(Instant::now());
                                }
                                drop(stream);
                                continue;
                            }
                        }

                        info!("ESPHome: client connected from {}", addr);
                        set_tcp_keepalive(&stream);
                        let node_name = node_name_for_device(&cfg.device_name);
                        let (r, w) = stream.into_split();
                        let (noise_reader, noise_writer) = match accept_handshake(
                            r, w, &psk, &node_name, &mac_lower,
                        )
                        .await
                        {
                            Ok(pair) => pair,
                            Err(e) => {
                                warn!("ESPHome: handshake failed from {}: {}", addr, e);
                                continue;
                            }
                        };

                        let mut session = EsphomeSession::new(
                            cfg.clone(),
                            node_name,
                            mac_upper.clone(),
                            addr.ip(),
                            noise::psk_fingerprint(&psk),
                            res,
                            false,
                        );
                        let exit = session.run(noise_reader, noise_writer, res, ctx, suspend_rx).await;
                        session.cleanup(res);
                        ctx.health.inc_msg();
                        if let Some(exit) = exit {
                            return exit;
                        }
                        cfg = session.cfg;
                        let (_, fp) = psk_status(key_path);
                        let detail = if let Some(ip) = cfg.allowed_ip {
                            format!("Waiting for Home Assistant ({ip} only)")
                        } else {
                            "Waiting for Home Assistant (Noise encrypted)".to_string()
                        };
                        broadcast_idle_status(res, &cfg, false, "idle", true, &fp, &detail);
                    }
                    Err(e) => warn!("ESPHome: accept error: {}", e),
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn bind_listener(port: u16) -> Result<tokio::net::TcpListener> {
    let socket = tokio::net::TcpSocket::new_v4().context("create ESPHome socket")?;
    socket.set_reuseaddr(true).ok();
    socket
        .bind(std::net::SocketAddr::from(([0, 0, 0, 0], port)))
        .context("bind ESPHome TCP")?;
    socket.listen(16).context("listen ESPHome TCP")
}

#[cfg(target_os = "linux")]
async fn recv_cmd(res: &mut VoiceResources) -> Option<VoiceSubsystemCmd> {
    if let Some(ref mut rx) = res.cmd_rx {
        rx.recv().await
    } else {
        std::future::pending().await
    }
}

#[cfg(target_os = "linux")]
fn effective_port(cfg: &VoiceRuntimeConfig) -> u16 {
    if cfg.esphome_port == 0 {
        DEFAULT_PORT
    } else {
        cfg.esphome_port
    }
}

#[cfg(target_os = "linux")]
fn waiting_detail(cfg: &VoiceRuntimeConfig, has_key: bool) -> String {
    if !has_key {
        "Generate or set a Noise encryption key to enable ESPHome".to_string()
    } else if let Some(ip) = cfg.allowed_ip {
        format!("Waiting for Home Assistant ({ip} only)")
    } else {
        "Waiting for Home Assistant (Noise encrypted)".to_string()
    }
}

#[cfg(target_os = "linux")]
fn handle_idle_cmd(
    cmd: Option<VoiceSubsystemCmd>,
    cfg: &mut VoiceRuntimeConfig,
    res: &VoiceResources,
    has_key: bool,
    fp: &str,
) -> Option<VoiceLoopExit> {
    match cmd? {
        VoiceSubsystemCmd::UpdateConfig(new_cfg) => {
            let needs_reload = new_cfg.enabled != cfg.enabled
                || new_cfg.normalized_protocol() != cfg.normalized_protocol()
                || effective_port(&new_cfg) != effective_port(cfg)
                || new_cfg.allowed_ip != cfg.allowed_ip
                || new_cfg.device_name != cfg.device_name;
            *cfg = new_cfg;
            if needs_reload {
                return Some(VoiceLoopExit::Reload(cfg.clone()));
            }
            let detail = waiting_detail(cfg, has_key);
            broadcast_idle_status(res, cfg, false, "idle", has_key, fp, &detail);
            None
        }
        VoiceSubsystemCmd::EsphomeKeyUpdated => Some(VoiceLoopExit::Reload(cfg.clone())),
        VoiceSubsystemCmd::RequestStatus => {
            let detail = waiting_detail(cfg, has_key);
            broadcast_idle_status(res, cfg, false, "idle", has_key, fp, &detail);
            None
        }
        VoiceSubsystemCmd::Trigger => {
            info!("ESPHome: PTT trigger ignored (no Home Assistant connected)");
            None
        }
        VoiceSubsystemCmd::CancelAlert => None,
    }
}

#[cfg(target_os = "linux")]
fn broadcast_idle_status(
    res: &VoiceResources,
    cfg: &VoiceRuntimeConfig,
    connected: bool,
    state: &str,
    has_key: bool,
    fp: &str,
    detail: &str,
) {
    res.interruptible.store(false, Ordering::Release);
    if let Some(ref tx) = res.ws_tx {
        let msg = ServerMsg::VoiceStatus(VoiceStatus {
            protocol: "esphome".into(),
            enabled: cfg.enabled,
            connected,
            state: state.into(),
            port: effective_port(cfg),
            wake_word: String::new(),
            last_transcript: String::new(),
            led_style: normalize_led_style(&cfg.led_style),
            local_vad: cfg.local_vad,
            esphome_has_key: has_key,
            esphome_key_fingerprint: fp.to_string(),
            status_detail: detail.to_string(),
        });
        if let Ok(json) = serde_json::to_string(&msg) {
            let _ = tx.send(json);
        }
    }
}

#[cfg(target_os = "linux")]
struct ActivePlayback {
    rx: mpsc::Receiver<Vec<i32>>,
    done_rx: oneshot::Receiver<Result<(), String>>,
    task: JoinHandle<()>,
    eof: bool,
    result_ok: bool,
    needs_announce_finished: bool,
    start_conversation_after: bool,
    is_announcement: bool,
}

#[cfg(target_os = "linux")]
struct EsphomeSession {
    cfg: VoiceRuntimeConfig,
    node_name: String,
    mac_upper: String,
    peer_ip: IpAddr,
    key_fingerprint: String,
    allow_loopback_audio: bool,
    // Subscription & pipeline state
    va_subscribed: bool,
    streaming_mic: bool,
    wake_word_available: bool,
    mic_accum: Vec<i16>,
    vad: LocalVad,
    ptt_active: bool,
    ignore_stale_run_end: bool,
    continue_conversation: bool,
    conversation_id: String,
    early_tts_url: Option<String>,
    tts_started_early: bool,
    rearm_at: Option<Instant>,
    // Status & watchdogs
    phase: String,
    wake_word: String,
    last_transcript: String,
    status_detail: String,
    phase_deadline: Option<Instant>,
    error_clear_at: Option<Instant>,
    last_rx_at: Instant,
    // Audio playback & timer chime
    tts_queue: VecDeque<i32>,
    playback: Option<ActivePlayback>,
    timer_chime_active: bool,
    timer_deadline: Option<Instant>,
    // Scoped media_player state
    volume: u8,
    pre_mute_volume: u8,
    output_muted: bool,
    mp_state: MediaPlayerState,
}

#[cfg(target_os = "linux")]
impl EsphomeSession {
    fn new(
        cfg: VoiceRuntimeConfig,
        node_name: String,
        mac_upper: String,
        peer_ip: IpAddr,
        key_fingerprint: String,
        res: &VoiceResources,
        allow_loopback_audio: bool,
    ) -> Self {
        let initial_vol = res.current_volume.load(Ordering::Acquire).min(100);
        Self {
            cfg,
            node_name,
            mac_upper,
            peer_ip,
            key_fingerprint,
            allow_loopback_audio,
            va_subscribed: false,
            streaming_mic: false,
            wake_word_available: true,
            mic_accum: Vec::with_capacity(MIC_FRAME_SAMPLES * 2),
            vad: LocalVad::new(),
            ptt_active: false,
            ignore_stale_run_end: false,
            continue_conversation: false,
            conversation_id: String::new(),
            early_tts_url: None,
            tts_started_early: false,
            rearm_at: None,
            phase: "idle".to_string(),
            wake_word: String::new(),
            last_transcript: String::new(),
            status_detail: "Connected (Noise encrypted)".to_string(),
            phase_deadline: None,
            error_clear_at: None,
            last_rx_at: Instant::now(),
            tts_queue: VecDeque::new(),
            playback: None,
            timer_chime_active: false,
            timer_deadline: None,
            volume: initial_vol,
            pre_mute_volume: initial_vol.max(20),
            output_muted: false,
            mp_state: MediaPlayerState::Idle,
        }
    }

    async fn run(
        &mut self,
        mut reader: noise::NoiseReader<tokio::net::tcp::OwnedReadHalf>,
        mut writer: NoiseWriter<OwnedWriteHalf>,
        res: &mut VoiceResources,
        ctx: &SubsystemContext,
        suspend_rx: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Option<VoiceLoopExit> {
        self.broadcast_status(res, true);

        let (pkt_tx, mut pkt_rx) = mpsc::channel::<Result<Option<(u16, Vec<u8>)>>>(64);
        let reader_task = tokio::spawn(async move {
            loop {
                let item = reader.read_packet().await;
                let done = matches!(&item, Ok(None) | Err(_));
                if pkt_tx.send(item).await.is_err() || done {
                    break;
                }
            }
        });

        let mut cmd_rx = res.cmd_rx.take();
        let mut mic_rx = res.mic_rx.take();
        let mut ws_rx = res.ws_tx.as_ref().map(|tx| tx.subscribe());
        let mut shutdown_rx = ctx.shutdown.resubscribe();
        let mut pace_tick = tokio::time::interval(Duration::from_millis(30));
        pace_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut ping_tick = tokio::time::interval(KEEPALIVE_INTERVAL);
        ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Consume immediate first ping tick.
        ping_tick.tick().await;

        let mut exit_reason: Option<VoiceLoopExit> = None;

        loop {
            tokio::select! {
                biased;
                _ = shutdown_rx.recv() => {
                    exit_reason = Some(VoiceLoopExit::Shutdown);
                    break;
                }
                Ok(()) = suspend_rx.changed() => {
                    if *suspend_rx.borrow_and_update() {
                        info!("ESPHome: suspended by group during session");
                        exit_reason = Some(VoiceLoopExit::Reload(self.cfg.clone()));
                        break;
                    }
                }
                pkt = pkt_rx.recv() => {
                    match pkt {
                        Some(Ok(Some((msg_type, payload)))) => {
                            self.last_rx_at = Instant::now();
                            match self.handle_packet(msg_type, &payload, &mut writer, res, ctx).await {
                                Ok(true) => {}
                                Ok(false) => break,
                                Err(e) => {
                                    warn!("ESPHome: packet {} error: {}", msg_type, e);
                                    break;
                                }
                            }
                        }
                        Some(Ok(None)) | None => {
                            info!("ESPHome: client disconnected");
                            break;
                        }
                        Some(Err(e)) => {
                            warn!("ESPHome: read error: {}", e);
                            break;
                        }
                    }
                }
                cmd = async {
                    if let Some(ref mut rx) = cmd_rx {
                        rx.recv().await
                    } else {
                        std::future::pending().await
                    }
                } => {
                    if let Some(cmd) = cmd {
                        if let Some(exit) = self.handle_cmd(cmd, &mut writer, res).await {
                            exit_reason = Some(exit);
                            break;
                        }
                    }
                }
                ws_msg = async {
                    if let Some(ref mut rx) = ws_rx {
                        rx.recv().await
                    } else {
                        std::future::pending().await
                    }
                } => {
                    if let Ok(json) = ws_msg {
                        if let Ok(ServerMsg::VolumeChanged { level, .. }) = serde_json::from_str::<ServerMsg>(&json) {
                            let clamped = level.min(100);
                            if clamped != self.volume {
                                self.volume = clamped;
                                if clamped > 0 {
                                    self.output_muted = false;
                                }
                                let _ = self.send_mp_state(&mut writer).await;
                            }
                        }
                    }
                }
                mic_data = async {
                    if let Some(ref mut consumer) = mic_rx {
                        consumer.rx.recv().await
                    } else {
                        std::future::pending().await
                    }
                } => {
                    match mic_data {
                        Some(samples) => {
                            if self.streaming_mic && self.playback.is_none() {
                                if let Err(e) = self.handle_mic_chunk(&samples, &mut writer).await {
                                    warn!("ESPHome: mic write error: {}", e);
                                    break;
                                }
                            }
                        }
                        None => {
                            warn!("ESPHome: mic capture channel closed");
                            break;
                        }
                    }
                }
                _ = ping_tick.tick() => {
                    if self.last_rx_at.elapsed() >= KEEPALIVE_TIMEOUT {
                        warn!("ESPHome: keepalive timeout — closing session");
                        break;
                    }
                    if writer.write_packet(MSG_PING_REQUEST, &[]).await.is_err() {
                        warn!("ESPHome: ping write failed — closing session");
                        break;
                    }
                }
                _ = pace_tick.tick() => {
                    if !self.on_pace_tick(&mut writer, res).await {
                        break;
                    }
                }
            }
        }

        reader_task.abort();
        res.cmd_rx = cmd_rx;
        res.mic_rx = mic_rx;
        exit_reason
    }

    async fn handle_packet(
        &mut self,
        msg_type: u16,
        payload: &[u8],
        writer: &mut NoiseWriter<OwnedWriteHalf>,
        res: &VoiceResources,
        ctx: &SubsystemContext,
    ) -> Result<bool> {
        match msg_type {
            MSG_HELLO_REQUEST => {
                let req = HelloRequest::decode(payload)?;
                info!(
                    "ESPHome: Hello from '{}' (API {}.{})",
                    req.client_info, req.api_version_major, req.api_version_minor
                );
                let resp = encode_hello_response(
                    encore_common::VERSION,
                    &self.node_name,
                    KEEPALIVE_INTERVAL.as_secs() as u32,
                );
                writer.write_packet(MSG_HELLO_RESPONSE, &resp).await?;
            }
            MSG_DEVICE_INFO_REQUEST => {
                let resp = encode_device_info_response(&DeviceInfoFields {
                    name: &self.node_name,
                    mac_upper: &self.mac_upper,
                    version: encore_common::VERSION,
                    friendly_name: &self.cfg.device_name,
                    voice_assistant_feature_flags: VOICE_ASSISTANT_FEATURES,
                });
                writer.write_packet(MSG_DEVICE_INFO_RESPONSE, &resp).await?;
            }
            MSG_DEVICE_CAPABILITIES_REQUEST => {
                let resp = encode_device_capabilities_response(VOICE_ASSISTANT_FEATURES);
                writer
                    .write_packet(MSG_DEVICE_CAPABILITIES_RESPONSE, &resp)
                    .await?;
            }
            MSG_LIST_ENTITIES_REQUEST => {
                let mp = encode_list_entities_media_player(
                    MEDIA_PLAYER_KEY,
                    crate::voice::audio::MIXER_RATE,
                );
                writer
                    .write_packet(MSG_LIST_ENTITIES_MEDIA_PLAYER_RESPONSE, &mp)
                    .await?;
                writer
                    .write_packet(MSG_LIST_ENTITIES_DONE_RESPONSE, &[])
                    .await?;
            }
            MSG_SUBSCRIBE_STATES_REQUEST => {
                self.send_mp_state(writer).await?;
            }
            MSG_PING_REQUEST => {
                writer.write_packet(MSG_PING_RESPONSE, &[]).await?;
            }
            MSG_PING_RESPONSE => {}
            MSG_DISCONNECT_REQUEST => {
                let _ = writer.write_packet(MSG_DISCONNECT_RESPONSE, &[]).await;
                return Ok(false);
            }
            MSG_SUBSCRIBE_LOGS_REQUEST
            | MSG_SUBSCRIBE_HA_SERVICES_REQUEST
            | MSG_SUBSCRIBE_HA_STATES_REQUEST
            | MSG_VOICE_ASSISTANT_SET_CONFIGURATION => {}
            MSG_VOICE_ASSISTANT_CONFIGURATION_REQUEST => {
                let resp = encode_empty_voice_assistant_configuration_response();
                writer
                    .write_packet(MSG_VOICE_ASSISTANT_CONFIGURATION_RESPONSE, &resp)
                    .await?;
            }
            MSG_SUBSCRIBE_VOICE_ASSISTANT_REQUEST => {
                let req = SubscribeVoiceAssistantRequest::decode(payload)?;
                self.va_subscribed = req.subscribe;
                info!(
                    "ESPHome: voice subscription updated (subscribed={}, flags={})",
                    self.va_subscribed, req.flags
                );
                if self.va_subscribed {
                    self.wake_word_available = true;
                    self.status_detail = "Ready (HA wake word + Push-to-Talk)".to_string();
                    self.broadcast_status(res, true);
                    self.start_wake_pipeline(writer).await?;
                } else {
                    self.streaming_mic = false;
                    self.mic_accum.clear();
                    self.rearm_at = None;
                }
            }
            MSG_VOICE_ASSISTANT_RESPONSE => {
                let resp = VoiceAssistantResponse::decode(payload)?;
                if resp.error {
                    warn!("ESPHome: HA returned error starting voice pipeline");
                    self.streaming_mic = false;
                    self.ptt_active = false;
                    self.phase = "idle".to_string();
                    self.phase_deadline = None;
                    res.slot.set_duck_requested(false);
                    self.send_led(res, LedCmd::VoiceDone);
                    if self.va_subscribed && self.wake_word_available {
                        self.rearm_at = Some(Instant::now() + Duration::from_secs(2));
                    }
                    self.broadcast_status(res, true);
                } else if resp.port == 0 {
                    self.streaming_mic = true;
                    self.mic_accum.clear();
                    self.vad.reset();
                } else {
                    // Option B2 uses TCP API audio only (port == 0).
                    warn!("ESPHome: unexpected UDP audio port {} from HA", resp.port);
                }
            }
            MSG_VOICE_ASSISTANT_EVENT_RESPONSE => {
                let ev = VoiceAssistantEventResponse::decode(payload)?;
                self.handle_va_event(ev, writer, res, ctx).await?;
            }
            MSG_VOICE_ASSISTANT_TIMER_EVENT_RESPONSE => {
                let ev = VoiceAssistantTimerEventResponse::decode(payload)?;
                self.handle_timer_event(ev, res);
            }
            MSG_VOICE_ASSISTANT_ANNOUNCE_REQUEST => {
                let req = VoiceAssistantAnnounceRequest::decode(payload)?;
                self.handle_announce(req, writer, res).await?;
            }
            MSG_MEDIA_PLAYER_COMMAND_REQUEST => {
                let cmd = MediaPlayerCommandRequest::decode(payload)?;
                if cmd.key == MEDIA_PLAYER_KEY {
                    self.handle_mp_command(cmd, writer, res).await?;
                }
            }
            other => {
                debug!("ESPHome: ignoring message type {}", other);
            }
        }
        Ok(true)
    }

    async fn handle_va_event(
        &mut self,
        ev: VoiceAssistantEventResponse,
        writer: &mut NoiseWriter<OwnedWriteHalf>,
        res: &VoiceResources,
        ctx: &SubsystemContext,
    ) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        match ev.event_type {
            VoiceAssistantEvent::RunStart => {
                self.ignore_stale_run_end = false;
                self.early_tts_url = ev
                    .get("url")
                    .filter(|u| !u.is_empty())
                    .map(|s| s.to_string());
                self.tts_started_early = false;
                self.continue_conversation = false;
            }
            VoiceAssistantEvent::WakeWordStart => {
                if self.playback.is_none() && self.phase != "timer" && !self.ptt_active {
                    self.error_clear_at = None;
                    res.slot.set_duck_requested(false);
                    if self.phase != "idle" {
                        self.phase = "idle".to_string();
                        self.phase_deadline = None;
                        self.send_voice_cmd(res, VoiceCmd::PipelineComplete);
                        self.send_led(res, LedCmd::VoiceDone);
                        self.broadcast_status(res, true);
                    }
                }
            }
            VoiceAssistantEvent::WakeWordEnd | VoiceAssistantEvent::SttStart => {
                if ev.event_type == VoiceAssistantEvent::WakeWordEnd {
                    self.wake_word = ev
                        .get("wake_word_phrase")
                        .unwrap_or("wake_word")
                        .to_string();
                    info!("ESPHome: wake word detected ('{}')", self.wake_word);
                    ctx.health.beat(now);
                    ctx.health.inc_msg();
                }
                self.stop_timer_chime(res);
                self.error_clear_at = None;
                self.phase = "listening".to_string();
                self.phase_deadline = Some(Instant::now() + LISTENING_TIMEOUT);
                res.slot.set_duck_requested(true);
                self.send_voice_cmd(res, VoiceCmd::PipelineStarted);
                self.send_voice_led(
                    res,
                    "L_101_c_listening",
                    true,
                    LedAnimation::CortanaListening,
                );
                self.broadcast_status(res, true);
            }
            VoiceAssistantEvent::SttVadEnd => {
                self.stop_mic_stream(writer).await;
                self.phase = "thinking".to_string();
                self.phase_deadline = Some(Instant::now() + THINKING_TIMEOUT);
                self.send_voice_led(res, "L_104_c_thinking", true, LedAnimation::CortanaThinking);
                self.broadcast_status(res, true);
            }
            VoiceAssistantEvent::SttEnd => {
                self.stop_mic_stream(writer).await;
                if let Some(text) = ev.get("text") {
                    info!("ESPHome: STT \"{}\"", text);
                    self.last_transcript = text.to_string();
                }
                self.phase = "thinking".to_string();
                self.phase_deadline = Some(Instant::now() + THINKING_TIMEOUT);
                self.send_voice_led(res, "L_104_c_thinking", true, LedAnimation::CortanaThinking);
                self.broadcast_status(res, true);
            }
            VoiceAssistantEvent::IntentProgress => {
                if ev.get("tts_start_streaming") == Some("1") {
                    if let Some(url) = self.early_tts_url.take() {
                        info!("ESPHome: starting early streaming TTS");
                        self.tts_started_early = true;
                        self.start_url_playback(
                            None,
                            Some(url),
                            true, // needs VoiceAssistantAnnounceFinished in Option B2
                            false,
                            true,
                            writer,
                            res,
                        )
                        .await;
                    }
                }
            }
            VoiceAssistantEvent::IntentEnd => {
                if let Some(cid) = ev.get("conversation_id") {
                    self.conversation_id = cid.to_string();
                }
                self.continue_conversation = ev.get("continue_conversation") == Some("1");
            }
            VoiceAssistantEvent::TtsStart => {
                self.phase = "speaking".to_string();
                self.phase_deadline = None;
                self.send_voice_cmd(res, VoiceCmd::TtsStarted);
                self.send_voice_led(
                    res,
                    "L_105_c_cortanaspeaking",
                    true,
                    LedAnimation::CortanaSpeaking { level: 30 },
                );
                self.broadcast_status(res, true);
            }
            VoiceAssistantEvent::TtsEnd => {
                if self.tts_started_early {
                    self.tts_started_early = false;
                } else if let Some(url) = ev.get("url").filter(|u| !u.is_empty()) {
                    self.start_url_playback(
                        None,
                        Some(url.to_string()),
                        true, // HA waits on VoiceAssistantAnnounceFinished in Option B2
                        false,
                        true,
                        writer,
                        res,
                    )
                    .await;
                }
            }
            VoiceAssistantEvent::RunEnd => {
                if self.ignore_stale_run_end {
                    self.ignore_stale_run_end = false;
                    debug!("ESPHome: ignoring stale RunEnd from replaced wake-word run");
                    return Ok(());
                }
                self.stop_mic_stream(writer).await;
                if self.playback.is_none() && self.phase != "timer" {
                    self.ptt_active = false;
                    self.continue_conversation = false;
                    self.phase = "idle".to_string();
                    self.phase_deadline = None;
                    res.slot.set_duck_requested(false);
                    self.send_voice_cmd(res, VoiceCmd::PipelineComplete);
                    self.send_led(res, LedCmd::VoiceDone);
                    self.broadcast_status(res, true);
                    if self.va_subscribed && self.wake_word_available {
                        self.rearm_at = Some(Instant::now() + Duration::from_millis(150));
                    }
                }
            }
            VoiceAssistantEvent::Error => {
                let code = ev.get("code").unwrap_or("");
                let message = ev.get("message").unwrap_or("");
                match code {
                    "wake-word-timeout" | "wake_word_detection_aborted" | "no_wake_word" => {
                        debug!("ESPHome: ignoring benign wake-word event '{code}'");
                    }
                    "wake-provider-missing" | "wake-engine-missing" => {
                        warn!("ESPHome: HA has no wake word engine ({code}); PTT remains active");
                        self.stop_mic_stream(writer).await;
                        self.wake_word_available = false;
                        self.rearm_at = None;
                        self.phase = "idle".to_string();
                        self.phase_deadline = None;
                        self.status_detail =
                            "No wake word engine in Home Assistant (Push-to-Talk ready)"
                                .to_string();
                        res.slot.set_duck_requested(false);
                        self.send_led(res, LedCmd::VoiceDone);
                        self.broadcast_status(res, true);
                    }
                    _ => {
                        warn!("ESPHome: voice error '{code}': {message}");
                        self.stop_mic_stream(writer).await;
                        self.continue_conversation = false;
                        self.ptt_active = false;
                        self.phase = "error".to_string();
                        self.phase_deadline = None;
                        self.error_clear_at = Some(Instant::now() + Duration::from_millis(1800));
                        res.slot.set_duck_requested(false);
                        self.send_voice_cmd(res, VoiceCmd::Abort);
                        self.send_voice_led(
                            res,
                            "L_108_c_error",
                            false,
                            LedAnimation::CortanaError,
                        );
                        self.broadcast_status(res, true);
                        if self.va_subscribed && self.wake_word_available {
                            self.rearm_at = Some(Instant::now() + Duration::from_secs(2));
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_timer_event(&mut self, ev: VoiceAssistantTimerEventResponse, res: &VoiceResources) {
        match ev.event_type {
            VoiceAssistantTimerEvent::Started | VoiceAssistantTimerEvent::Updated => {
                debug!(
                    "ESPHome: timer {:?} id='{}' '{}' ({}/{}s left, active={})",
                    ev.event_type,
                    ev.timer_id,
                    ev.name,
                    ev.seconds_left,
                    ev.total_seconds,
                    ev.is_active
                );
            }
            VoiceAssistantTimerEvent::Finished => {
                info!("ESPHome: timer '{}' finished — starting chime", ev.name);
                self.phase = "timer".to_string();
                self.phase_deadline = None;
                self.timer_chime_active = true;
                self.timer_deadline = Some(Instant::now() + Duration::from_secs(60));
                res.slot.set_active(true);
                res.slot.set_duck_requested(true);
                if self.playback.is_none() {
                    self.tts_queue.clear();
                    self.tts_queue.extend(generate_timer_chime_cycle());
                    self.pump_tts(res);
                }
                self.send_voice_led(res, "L_112_c_timer", true, LedAnimation::CortanaError);
                self.broadcast_status(res, true);
            }
            VoiceAssistantTimerEvent::Cancelled => {
                self.stop_timer_chime(res);
                if self.phase == "timer" {
                    self.phase = "idle".to_string();
                    self.send_led(res, LedCmd::VoiceDone);
                    self.broadcast_status(res, true);
                }
            }
            VoiceAssistantTimerEvent::Unknown(_) => {}
        }
    }

    async fn handle_announce(
        &mut self,
        req: VoiceAssistantAnnounceRequest,
        writer: &mut NoiseWriter<OwnedWriteHalf>,
        res: &VoiceResources,
    ) -> Result<()> {
        info!(
            "ESPHome: announce (text='{}', start_conversation={})",
            req.text, req.start_conversation
        );
        self.stop_timer_chime(res);
        self.abort_playback(writer, res, true).await;
        if self.streaming_mic {
            self.stop_mic_stream(writer).await;
            let stop_msg = encode_voice_assistant_request(false, "", 0);
            let _ = writer
                .write_packet(MSG_VOICE_ASSISTANT_REQUEST, &stop_msg)
                .await;
        }
        self.rearm_at = None;
        self.continue_conversation = false;
        self.phase = "speaking".to_string();
        self.phase_deadline = None;

        let pre = (!req.preannounce_media_id.is_empty()).then_some(req.preannounce_media_id);
        let media = (!req.media_id.is_empty()).then_some(req.media_id);

        if pre.is_none() && media.is_none() {
            let fin = encode_voice_assistant_announce_finished(true);
            let _ = writer
                .write_packet(MSG_VOICE_ASSISTANT_ANNOUNCE_FINISHED, &fin)
                .await;
            if req.start_conversation {
                self.start_stt_followup(writer, res).await?;
            } else {
                self.phase = "idle".to_string();
                res.slot.set_duck_requested(false);
                self.send_led(res, LedCmd::VoiceDone);
                self.broadcast_status(res, true);
                if self.va_subscribed && self.wake_word_available {
                    self.rearm_at = Some(Instant::now() + Duration::from_millis(150));
                }
            }
            return Ok(());
        }

        self.start_url_playback(pre, media, true, req.start_conversation, true, writer, res)
            .await;
        Ok(())
    }

    async fn handle_mp_command(
        &mut self,
        cmd: MediaPlayerCommandRequest,
        writer: &mut NoiseWriter<OwnedWriteHalf>,
        res: &VoiceResources,
    ) -> Result<()> {
        if cmd.has_volume {
            let v = (cmd.volume.clamp(0.0, 1.0) * 100.0).round() as u8;
            self.volume = v;
            self.output_muted = false;
            res.current_volume.store(v, Ordering::Release);
            if let Some(ref tx) = res.vol_tx {
                let _ = tx.try_send(v);
            }
            self.send_mp_state(writer).await?;
        }
        if cmd.has_command {
            match MediaPlayerCommand::from(cmd.command) {
                MediaPlayerCommand::Mute => {
                    if !self.output_muted {
                        self.pre_mute_volume = self.volume.max(10);
                        self.output_muted = true;
                        if let Some(ref tx) = res.vol_tx {
                            let _ = tx.try_send(0);
                        }
                        self.send_mp_state(writer).await?;
                    }
                }
                MediaPlayerCommand::Unmute => {
                    if self.output_muted {
                        self.output_muted = false;
                        self.volume = self.pre_mute_volume;
                        if let Some(ref tx) = res.vol_tx {
                            let _ = tx.try_send(self.volume);
                        }
                        self.send_mp_state(writer).await?;
                    }
                }
                MediaPlayerCommand::Stop => {
                    self.stop_timer_chime(res);
                    self.abort_playback(writer, res, true).await;
                    self.phase = "idle".to_string();
                    self.mp_state = MediaPlayerState::Idle;
                    res.slot.set_duck_requested(false);
                    self.send_led(res, LedCmd::VoiceDone);
                    self.send_mp_state(writer).await?;
                    self.broadcast_status(res, true);
                }
                _ => {}
            }
        }
        if cmd.has_media_url && !cmd.media_url.is_empty() {
            self.stop_timer_chime(res);
            self.abort_playback(writer, res, true).await;
            self.start_url_playback(
                None,
                Some(cmd.media_url),
                false,
                false,
                cmd.has_announcement && cmd.announcement,
                writer,
                res,
            )
            .await;
        }
        Ok(())
    }

    async fn handle_cmd(
        &mut self,
        cmd: VoiceSubsystemCmd,
        writer: &mut NoiseWriter<OwnedWriteHalf>,
        res: &VoiceResources,
    ) -> Option<VoiceLoopExit> {
        match cmd {
            VoiceSubsystemCmd::Trigger => {
                self.stop_timer_chime(res);
                self.abort_playback(writer, res, true).await;
                if self.streaming_mic {
                    self.streaming_mic = false;
                    self.mic_accum.clear();
                }
                self.continue_conversation = false;
                if let Err(e) = self.start_stt_ptt(writer, res).await {
                    warn!("ESPHome: PTT trigger failed: {}", e);
                }
            }
            VoiceSubsystemCmd::CancelAlert => {
                if self.playback.is_some() {
                    info!("ESPHome: playback interrupted by button");
                    self.continue_conversation = false;
                    self.abort_playback(writer, res, true).await;
                    self.phase = "idle".to_string();
                    self.mp_state = MediaPlayerState::Idle;
                    res.slot.set_duck_requested(false);
                    self.send_voice_cmd(res, VoiceCmd::TtsDone);
                    self.send_led(res, LedCmd::VoiceDone);
                    let _ = self.send_mp_state(writer).await;
                    self.broadcast_status(res, true);
                    if self.va_subscribed && self.wake_word_available {
                        self.rearm_at = Some(Instant::now() + Duration::from_millis(150));
                    }
                } else if self.phase == "timer" {
                    info!("ESPHome: timer alert cancelled by button");
                    self.stop_timer_chime(res);
                    self.phase = "idle".to_string();
                    self.send_led(res, LedCmd::VoiceDone);
                    self.broadcast_status(res, true);
                }
            }
            VoiceSubsystemCmd::RequestStatus => {
                self.broadcast_status(res, true);
            }
            VoiceSubsystemCmd::UpdateConfig(new_cfg) => {
                let needs_reload = new_cfg.enabled != self.cfg.enabled
                    || new_cfg.normalized_protocol() != self.cfg.normalized_protocol()
                    || effective_port(&new_cfg) != effective_port(&self.cfg)
                    || new_cfg.allowed_ip != self.cfg.allowed_ip
                    || new_cfg.device_name != self.cfg.device_name;
                self.cfg = new_cfg;
                if needs_reload {
                    return Some(VoiceLoopExit::Reload(self.cfg.clone()));
                }
                self.vad.reset();
                self.broadcast_status(res, true);
            }
            VoiceSubsystemCmd::EsphomeKeyUpdated => {
                info!("ESPHome: Noise key rotated — disconnecting active session");
                return Some(VoiceLoopExit::Reload(self.cfg.clone()));
            }
        }
        None
    }

    async fn start_wake_pipeline(
        &mut self,
        writer: &mut NoiseWriter<OwnedWriteHalf>,
    ) -> Result<()> {
        self.rearm_at = None;
        self.ptt_active = false;
        self.vad.reset();
        let req =
            encode_voice_assistant_request(true, "", VA_REQUEST_USE_WAKE_WORD | VA_REQUEST_USE_VAD);
        writer
            .write_packet(MSG_VOICE_ASSISTANT_REQUEST, &req)
            .await?;
        info!("ESPHome: armed HA wake-word pipeline");
        Ok(())
    }

    async fn start_stt_ptt(
        &mut self,
        writer: &mut NoiseWriter<OwnedWriteHalf>,
        res: &VoiceResources,
    ) -> Result<()> {
        self.rearm_at = None;
        self.ptt_active = true;
        self.ignore_stale_run_end = self.va_subscribed && self.wake_word_available;
        self.conversation_id.clear();
        self.error_clear_at = None;
        self.phase = "listening".to_string();
        self.phase_deadline = Some(Instant::now() + LISTENING_TIMEOUT);
        res.slot.set_duck_requested(true);
        self.send_voice_cmd(res, VoiceCmd::PipelineStarted);
        self.send_voice_led(
            res,
            "L_101_c_listening",
            true,
            LedAnimation::CortanaListening,
        );
        self.broadcast_status(res, true);
        let req = encode_voice_assistant_request(true, "", VA_REQUEST_USE_VAD);
        writer
            .write_packet(MSG_VOICE_ASSISTANT_REQUEST, &req)
            .await?;
        info!("ESPHome: Push-to-Talk triggered (STT -> TTS)");
        Ok(())
    }

    async fn start_stt_followup(
        &mut self,
        writer: &mut NoiseWriter<OwnedWriteHalf>,
        res: &VoiceResources,
    ) -> Result<()> {
        self.rearm_at = None;
        self.ptt_active = true;
        self.error_clear_at = None;
        self.phase = "listening".to_string();
        self.phase_deadline = Some(Instant::now() + LISTENING_TIMEOUT);
        res.slot.set_duck_requested(true);
        self.send_voice_cmd(res, VoiceCmd::PipelineStarted);
        self.send_voice_led(
            res,
            "L_101_c_listening",
            true,
            LedAnimation::CortanaListening,
        );
        self.broadcast_status(res, true);
        let req = encode_voice_assistant_request(true, &self.conversation_id, VA_REQUEST_USE_VAD);
        writer
            .write_packet(MSG_VOICE_ASSISTANT_REQUEST, &req)
            .await?;
        info!("ESPHome: started follow-up listening turn");
        Ok(())
    }

    async fn stop_mic_stream(&mut self, writer: &mut NoiseWriter<OwnedWriteHalf>) {
        if self.streaming_mic {
            self.streaming_mic = false;
            self.mic_accum.clear();
            let end = encode_voice_assistant_audio(&[], true);
            let _ = writer.write_packet(MSG_VOICE_ASSISTANT_AUDIO, &end).await;
        }
    }

    async fn handle_mic_chunk(
        &mut self,
        samples: &[i16],
        writer: &mut NoiseWriter<OwnedWriteHalf>,
    ) -> Result<()> {
        let force_stream = self.phase == "listening" || self.ptt_active;
        if self.cfg.local_vad && !force_stream {
            for chunk in self.vad.process(samples) {
                self.mic_accum.extend_from_slice(&chunk);
            }
        } else {
            self.mic_accum.extend_from_slice(samples);
        }

        while self.mic_accum.len() >= MIC_FRAME_SAMPLES {
            let mut bytes = Vec::with_capacity(MIC_FRAME_SAMPLES * 2);
            for s in self.mic_accum.drain(..MIC_FRAME_SAMPLES) {
                bytes.extend_from_slice(&s.to_le_bytes());
            }
            let frame = encode_voice_assistant_audio(&bytes, false);
            writer
                .write_packet(MSG_VOICE_ASSISTANT_AUDIO, &frame)
                .await?;
        }
        Ok(())
    }

    async fn start_url_playback(
        &mut self,
        preannounce_url: Option<String>,
        media_url: Option<String>,
        needs_announce_finished: bool,
        start_conversation_after: bool,
        is_announcement: bool,
        writer: &mut NoiseWriter<OwnedWriteHalf>,
        res: &VoiceResources,
    ) {
        self.tts_queue.clear();
        res.slot.clear();
        res.slot.set_duck_requested(true);
        res.slot.set_active(true);
        self.phase = "speaking".to_string();
        self.phase_deadline = None;
        self.mp_state = if is_announcement {
            MediaPlayerState::Announcing
        } else {
            MediaPlayerState::Playing
        };
        let _ = self.send_mp_state(writer).await;
        self.send_voice_cmd(res, VoiceCmd::TtsStarted);
        self.send_voice_led(
            res,
            "L_105_c_cortanaspeaking",
            true,
            LedAnimation::CortanaSpeaking { level: 30 },
        );

        let (tx, rx) = mpsc::channel::<Vec<i32>>(16);
        let (done_tx, done_rx) = oneshot::channel();
        let peer_ip = self.peer_ip;
        let allow_loopback = self.allow_loopback_audio;

        let task = tokio::spawn(async move {
            let mut result: Result<(), String> = Ok(());
            if let Some(pre) = preannounce_url {
                let res_pre = fetch_wav(&pre, peer_ip, tx.clone(), allow_loopback).await;
                if let Err(AudioStreamError::NotWav(reason)) = res_pre {
                    warn!("ESPHome: preannounce not WAV ({reason}); playing local chime fallback");
                    let _ = tx.send(generate_preannounce_chime()).await;
                } else if let Err(e) = res_pre {
                    warn!("ESPHome: preannounce fetch failed: {e}");
                    let _ = tx.send(generate_preannounce_chime()).await;
                }
            }
            if let Some(media) = media_url {
                if let Err(e) = fetch_wav(&media, peer_ip, tx.clone(), allow_loopback).await {
                    result = Err(e.to_string());
                }
            }
            let _ = done_tx.send(result);
            drop(tx);
        });

        self.playback = Some(ActivePlayback {
            rx,
            done_rx,
            task,
            eof: false,
            result_ok: true,
            needs_announce_finished,
            start_conversation_after,
            is_announcement,
        });
        self.broadcast_status(res, true);
    }

    async fn abort_playback(
        &mut self,
        writer: &mut NoiseWriter<OwnedWriteHalf>,
        res: &VoiceResources,
        report_success: bool,
    ) {
        if let Some(pb) = self.playback.take() {
            pb.task.abort();
            self.tts_queue.clear();
            res.slot.clear();
            res.slot.set_active(false);
            if pb.needs_announce_finished {
                let fin = encode_voice_assistant_announce_finished(report_success);
                let _ = writer
                    .write_packet(MSG_VOICE_ASSISTANT_ANNOUNCE_FINISHED, &fin)
                    .await;
            }
        }
    }

    async fn on_pace_tick(
        &mut self,
        writer: &mut NoiseWriter<OwnedWriteHalf>,
        res: &VoiceResources,
    ) -> bool {
        if let Some(mut pb) = self.playback.take() {
            let mut finished = false;
            loop {
                match pb.rx.try_recv() {
                    Ok(samples) => {
                        let room = MAX_TTS_QUEUE_SAMPLES.saturating_sub(self.tts_queue.len());
                        if samples.len() <= room {
                            self.tts_queue.extend(samples);
                        } else if room > 0 {
                            self.tts_queue.extend(samples.into_iter().take(room));
                            warn!("ESPHome: TTS queue reached 120 s cap, dropping excess");
                        }
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        pb.eof = true;
                        if let Ok(Err(err)) = pb.done_rx.try_recv() {
                            warn!("ESPHome: playback stream error: {err}");
                            pb.result_ok = false;
                        }
                        break;
                    }
                }
            }

            if pb.eof {
                let total = self.tts_queue.len() + res.slot.available();
                let rem = total % 512;
                if rem != 0 {
                    self.tts_queue.extend(std::iter::repeat_n(0i32, 512 - rem));
                }
            }
            self.pump_tts(res);

            if pb.eof && self.tts_queue.is_empty() && res.slot.available() < 512 {
                finished = true;
            }

            if finished {
                self.tts_queue.clear();
                res.slot.clear();
                res.slot.set_active(false);
                self.mp_state = MediaPlayerState::Idle;
                let _ = self.send_mp_state(writer).await;
                if pb.needs_announce_finished {
                    let fin = encode_voice_assistant_announce_finished(pb.result_ok);
                    if writer
                        .write_packet(MSG_VOICE_ASSISTANT_ANNOUNCE_FINISHED, &fin)
                        .await
                        .is_err()
                    {
                        return false;
                    }
                }
                let followup = pb.start_conversation_after
                    || (self.continue_conversation && pb.is_announcement);
                self.continue_conversation = false;
                if followup && self.va_subscribed {
                    if self.start_stt_followup(writer, res).await.is_err() {
                        return false;
                    }
                } else if self.timer_chime_active {
                    self.ptt_active = false;
                    self.phase = "timer".to_string();
                    res.slot.set_active(true);
                    res.slot.set_duck_requested(true);
                    self.send_voice_led(res, "L_112_c_timer", true, LedAnimation::CortanaError);
                    self.broadcast_status(res, true);
                } else {
                    self.ptt_active = false;
                    self.phase = "idle".to_string();
                    res.slot.set_duck_requested(false);
                    self.send_voice_cmd(res, VoiceCmd::TtsDone);
                    self.send_led(res, LedCmd::VoiceDone);
                    self.broadcast_status(res, true);
                    if self.va_subscribed && self.wake_word_available {
                        self.rearm_at = Some(Instant::now() + Duration::from_millis(150));
                    }
                }
            } else {
                self.playback = Some(pb);
            }
        } else if self.timer_chime_active {
            if let Some(deadline) = self.timer_deadline {
                if Instant::now() >= deadline {
                    info!("ESPHome: timer alert auto-stopped after 60 s");
                    self.stop_timer_chime(res);
                    if self.phase == "timer" {
                        self.phase = "idle".to_string();
                        self.send_led(res, LedCmd::VoiceDone);
                        self.broadcast_status(res, true);
                    }
                } else {
                    if self.tts_queue.len() < 9_600 {
                        self.tts_queue.extend(generate_timer_chime_cycle());
                    }
                    self.pump_tts(res);
                }
            }
        }

        if let Some(clear_at) = self.error_clear_at {
            if Instant::now() >= clear_at {
                self.error_clear_at = None;
                if self.phase == "error" {
                    self.phase = "idle".to_string();
                    self.send_led(res, LedCmd::VoiceDone);
                    self.broadcast_status(res, true);
                }
            }
        }

        if let Some(deadline) = self.phase_deadline {
            if Instant::now() >= deadline {
                if matches!(self.phase.as_str(), "listening" | "thinking") {
                    warn!("ESPHome: {} timed out — resetting to idle", self.phase);
                    self.phase_deadline = None;
                    self.ptt_active = false;
                    self.continue_conversation = false;
                    self.stop_mic_stream(writer).await;
                    res.slot.set_duck_requested(false);
                    self.phase = "idle".to_string();
                    self.send_led(res, LedCmd::VoiceDone);
                    self.broadcast_status(res, true);
                    if self.va_subscribed && self.wake_word_available {
                        self.rearm_at = Some(Instant::now() + Duration::from_millis(150));
                    }
                } else {
                    self.phase_deadline = None;
                }
            }
        }

        if let Some(rearm) = self.rearm_at {
            if Instant::now() >= rearm {
                self.rearm_at = None;
                if self.va_subscribed
                    && self.wake_word_available
                    && self.playback.is_none()
                    && !self.streaming_mic
                    && self.phase == "idle"
                    && self.start_wake_pipeline(writer).await.is_err()
                {
                    return false;
                }
            }
        }

        true
    }

    fn pump_tts(&mut self, res: &VoiceResources) {
        let classic = normalize_led_style(&self.cfg.led_style) == "classic";
        if self.tts_queue.is_empty() {
            if classic {
                let tail_level = if res.slot.available() > 0 { 22 } else { 0 };
                self.send_led(res, LedCmd::UpdateSpeakingLevel(tail_level));
            }
            return;
        }
        let cur_avail = res.slot.available();
        if cur_avail >= TARGET_SLOT_SAMPLES {
            return;
        }
        let want = (TARGET_SLOT_SAMPLES - cur_avail).min(self.tts_queue.len());
        let batch: Vec<i32> = self.tts_queue.drain(..want).collect();
        if !batch.is_empty() {
            if classic {
                let level = pcm_i32_speech_level(&batch);
                self.send_led(res, LedCmd::UpdateSpeakingLevel(level));
            }
            let written = res.slot.push(&batch);
            if written < batch.len() {
                for &s in batch[written..].iter().rev() {
                    self.tts_queue.push_front(s);
                }
            }
        }
    }

    fn stop_timer_chime(&mut self, res: &VoiceResources) {
        if !self.timer_chime_active {
            return;
        }
        self.timer_chime_active = false;
        self.timer_deadline = None;
        if self.playback.is_none() {
            self.tts_queue.clear();
            res.slot.clear();
            res.slot.set_active(false);
            res.slot.set_duck_requested(false);
        }
    }

    async fn send_mp_state(&self, writer: &mut NoiseWriter<OwnedWriteHalf>) -> Result<()> {
        let vol = if self.output_muted {
            0.0
        } else {
            self.volume as f32 / 100.0
        };
        let payload =
            encode_media_player_state(MEDIA_PLAYER_KEY, self.mp_state, vol, self.output_muted);
        writer
            .write_packet(MSG_MEDIA_PLAYER_STATE_RESPONSE, &payload)
            .await
    }

    fn send_led(&self, res: &VoiceResources, cmd: LedCmd) {
        if let Some(ref tx) = res.led_tx {
            let _ = tx.try_send(cmd);
        }
    }

    fn send_voice_led(
        &self,
        res: &VoiceResources,
        stock_bin: &str,
        repeat: bool,
        fallback: LedAnimation,
    ) {
        let name = if normalize_led_style(&self.cfg.led_style) == "stock" {
            stock_bin.to_string()
        } else {
            String::new()
        };
        self.send_led(
            res,
            LedCmd::PlayBinOrFallback {
                name,
                repeat,
                fallback,
            },
        );
    }

    fn send_voice_cmd(&self, res: &VoiceResources, cmd: VoiceCmd) {
        if let Some(ref tx) = res.voice_cmd_tx {
            let _ = tx.try_send(cmd);
        }
    }

    fn broadcast_status(&self, res: &VoiceResources, connected: bool) {
        let busy = self.playback.is_some() || self.phase == "timer";
        res.interruptible.store(busy, Ordering::Release);
        if let Some(ref tx) = res.ws_tx {
            let msg = ServerMsg::VoiceStatus(VoiceStatus {
                protocol: "esphome".into(),
                enabled: self.cfg.enabled,
                connected,
                state: self.phase.clone(),
                port: effective_port(&self.cfg),
                wake_word: self.wake_word.clone(),
                last_transcript: self.last_transcript.clone(),
                led_style: normalize_led_style(&self.cfg.led_style),
                local_vad: self.cfg.local_vad,
                esphome_has_key: true,
                esphome_key_fingerprint: self.key_fingerprint.clone(),
                status_detail: self.status_detail.clone(),
            });
            if let Ok(json) = serde_json::to_string(&msg) {
                let _ = tx.send(json);
            }
        }
    }

    fn cleanup(&mut self, res: &VoiceResources) {
        if let Some(pb) = self.playback.take() {
            pb.task.abort();
        }
        self.streaming_mic = false;
        self.va_subscribed = false;
        self.mic_accum.clear();
        self.tts_queue.clear();
        self.timer_chime_active = false;
        self.timer_deadline = None;
        self.phase_deadline = None;
        self.ptt_active = false;
        self.continue_conversation = false;
        self.phase = "idle".to_string();
        res.slot.set_active(false);
        res.slot.set_duck_requested(false);
        res.slot.clear();
        res.interruptible.store(false, Ordering::Release);
        self.send_voice_cmd(res, VoiceCmd::PipelineComplete);
        self.send_led(res, LedCmd::VoiceDone);
    }
}

#[cfg(target_os = "linux")]
async fn fetch_wav(
    url: &str,
    peer_ip: IpAddr,
    tx: mpsc::Sender<Vec<i32>>,
    allow_loopback: bool,
) -> Result<(), AudioStreamError> {
    #[cfg(test)]
    if allow_loopback {
        return http_audio::stream_wav_url_for_test(url, peer_ip, tx).await;
    }
    #[cfg(not(test))]
    let _ = allow_loopback;
    http_audio::stream_wav_url(url, peer_ip, tx).await
}

/// Sanitize device name into mDNS hostname stem for non-Linux unit test builds.
#[cfg(not(target_os = "linux"))]
pub fn node_name_for_device(device_name: &str) -> String {
    let s: String = device_name
        .to_lowercase()
        .chars()
        .map(|c| if c == ' ' || c == '_' { '-' } else { c })
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() {
        "encore".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::audio::mixer::MixerSlot;
    use crate::subsystem::SubsystemHealth;
    use std::sync::atomic::{AtomicBool, AtomicU8};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::broadcast;

    fn build_pcm_wav(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
        let mut data = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            data.extend_from_slice(&s.to_le_bytes());
        }
        let riff_len = 36 + data.len() as u32;
        let byte_rate = sample_rate * 2;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_len.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    fn encode_va_event(event_type: u32, pairs: &[(&str, &str)]) -> Vec<u8> {
        let mut w = ProtoWriter::new();
        w.write_u32(1, event_type);
        for &(k, v) in pairs {
            let mut kv = ProtoWriter::new();
            kv.write_str(1, k);
            kv.write_str(2, v);
            w.write_submessage(2, kv);
        }
        w.finish()
    }

    fn decode_va_request(payload: &[u8]) -> (bool, String, u32) {
        let mut r = ProtoReader::new(payload);
        let mut start = false;
        let mut conv = String::new();
        let mut flags = 0;
        while let Some((f, wt)) = r.read_tag().unwrap() {
            match (f, wt) {
                (1, 0) => start = r.read_bool().unwrap(),
                (2, 2) => conv = r.read_str().unwrap(),
                (3, 0) => flags = r.read_u32().unwrap(),
                (_, wt) => r.skip_field(wt).unwrap(),
            }
        }
        (start, conv, flags)
    }

    fn decode_mp_state(payload: &[u8]) -> (u32, u32, f32, bool) {
        let mut r = ProtoReader::new(payload);
        let mut key = 0;
        let mut state = 0;
        let mut vol = 0.0;
        let mut muted = false;
        while let Some((f, wt)) = r.read_tag().unwrap() {
            match (f, wt) {
                (1, 5) => key = r.read_fixed32().unwrap(),
                (2, 0) => state = r.read_u32().unwrap(),
                (3, 5) => vol = r.read_f32().unwrap(),
                (4, 0) => muted = r.read_bool().unwrap(),
                (_, wt) => r.skip_field(wt).unwrap(),
            }
        }
        (key, state, vol, muted)
    }

    fn decode_announce_finished(payload: &[u8]) -> bool {
        let mut r = ProtoReader::new(payload);
        let mut ok = false;
        while let Some((f, wt)) = r.read_tag().unwrap() {
            match (f, wt) {
                (1, 0) => ok = r.read_bool().unwrap(),
                (_, wt) => r.skip_field(wt).unwrap(),
            }
        }
        ok
    }

    async fn spawn_mock_http_server(wav_bytes: Vec<u8>) -> (std::net::SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let wav = wav_bytes.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let body = if first_line.contains("preannounce.mp3") {
                        b"ID3\x03\x00\x00fake-mp3-data".to_vec()
                    } else {
                        wav
                    };
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });
        (addr, handle)
    }

    async fn setup_session_pair(
        psk: [u8; 32],
    ) -> (
        noise::NoiseReader<tokio::net::tcp::OwnedReadHalf>,
        NoiseWriter<tokio::net::tcp::OwnedWriteHalf>,
        mpsc::Sender<VoiceSubsystemCmd>,
        mpsc::Receiver<u8>,
        Arc<MixerSlot>,
        Arc<AtomicBool>,
        broadcast::Sender<()>,
        JoinHandle<Option<VoiceLoopExit>>,
        JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (vol_tx, vol_rx) = mpsc::channel(8);
        let (ws_tx, _ws_rx) = broadcast::channel(32);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(4);
        let (suspend_tx, mut suspend_rx) = tokio::sync::watch::channel(false);

        let slot = MixerSlot::new();
        slot.set_voice(true);
        let interruptible = Arc::new(AtomicBool::new(false));
        let current_volume = Arc::new(AtomicU8::new(50));

        let drain_slot = Arc::clone(&slot);
        let drainer = tokio::spawn(async move {
            let mut buf = [0i32; 512];
            loop {
                if drain_slot.is_active() && drain_slot.available() >= 512 {
                    drain_slot.read_copy(&mut buf);
                } else {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        });

        let mut res = VoiceResources {
            slot: Arc::clone(&slot),
            mic_rx: None,
            cmd_rx: Some(cmd_rx),
            voice_cmd_tx: None,
            led_tx: None,
            vol_tx: Some(vol_tx),
            ws_tx: Some(ws_tx),
            interruptible: Arc::clone(&interruptible),
            current_volume,
        };
        let cfg = VoiceRuntimeConfig {
            enabled: true,
            protocol: "esphome".into(),
            device_name: "Kitchen Invoke".into(),
            wyoming_port: 10700,
            esphome_port: 6053,
            allowed_ip: None,
            led_style: "stock".into(),
            local_vad: true,
        };

        let server_task = tokio::spawn(async move {
            let _keep_suspend = suspend_tx;
            let (stream, peer) = listener.accept().await.unwrap();
            let (sr, sw) = stream.into_split();
            let (nr, nw) = noise::accept_handshake(sr, sw, &psk, "kitchen-invoke", "aabbccddeeff")
                .await
                .unwrap();
            let mut session = EsphomeSession::new(
                cfg,
                "kitchen-invoke".into(),
                "AA:BB:CC:DD:EE:FF".into(),
                peer.ip(),
                noise::psk_fingerprint(&psk),
                &res,
                true,
            );
            let ctx = SubsystemContext {
                name: "wyoming",
                shutdown: shutdown_rx,
                health: Arc::new(SubsystemHealth::new()),
            };
            let exit = session.run(nr, nw, &mut res, &ctx, &mut suspend_rx).await;
            session.cleanup(&res);
            exit
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let (cr, cw) = client.into_split();
        let (cnr, cnw, sh) = noise::client_handshake_for_test(cr, cw, &psk, [0x21u8; 32])
            .await
            .unwrap();
        assert_eq!(sh, b"\x01kitchen-invoke\0aabbccddeeff\0");

        (
            cnr,
            cnw,
            cmd_tx,
            vol_rx,
            slot,
            interruptible,
            shutdown_tx,
            server_task,
            drainer,
        )
    }

    async fn read_packet_timed(
        reader: &mut noise::NoiseReader<tokio::net::tcp::OwnedReadHalf>,
    ) -> (u16, Vec<u8>) {
        tokio::time::timeout(Duration::from_secs(5), reader.read_packet())
            .await
            .expect("timed out waiting for ESPHome packet")
            .expect("noise read error")
            .expect("unexpected EOF")
    }

    async fn read_until_msg(
        reader: &mut noise::NoiseReader<tokio::net::tcp::OwnedReadHalf>,
        target: u16,
    ) -> Vec<u8> {
        for _ in 0..16 {
            let (t, p) = read_packet_timed(reader).await;
            if t == target {
                return p;
            }
        }
        panic!("did not receive expected message type {target}");
    }

    #[tokio::test]
    async fn init_sequence_exposes_option_b2_and_arms_wake_pipeline() {
        let psk = [0x11u8; 32];
        let (mut cr, mut cw, _cmd_tx, _vol_rx, _slot, _intr, shutdown_tx, server, drainer) =
            setup_session_pair(psk).await;

        let mut hello = ProtoWriter::new();
        hello.write_str(1, "Home Assistant Test");
        hello.write_u32(2, 1);
        hello.write_u32(3, 21);
        cw.write_packet(MSG_HELLO_REQUEST, &hello.finish())
            .await
            .unwrap();
        assert_eq!(read_packet_timed(&mut cr).await.0, MSG_HELLO_RESPONSE);

        cw.write_packet(MSG_DEVICE_INFO_REQUEST, &[]).await.unwrap();
        let (t, info_p) = read_packet_timed(&mut cr).await;
        assert_eq!(t, MSG_DEVICE_INFO_RESPONSE);
        let mut ir = ProtoReader::new(&info_p);
        let mut flags = 0;
        while let Some((f, wt)) = ir.read_tag().unwrap() {
            match (f, wt) {
                (17, 0) => flags = ir.read_u32().unwrap(),
                (_, wt) => ir.skip_field(wt).unwrap(),
            }
        }
        assert_eq!(flags, VOICE_ASSISTANT_FEATURES);

        cw.write_packet(MSG_DEVICE_CAPABILITIES_REQUEST, &[])
            .await
            .unwrap();
        assert_eq!(
            read_packet_timed(&mut cr).await.0,
            MSG_DEVICE_CAPABILITIES_RESPONSE
        );

        cw.write_packet(MSG_LIST_ENTITIES_REQUEST, &[])
            .await
            .unwrap();
        let (t1, mp_p) = read_packet_timed(&mut cr).await;
        assert_eq!(t1, MSG_LIST_ENTITIES_MEDIA_PLAYER_RESPONSE);
        let mut mr = ProtoReader::new(&mp_p);
        let mut key = 0;
        while let Some((f, wt)) = mr.read_tag().unwrap() {
            match (f, wt) {
                (2, 5) => key = mr.read_fixed32().unwrap(),
                (_, wt) => mr.skip_field(wt).unwrap(),
            }
        }
        assert_eq!(key, MEDIA_PLAYER_KEY);
        assert_eq!(
            read_packet_timed(&mut cr).await.0,
            MSG_LIST_ENTITIES_DONE_RESPONSE
        );

        cw.write_packet(MSG_SUBSCRIBE_STATES_REQUEST, &[])
            .await
            .unwrap();
        let (st_t, st_p) = read_packet_timed(&mut cr).await;
        assert_eq!(st_t, MSG_MEDIA_PLAYER_STATE_RESPONSE);
        let (skey, sstate, svol, smuted) = decode_mp_state(&st_p);
        assert_eq!(skey, MEDIA_PLAYER_KEY);
        assert_eq!(sstate, MediaPlayerState::Idle as u32);
        assert!((svol - 0.5).abs() < 0.01);
        assert!(!smuted);

        cw.write_packet(MSG_VOICE_ASSISTANT_CONFIGURATION_REQUEST, &[])
            .await
            .unwrap();
        let (cfg_t, cfg_p) = read_packet_timed(&mut cr).await;
        assert_eq!(cfg_t, MSG_VOICE_ASSISTANT_CONFIGURATION_RESPONSE);
        assert!(cfg_p.is_empty());

        let mut sub = ProtoWriter::new();
        sub.write_bool(1, true);
        sub.write_u32(2, VA_SUBSCRIBE_API_AUDIO);
        cw.write_packet(MSG_SUBSCRIBE_VOICE_ASSISTANT_REQUEST, &sub.finish())
            .await
            .unwrap();
        let (va_t, va_p) = read_packet_timed(&mut cr).await;
        assert_eq!(va_t, MSG_VOICE_ASSISTANT_REQUEST);
        let (start, conv, va_flags) = decode_va_request(&va_p);
        assert!(start);
        assert!(conv.is_empty());
        assert_eq!(va_flags, VA_REQUEST_USE_WAKE_WORD | VA_REQUEST_USE_VAD);

        let _ = shutdown_tx.send(());
        let _ = server.await;
        drainer.abort();
    }

    #[tokio::test]
    async fn wake_tts_continue_conversation_and_announce_fallback_flow() {
        let wav = build_pcm_wav(48_000, &[4000i16; 1024]);
        let (http_addr, http_task) = spawn_mock_http_server(wav).await;
        let psk = [0x22u8; 32];
        let (mut cr, mut cw, _cmd_tx, _vol_rx, _slot, _intr, shutdown_tx, server, drainer) =
            setup_session_pair(psk).await;

        // Subscribe to voice assistant first.
        let mut sub = ProtoWriter::new();
        sub.write_bool(1, true);
        sub.write_u32(2, VA_SUBSCRIBE_API_AUDIO);
        cw.write_packet(MSG_SUBSCRIBE_VOICE_ASSISTANT_REQUEST, &sub.finish())
            .await
            .unwrap();
        let _ = read_until_msg(&mut cr, MSG_VOICE_ASSISTANT_REQUEST).await;

        // Simulate wake -> STT -> INTENT_END(continue_conversation=1) -> TTS_END -> RunEnd.
        cw.write_packet(MSG_VOICE_ASSISTANT_EVENT_RESPONSE, &encode_va_event(1, &[]))
            .await
            .unwrap();
        cw.write_packet(
            MSG_VOICE_ASSISTANT_EVENT_RESPONSE,
            &encode_va_event(10, &[("wake_word_phrase", "okay nabu")]),
        )
        .await
        .unwrap();
        cw.write_packet(
            MSG_VOICE_ASSISTANT_EVENT_RESPONSE,
            &encode_va_event(4, &[("text", "what time is it")]),
        )
        .await
        .unwrap();
        cw.write_packet(
            MSG_VOICE_ASSISTANT_EVENT_RESPONSE,
            &encode_va_event(
                6,
                &[("conversation_id", "cid-1"), ("continue_conversation", "1")],
            ),
        )
        .await
        .unwrap();
        cw.write_packet(MSG_VOICE_ASSISTANT_EVENT_RESPONSE, &encode_va_event(7, &[]))
            .await
            .unwrap();
        let reply_url = format!("http://{http_addr}/reply.wav");
        cw.write_packet(
            MSG_VOICE_ASSISTANT_EVENT_RESPONSE,
            &encode_va_event(8, &[("url", &reply_url)]),
        )
        .await
        .unwrap();
        cw.write_packet(MSG_VOICE_ASSISTANT_EVENT_RESPONSE, &encode_va_event(2, &[]))
            .await
            .unwrap();

        let fin_p = read_until_msg(&mut cr, MSG_VOICE_ASSISTANT_ANNOUNCE_FINISHED).await;
        assert!(decode_announce_finished(&fin_p));
        let req_p = read_until_msg(&mut cr, MSG_VOICE_ASSISTANT_REQUEST).await;
        let (start, conv, flags) = decode_va_request(&req_p);
        assert!(start);
        assert_eq!(conv, "cid-1");
        assert_eq!(flags, VA_REQUEST_USE_VAD);

        // Announce with non-WAV preannounce.mp3 (local chime fallback) + start_conversation=true.
        let mut ann = ProtoWriter::new();
        ann.write_str(1, &format!("http://{http_addr}/announce.wav"));
        ann.write_str(2, "Doorbell");
        ann.write_str(3, &format!("http://{http_addr}/preannounce.mp3"));
        ann.write_bool(4, true);
        cw.write_packet(MSG_VOICE_ASSISTANT_ANNOUNCE_REQUEST, &ann.finish())
            .await
            .unwrap();

        let fin2 = read_until_msg(&mut cr, MSG_VOICE_ASSISTANT_ANNOUNCE_FINISHED).await;
        assert!(decode_announce_finished(&fin2));
        let req2 = read_until_msg(&mut cr, MSG_VOICE_ASSISTANT_REQUEST).await;
        let (start2, _conv2, flags2) = decode_va_request(&req2);
        assert!(start2);
        assert_eq!(flags2, VA_REQUEST_USE_VAD);

        let _ = shutdown_tx.send(());
        let _ = server.await;
        drainer.abort();
        http_task.abort();
    }

    #[tokio::test]
    async fn timer_cancel_and_media_player_volume_and_stop() {
        let psk = [0x33u8; 32];
        let (mut cr, mut cw, cmd_tx, mut vol_rx, slot, intr, shutdown_tx, server, drainer) =
            setup_session_pair(psk).await;

        // Timer finished -> interruptible + active slot -> CancelAlert clears both.
        let mut timer = ProtoWriter::new();
        timer.write_u32(1, 3); // Finished
        timer.write_str(2, "t1");
        timer.write_str(3, "Pasta");
        cw.write_packet(MSG_VOICE_ASSISTANT_TIMER_EVENT_RESPONSE, &timer.finish())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !intr.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timer did not become interruptible");
        assert!(slot.is_active());

        cmd_tx.send(VoiceSubsystemCmd::CancelAlert).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while intr.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("CancelAlert did not clear interruptible");
        assert!(!slot.is_active());

        // Volume set command updates vol_tx and emits state.
        let mut vcmd = ProtoWriter::new();
        vcmd.write_fixed32(1, MEDIA_PLAYER_KEY);
        vcmd.write_bool(4, true);
        vcmd.write_f32(5, 0.72);
        cw.write_packet(MSG_MEDIA_PLAYER_COMMAND_REQUEST, &vcmd.finish())
            .await
            .unwrap();
        let vol = tokio::time::timeout(Duration::from_secs(2), vol_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(vol, 72);
        let st_p = read_until_msg(&mut cr, MSG_MEDIA_PLAYER_STATE_RESPONSE).await;
        let (_k, _s, fvol, muted) = decode_mp_state(&st_p);
        assert!((fvol - 0.72).abs() < 0.02);
        assert!(!muted);

        // Stop command emits Idle state.
        let mut scmd = ProtoWriter::new();
        scmd.write_fixed32(1, MEDIA_PLAYER_KEY);
        scmd.write_bool(2, true);
        scmd.write_u32(3, 2); // Stop
        cw.write_packet(MSG_MEDIA_PLAYER_COMMAND_REQUEST, &scmd.finish())
            .await
            .unwrap();
        let st2 = read_until_msg(&mut cr, MSG_MEDIA_PLAYER_STATE_RESPONSE).await;
        assert_eq!(decode_mp_state(&st2).1, MediaPlayerState::Idle as u32);

        let _ = shutdown_tx.send(());
        let _ = server.await;
        drainer.abort();
    }

    #[tokio::test]
    async fn run_esphome_loop_keeps_port_closed_without_key_and_gates_allowed_ip() {
        let dir = std::env::temp_dir().join("encore_test_esphome_loop_gate");
        std::fs::remove_dir_all(&dir).ok();
        let key_path = dir.join("esphome_key");

        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(4);
        let (_suspend_tx, mut suspend_rx) = tokio::sync::watch::channel(false);
        let mut res = VoiceResources {
            slot: MixerSlot::new(),
            mic_rx: None,
            cmd_rx: Some(cmd_rx),
            voice_cmd_tx: None,
            led_tx: None,
            vol_tx: None,
            ws_tx: None,
            interruptible: Arc::new(AtomicBool::new(false)),
            current_volume: Arc::new(AtomicU8::new(50)),
        };
        let cfg = VoiceRuntimeConfig {
            enabled: true,
            protocol: "esphome".into(),
            device_name: "Test".into(),
            wyoming_port: 10700,
            esphome_port: port,
            allowed_ip: Some(std::net::Ipv4Addr::new(10, 0, 0, 9)),
            led_style: "stock".into(),
            local_vad: true,
        };
        let ctx = SubsystemContext {
            name: "wyoming",
            shutdown: shutdown_rx,
            health: Arc::new(SubsystemHealth::new()),
        };

        let kp = key_path.clone();
        let task = tokio::spawn(async move {
            run_esphome_loop(cfg, &mut res, &kp, &ctx, &mut suspend_rx, false).await
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        // Without a key, port must refuse connections.
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());

        // Write key and trigger reload via shutdown? Test loop exits with Reload on EsphomeKeyUpdated.
        noise::generate_and_save_psk(&key_path).unwrap();
        cmd_tx
            .send(VoiceSubsystemCmd::EsphomeKeyUpdated)
            .await
            .unwrap();
        let exit = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(exit, VoiceLoopExit::Reload(_)));
        let _ = shutdown_tx.send(());
        std::fs::remove_dir_all(&dir).ok();
    }
}
