//! JSON WebSocket client with auto-reconnect.
//!
//! Connects to the firmware's /ws endpoint. Receives JSON-serialized
//! ServerMsg, sends ClientMsg. Reconnects with exponential backoff
//! on disconnect/error (1s → 2s → 4s → ... → 30s cap).

use crate::link::socket::AppSocket;
use encore_common::app_link::{LinkError, SocketEvent};
use encore_common::protocol::{BtEvent, ClientMsg, ServerMsg};
use std::cell::{Cell, RefCell};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{MessageEvent, WebSocket};

const RECONNECT_BASE_MS: i32 = 1_000;
const RECONNECT_MAX_MS: i32 = 30_000;

/// An open connection, by one of the two ways there are.
enum Socket {
    Browser(WebSocket),
    App(AppSocket),
}

impl Socket {
    fn close(self) {
        match self {
            Socket::Browser(ws) => {
                ws.set_onclose(None);
                ws.set_onerror(None);
                ws.close().ok();
            }
            Socket::App(socket) => socket.close(),
        }
    }
}

thread_local! {
    static WS: RefCell<Option<Socket>> = const { RefCell::new(None) };
    /// Counts calls to `connect` and `disconnect`. Whatever still belongs to an earlier one
    /// has nothing to say any more.
    static ROUND: Cell<u32> = const { Cell::new(0) };
    /// The connection has worked since `connect` was called.
    static HAS_WORKED: Cell<bool> = const { Cell::new(false) };
}

/// Connect to the firmware WebSocket.
pub fn connect() {
    start(false);
}

/// Connect to a speaker the owner has just picked, so it may be one the app doesn't know.
pub fn connect_to_chosen() {
    start(true);
}

fn start(chosen: bool) {
    disconnect();
    HAS_WORKED.set(false);
    crate::state::with_mut(|s| s.link_error = None);
    do_connect(ROUND.get(), RECONNECT_BASE_MS, chosen);
}

/// Disconnect and stop auto-reconnect.
pub fn disconnect() {
    ROUND.set(ROUND.get() + 1);
    if let Some(socket) = WS.take() {
        socket.close();
    }
}

/// Waits until the connection works, or can't without the owner's help.
pub async fn connected_within(timeout_ms: i32) -> Result<(), LinkError> {
    let mut elapsed = 0;
    loop {
        if crate::state::with(|s| s.connected) {
            return Ok(());
        }
        if let Some(error) = crate::state::with_mut(|s| s.link_error.take()) {
            return Err(error);
        }
        if elapsed >= timeout_ms {
            return Err(LinkError::Unreachable {
                detail: "no connection in time".into(),
            });
        }
        crate::dom::sleep(100).await;
        elapsed += 100;
    }
}

fn do_connect(round: u32, backoff_ms: i32, chosen: bool) {
    let speaker = crate::state::with(|s| s.speaker_host.clone());
    match speaker {
        Some(host) if crate::dom::has_tauri() => {
            wasm_bindgen_futures::spawn_local(connect_through_app(round, host, backoff_ms, chosen));
        }
        speaker => connect_from_browser(round, speaker, backoff_ms),
    }
}

/// The webview doesn't trust the speaker's certificate, so the app connects in its place.
async fn connect_through_app(round: u32, host: String, backoff_ms: i32, chosen: bool) {
    let on_event = move |event| {
        if round != ROUND.get() {
            return;
        }
        match event {
            SocketEvent::Message(text) => receive(&text),
            SocketEvent::Closed => closed(round),
        }
    };
    let socket = AppSocket::open(&host, chosen, on_event).await;
    if round != ROUND.get() {
        if let Ok(socket) = socket {
            socket.close();
        }
        return;
    }
    match socket {
        Ok(socket) => {
            WS.set(Some(Socket::App(socket)));
            opened();
        }
        Err(e) if e.needs_owner() => {
            web_sys::console::error_1(&format!("WS: {e}").into());
            if HAS_WORKED.get() {
                crate::pages::connect::leave_speaker(host, e);
            } else {
                crate::state::with_mut(|s| s.link_error = Some(e));
            }
        }
        Err(e) => {
            web_sys::console::error_1(&format!("WS: connect failed: {e:?}").into());
            crate::app::set_connection_status(false);
            schedule_reconnect(round, backoff_ms, chosen);
        }
    }
}

fn connect_from_browser(round: u32, speaker: Option<String>, backoff_ms: i32) {
    // The speaker answers the home network over HTTPS only. The page's own address decides
    // when the speaker served it, because its own Wi-Fi and USB may do without.
    let (host, protocol) = match speaker {
        Some(host) => (host, "wss"),
        None => {
            let location = crate::dom::window().location();
            let h = location.host().unwrap_or_else(|_| "localhost".into());
            let p = if location.protocol().unwrap_or_default() == "https:" {
                "wss"
            } else {
                "ws"
            };
            (h, p)
        }
    };
    let url = format!("{}://{}/ws", protocol, host);

    let ws = match WebSocket::new(&url) {
        Ok(ws) => ws,
        Err(e) => {
            web_sys::console::error_1(&format!("WS: connect failed: {:?}", e).into());
            crate::app::set_connection_status(false);
            schedule_reconnect(round, backoff_ms, false);
            return;
        }
    };

    let onopen = Closure::wrap(Box::new(|_: JsValue| opened()) as Box<dyn FnMut(JsValue)>);
    ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
    onopen.forget();

    // onmessage — JSON text
    let onmessage = Closure::wrap(Box::new(|e: MessageEvent| {
        if let Some(text) = e.data().as_string() {
            receive(&text);
        }
    }) as Box<dyn FnMut(MessageEvent)>);
    ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
    onmessage.forget();

    let onclose =
        Closure::wrap(Box::new(move |_: JsValue| closed(round)) as Box<dyn FnMut(JsValue)>);
    ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));
    onclose.forget();

    // onerror
    let onerror = Closure::wrap(Box::new(|_: JsValue| {
        web_sys::console::error_1(&"WS: error".into());
    }) as Box<dyn FnMut(JsValue)>);
    ws.set_onerror(Some(onerror.as_ref().unchecked_ref()));
    onerror.forget();

    // Store handle
    WS.set(Some(Socket::Browser(ws)));
}

fn opened() {
    web_sys::console::log_1(&"WS: connected".into());
    HAS_WORKED.set(true);
    crate::app::set_connection_status(true);
    // Request current config + network + audio state on connect, so pages
    // populate even when the dashboard opens after the subsystems booted.
    send_msg(&ClientMsg::RequestConfig);
    send_msg(&ClientMsg::RequestNetworkState);
    send_msg(&ClientMsg::RequestAudioState);
}

fn receive(text: &str) {
    match serde_json::from_str::<ServerMsg>(text) {
        Ok(msg) => dispatch(msg),
        Err(err) => {
            web_sys::console::warn_1(&format!("WS: JSON parse error: {}", err).into());
        }
    }
}

fn closed(round: u32) {
    web_sys::console::log_1(&"WS: disconnected".into());
    crate::app::set_connection_status(false);
    WS.take();
    schedule_reconnect(round, RECONNECT_BASE_MS, false);
}

fn schedule_reconnect(round: u32, delay_ms: i32, chosen: bool) {
    if round != ROUND.get() {
        return;
    }
    let next_delay = (delay_ms * 2).min(RECONNECT_MAX_MS);
    web_sys::console::log_1(&format!("WS: reconnecting in {}ms...", delay_ms).into());

    crate::dom::set_timeout(
        move || {
            if round == ROUND.get() {
                do_connect(round, next_delay, chosen);
            }
        },
        delay_ms,
    );
}

/// Send a ClientMsg as JSON over the WebSocket.
pub fn send_msg(msg: &ClientMsg) {
    let json = match serde_json::to_string(msg) {
        Ok(json) => json,
        Err(e) => {
            web_sys::console::error_1(&format!("WS: serialize error: {}", e).into());
            return;
        }
    };
    WS.with_borrow(|socket| match socket {
        Some(Socket::Browser(ws)) if ws.ready_state() == WebSocket::OPEN => {
            ws.send_with_str(&json).ok();
        }
        Some(Socket::App(socket)) => socket.send(json),
        _ => {}
    });
}

/// Dispatch a received ServerMsg — update state and notify active page.
fn dispatch(msg: ServerMsg) {
    // Tag for targeted page updates (avoids refreshing unrelated pages).
    let msg_tag = match &msg {
        ServerMsg::SystemStatus(_) => "SystemStatus",
        ServerMsg::SubsystemStatus(_) => "SubsystemStatus",
        ServerMsg::TrackChanged(_) => "TrackChanged",
        ServerMsg::BluetoothEvent(_) => "BluetoothEvent",
        ServerMsg::BluetoothStatus(_) => "BluetoothStatus",
        ServerMsg::BluetoothTrack(_) => "BluetoothTrack",
        ServerMsg::BluetoothPlayStatus(_) => "BluetoothPlayStatus",
        ServerMsg::VolumeChanged { .. } => "VolumeChanged",
        ServerMsg::NetworkChanged(_) => "NetworkChanged",
        ServerMsg::LedStateChanged(_) => "LedStateChanged",
        ServerMsg::CrashReport(_) => "CrashReport",
        ServerMsg::ConfigLoaded(_) => "ConfigLoaded",
        ServerMsg::LogEntries(_) => "LogEntries",
        ServerMsg::AudioLevels { .. } => "AudioLevels",
        ServerMsg::SpotifyStatus(_) => "SpotifyStatus",
        ServerMsg::EqState(_) => "EqState",
        ServerMsg::DrcState(_) => "DrcState",
        ServerMsg::DspInfo(_) => "DspInfo",
        ServerMsg::DacRegValue { .. } => "DacRegValue",
        ServerMsg::DspSpiResponse { .. } => "DspSpiResponse",
        ServerMsg::DspMemoryDump { .. } => "DspMemoryDump",
        ServerMsg::DspEvent { .. } => "DspEvent",
        ServerMsg::WifiConnectResult(_) => "WifiConnectResult",
        ServerMsg::TimeSynced { .. } => "TimeSynced",
        ServerMsg::AudioSpectrum { .. } => "AudioSpectrum",
        ServerMsg::AudioWaveform { .. } => "AudioWaveform",
        ServerMsg::GroupStatus(_) => "GroupStatus",
        ServerMsg::BootMode { .. } => "BootMode",
        ServerMsg::AudioPowerState { .. } => "AudioPowerState",
        ServerMsg::MicLevels { .. } => "MicLevels",
    };
    match msg {
        ServerMsg::SystemStatus(snap) => {
            crate::state::with_mut(|s| {
                // Compute CPU% from delta for sparkline (accurate, not since-boot)
                let cpu_pct = if s.prev_cores.len() == snap.cores.len() && !snap.cores.is_empty() {
                    let mut total_delta = 0u64;
                    let mut idle_delta = 0u64;
                    for (cur, prev) in snap.cores.iter().zip(s.prev_cores.iter()) {
                        let ct = cur.user
                            + cur.nice
                            + cur.system
                            + cur.idle
                            + cur.iowait
                            + cur.irq
                            + cur.softirq;
                        let pt = prev.user
                            + prev.nice
                            + prev.system
                            + prev.idle
                            + prev.iowait
                            + prev.irq
                            + prev.softirq;
                        total_delta += ct.saturating_sub(pt);
                        idle_delta += cur.idle.saturating_sub(prev.idle);
                    }
                    if total_delta > 0 {
                        ((total_delta - idle_delta) * 100 / total_delta) as u8
                    } else {
                        0
                    }
                } else {
                    snap.cpu_percent // fallback on first update
                };
                if s.cpu_history.len() >= 60 {
                    s.cpu_history.pop_front();
                }
                s.cpu_history.push_back(cpu_pct);

                // Compute total RX throughput for network sparkline
                if let Some(old) = &s.system {
                    // Store previous cores/net for next delta
                    s.prev_cores = old.cores.clone();
                    for iface in &old.net_interfaces {
                        s.prev_net
                            .insert(iface.name.clone(), (iface.rx_bytes, iface.tx_bytes));
                    }

                    // Sum RX delta across all interfaces
                    let mut total_rx_delta = 0u64;
                    for iface in &snap.net_interfaces {
                        if let Some((prev_rx, _)) = s.prev_net.get(&iface.name) {
                            total_rx_delta += iface.rx_bytes.saturating_sub(*prev_rx);
                        }
                    }
                    if s.net_rx_history.len() >= 60 {
                        s.net_rx_history.pop_front();
                    }
                    s.net_rx_history.push_back(total_rx_delta);
                }
                s.boot_system_received = true;
                s.system = Some(snap);
            });
        }
        ServerMsg::SubsystemStatus(snap) => {
            let name = snap.name.clone();
            crate::state::with_mut(|s| {
                s.subsystems.insert(name.clone(), snap);
            });
            crate::panels::health::refresh_health(&name);
        }
        ServerMsg::TrackChanged(track) => {
            crate::state::with_mut(|s| s.track = Some(track));
        }
        ServerMsg::BluetoothEvent(event) => {
            crate::state::with_mut(|s| {
                // Collapse repeated discovery hits for the same address (each scan
                // re-emits every nearby device), and cap the log so it can't grow
                // without bound across many scans on this constrained client.
                if let BtEvent::DiscoveryResult { addr, .. } = &event {
                    let addr = addr.clone();
                    s.bt_devices.retain(
                        |e| !matches!(e, BtEvent::DiscoveryResult { addr: a, .. } if *a == addr),
                    );
                }
                s.bt_devices.push(event);
                let len = s.bt_devices.len();
                if len > 256 {
                    s.bt_devices.drain(0..len - 256);
                }
            });
        }
        ServerMsg::BluetoothStatus(status) => {
            crate::state::with_mut(|s| s.bt_status = Some(status));
        }
        ServerMsg::BluetoothTrack(track) => {
            // An all-empty track means "cleared" (disconnect / nothing playing).
            crate::state::with_mut(|s| {
                s.bt_track = if track.is_empty() { None } else { Some(track) };
            });
        }
        ServerMsg::BluetoothPlayStatus(ps) => {
            // All-zero means cleared (disconnect).
            crate::state::with_mut(|s| {
                s.bt_playstatus = if ps.position_ms == 0 && ps.duration_ms == 0 {
                    None
                } else {
                    Some(ps)
                };
            });
        }
        ServerMsg::VolumeChanged { level, .. } => {
            crate::state::with_mut(|s| {
                s.master_volume = level;
            });
        }
        ServerMsg::NetworkChanged(state) => {
            crate::state::with_mut(|s| s.network = Some(state));
        }
        ServerMsg::LedStateChanged(anim) => {
            let color = crate::brand::led_dominant_color(&anim);
            crate::brand::update_dome_color(&color);
            crate::state::with_mut(|s| s.led = Some(anim));
        }
        ServerMsg::CrashReport(_crash) => {
            // Stored in crash log panel, not main state
        }
        ServerMsg::ConfigLoaded(config) => {
            crate::app::update_device_name(&config.device_name);
            crate::state::with_mut(|s| {
                s.config = Some(*config);
                s.config_dirty = false;
                s.boot_config_received = true;
            });
        }
        ServerMsg::LogEntries(entries) => {
            crate::pages::logs::append_entries(&entries);
        }
        ServerMsg::AudioLevels {
            left_rms,
            right_rms,
            left_peak,
            right_peak,
        } => {
            crate::state::with_mut(|s| {
                s.audio_left_rms = left_rms;
                s.audio_right_rms = right_rms;
                s.audio_left_peak = left_peak;
                s.audio_right_peak = right_peak;
            });
            // Feed the Ovation bloom directly; its internal re-arm guard decides
            // whether to wake the rAF loop (Stage + motion-ok + power-active +
            // visible). No heavy page update() runs for level messages.
            crate::graphics::ovation::note_levels(left_rms, right_rms, left_peak, right_peak);
        }
        ServerMsg::SpotifyStatus(status) => {
            crate::state::with_mut(|s| {
                // Also keep track in sync for backward compat
                s.track = status.track.clone();
                s.spotify_status = Some(status);
            });
        }
        ServerMsg::EqState(state) => {
            crate::state::with_mut(|s| s.eq_state = Some(state));
        }
        ServerMsg::DrcState(state) => {
            crate::state::with_mut(|s| s.drc_state = Some(state));
        }
        ServerMsg::DspInfo(info) => {
            crate::state::with_mut(|s| s.dsp_info = Some(info));
        }
        ServerMsg::DacRegValue { page, reg, value } => {
            crate::state::with_mut(|s| s.dac_reg_result = Some((page, reg, value)));
        }
        ServerMsg::DspSpiResponse { data } => {
            crate::state::with_mut(|s| s.dsp_spi_result = Some(data));
        }
        ServerMsg::DspMemoryDump { data, .. } => {
            crate::state::with_mut(|s| s.dsp_spi_result = Some(data));
        }
        ServerMsg::DspEvent { .. } => {
            // DSP event notification — logged via tracing, no state to store
        }
        ServerMsg::WifiConnectResult(result) => {
            let success = result.success;
            crate::state::with_mut(|s| s.wifi_connect_result = Some(result));
            // Notify setup wizard if active
            crate::state::with(|s| {
                if s.active_page == "setup" {
                    crate::pages::setup::on_wifi_result(success);
                }
            });
        }
        ServerMsg::TimeSynced { .. } => {
            // Time sync notification — no state to store, just log
        }
        ServerMsg::AudioSpectrum { bins } => {
            if bins.len() == 32 {
                let mut arr = [0.0f32; 32];
                arr.copy_from_slice(&bins);
                crate::state::with_mut(|s| s.audio_spectrum = Some(arr));
                // Copy the spectrum into the bloom once per arrival (never per
                // frame); the loop reads it for the fanned ray shape.
                crate::graphics::ovation::note_spectrum(&arr);
            }
        }
        ServerMsg::AudioWaveform { samples } => {
            crate::state::with_mut(|s| s.audio_waveform = Some(samples));
        }
        ServerMsg::GroupStatus(status) => {
            crate::state::with_mut(|s| {
                // Keep the cached config in sync with live group state. SaveConfig
                // builds its payload from s.config, so without this a stale
                // group_enabled/name/channel would clobber a runtime toggle (e.g.
                // silently re-enable a group the user turned off).
                if let Some(cfg) = s.config.as_mut() {
                    cfg.group_enabled = status.enabled;
                    cfg.group_name = status.group_name.clone();
                    cfg.group_channel = status.channel.clone();
                }
                s.group_status = Some(status);
            });
        }
        ServerMsg::BootMode {
            safe_mode,
            boot_source,
        } => {
            crate::state::with_mut(|s| {
                s.safe_mode = safe_mode;
                if !boot_source.is_empty() {
                    s.boot_source = boot_source;
                }
            });
            if safe_mode {
                let already_shown = crate::state::with(|s| s.safe_mode_modal_shown);
                if !already_shown {
                    crate::state::with_mut(|s| s.safe_mode_modal_shown = true);
                    crate::components::modal::Modal::alert(
                        "Safe Mode",
                        "A firmware update failed to start. Your speaker is running \
                         the last stable version. Upload new firmware via Update, \
                         or use Restart on the dashboard to clear safe mode.",
                        "OK",
                    );
                }
            }
        }
        ServerMsg::AudioPowerState { state } => {
            crate::state::with_mut(|s| s.audio_power_state = state);
        }
        ServerMsg::MicLevels {
            left_rms,
            right_rms,
            left_peak,
            right_peak,
        } => {
            crate::state::with_mut(|s| {
                s.mic_left_rms = left_rms;
                s.mic_right_rms = right_rms;
                s.mic_left_peak = left_peak;
                s.mic_right_peak = right_peak;
            });
        }
    }

    // Mini now-playing bar: surgical update independent of the page `cares` gate,
    // so it stays correct on every tab. Keyed on the two now-playing messages;
    // the state write already happened in the match above.
    if matches!(msg_tag, "SpotifyStatus" | "TrackChanged") {
        crate::app::mini_update();
    }

    // Refresh the active surface only when it cares about this message, to
    // avoid multi-Hz DOM thrashing (SystemStatus + SpotifyStatus + AudioLevels =
    // several updates/sec) that flickers and resets form inputs.
    let active = crate::state::with(|s| s.active_page.clone());
    let hash = crate::dom::window().location().hash().unwrap_or_default();
    let segments = crate::router::parse_path(&hash);
    let leaf = segments.last().map(|s| s.as_str());
    // Devices page: ~1Hz now-playing updates (progress / volume / metadata) must
    // not rebuild the whole page — that would leak a click closure per button
    // every tick. Update only the now-playing card surgically and stop.
    if active == "settings"
        && leaf == Some("devices")
        && matches!(
            msg_tag,
            "BluetoothPlayStatus" | "VolumeChanged" | "BluetoothTrack"
        )
    {
        crate::pages::bluetooth::update_now_playing();
        return;
    }

    let cares = match (active.as_str(), msg_tag) {
        // Home: now-playing + device glance.
        (
            "home",
            "SpotifyStatus"
            | "TrackChanged"
            | "SystemStatus"
            | "SubsystemStatus"
            | "GroupStatus"
            | "VolumeChanged"
            | "BootMode"
            | "BluetoothStatus"
            | "BluetoothTrack"
            | "BluetoothPlayStatus"
            | "BluetoothEvent",
        ) => true,
        // Sound: levels, visualizations, EQ/DRC/DSP, volume.
        (
            "sound",
            "AudioLevels" | "AudioSpectrum" | "AudioWaveform" | "MicLevels" | "VolumeChanged"
            | "EqState" | "DrcState" | "DspInfo" | "DacRegValue" | "DspSpiResponse"
            | "AudioPowerState",
        ) => true,
        ("lights", "LedStateChanged") => true,
        ("speakers", "GroupStatus") => true,
        // Settings sub-pages, gated by the leaf route segment.
        ("settings", "NetworkChanged" | "WifiConnectResult") if leaf == Some("network") => true,
        ("settings", "BluetoothEvent" | "BluetoothStatus" | "GroupStatus")
            if leaf == Some("devices") =>
        {
            true
        }
        ("settings", "LogEntries") if leaf == Some("logs") => true,
        ("settings", "SystemStatus" | "SubsystemStatus") if leaf == Some("status") => true,
        // Setup wizard cares about WiFi join results.
        ("setup", "WifiConnectResult") => true,
        // Config just loaded — let the active surface re-read it.
        (_, "ConfigLoaded") => true,
        _ => false,
    };
    if cares {
        crate::app::update_active_page();
    }
}
