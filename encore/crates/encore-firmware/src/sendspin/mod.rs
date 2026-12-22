//! Sendspin RC1 synchronized audio player subsystem for Music Assistant.
//!
//! Server-initiated WebSocket listener (`_sendspin._tcp.local.`, default port `8928`,
//! path `/sendspin`) implementing the Sendspin RC1 specification:
//! - End-to-end Noise `KKpsk2` encryption (`25519_ChaChaPoly_SHA256`) with persistent
//!   Curve25519 device identity (`/lsync/encore/sendspin_key`) and Sentinel PSK guest access.
//! - Rejects WebSocket upgrades containing an `Origin` header (spec §6.1).
//! - Multi-server provisional → admitted arbitration (spec §6.1.1).
//! - 2D Kalman clock synchronization via 8-message `client/time` bursts (spec §9).
//! - Synchronized 48 kHz / 44.1 kHz 16-bit & 24-bit PCM playout into a lock-free
//!   [`MixerSlot`] with smooth ASRC drift correction (spec §12, §14).
//! - Bidirectional volume/mute sync with Encore's volume authority and touch Play/Pause
//!   forwarding via `controller@v1`.

pub mod artwork;
pub mod clock;
pub mod noise;
pub mod player;
pub mod protocol;

pub use artwork::cached_artwork;

use crate::audio::mixer::MixerSlot;
use crate::subsystem::{Subsystem, SubsystemContext};
use anyhow::{anyhow, bail, Context, Result};
use artwork::{
    clear_cached_artwork, set_cached_artwork, ArtworkAction, ArtworkReceiver, ArtworkUpdate,
    BIN_TYPE_ARTWORK_CH0, BIN_TYPE_ARTWORK_CH3,
};
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use clock::{
    BurstStep, BurstTracker, MonotonicClock, TimeFilter, BURST_INTERVAL_SETTLING,
    BURST_INTERVAL_STEADY,
};
use encore_common::config::SendspinConfig;
use encore_common::protocol::{SendspinAction, SendspinStatus, ServerMsg, SubsystemState};
use noise::{complete_responder_handshake, perform_handshake, send_encrypted_json, Identity};
use player::{PlayoutEngine, BUFFER_CAPACITY_BYTES, MIN_BUFFER_MS, REQUIRED_LEAD_TIME_MS};
use protocol::{
    activity_rank, admit_activation, is_valid_base64url_id, parse_audio_chunk, parse_incoming_json,
    truncate_utf8, ActivationReject, Activity, ArtworkChannelConfig, ArtworkClientState,
    ClientCommand, ClientGoodbye, ClientHello, ClientState, ClientTime, ControllerCommand,
    DeviceInfo, GoodbyeReason, IncomingMessage, MetadataState, NoiseHandshake, OutgoingMessage,
    PairAbort, PlaybackState, PlayerState, PlayerStreamConfig, PlayerV1Support, PskCategory,
    SupportedPairMethods, UnpairedAccess, BIN_TYPE_AUDIO, BIN_TYPE_JSON, ROLE_ARTWORK_V1,
    ROLE_CONTROLLER_V1, ROLE_METADATA_V1, ROLE_PLAYER_V1,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tracing::{debug, info, warn};

/// Default Sendspin server-initiated WebSocket port (spec §6.1).
pub const DEFAULT_PORT: u16 = 8928;

/// WebSocket endpoint path advertised in mDNS TXT `path=/sendspin`.
pub const WS_PATH: &str = "/sendspin";

/// Maximum WebSocket frame/message size (Noise transport ceiling is 65,535 bytes).
const MAX_WS_MESSAGE_BYTES: usize = 65_536;

const IDENTITY_PATH: &str = "/lsync/encore/sendspin_key";
const LAST_SERVER_PATH: &str = "/lsync/encore/sendspin_last_server";
const CONFIG_PATH: &str = "/lsync/encore/config.toml";
const WIFI_MAC_PATH: &str = "/sys/class/net/wlan0/address";

/// Provisional connections must send their first `server/activate` within 30s (spec §6.1.1).
const PROVISIONAL_TIMEOUT: Duration = Duration::from_secs(30);

/// Playout pacing interval (~5 ms matches ALSA 256-frame = 5.33 ms period).
const PLAYOUT_TICK: Duration = Duration::from_millis(5);

/// Commands sent from `main.rs` into the Sendspin subsystem.
#[derive(Debug, Clone)]
pub enum SendspinCmd {
    /// Physical top-surface tap: toggle play/pause on the active Sendspin group.
    PlayPause,
    /// Device friendly name changed via dashboard.
    SetDeviceName(String),
    /// Dashboard WebSocket control action (playback, volume, mute, delay, status).
    Control(SendspinAction),
    /// Live configuration update from `SaveConfig`.
    UpdateConfig {
        enabled: bool,
        port: u16,
        unpaired_access: bool,
        output_delay_ms: u16,
    },
}

/// Active admitted connection metadata used for multi-server arbitration (§6.1.1).
struct ActiveSession {
    conn_id: u64,
    server_id: String,
    activities: Vec<Activity>,
    displace_tx: Option<oneshot::Sender<GoodbyeReason>>,
}

/// Shared state across the Axum listener and active Sendspin session tasks.
struct SharedState {
    identity: Identity,
    device_name: Mutex<String>,
    enabled: AtomicBool,
    unpaired_access: AtomicBool,
    output_delay_ms: AtomicU64,
    volume: AtomicU8,
    muted: AtomicBool,
    suspended: AtomicBool,
    slot: Arc<MixerSlot>,
    vol_tx: Option<mpsc::Sender<u8>>,
    ws_tx: Option<broadcast::Sender<String>>,
    status: Mutex<SendspinStatus>,
    active: Mutex<Option<ActiveSession>>,
    last_playback_server: Mutex<Option<String>>,
    next_conn_id: AtomicU64,
    /// Broadcast internal control events to the admitted session (volume/play-pause/suspend/shutdown).
    ctrl_tx: broadcast::Sender<SessionCtrl>,
    /// True while a Sendspin group is actively playing (used by PlayPause routing).
    playing: Arc<AtomicBool>,
    /// Notifies main.rs when Sendspin starts playing so other music sources pause.
    source_started_tx: Option<mpsc::Sender<&'static str>>,
    /// Optional path for persisting `output_delay_ms` and `last_playback_server`.
    config_path: Option<PathBuf>,
    last_server_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
enum SessionCtrl {
    VolumeFromDevice(u8),
    PlayPause,
    ControllerAction(SendspinAction),
    SetMute(bool),
    SetOutputDelay(u16),
    RequestStatus,
    SuspendChanged(bool),
    UnpairedAccessDisabled,
    Disable,
    Shutdown,
}

impl SharedState {
    fn device_name(&self) -> String {
        self.device_name
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "Encore".into())
    }

    fn broadcast_status(&self) {
        let Some(ref tx) = self.ws_tx else {
            return;
        };
        let snapshot = match self.status.lock() {
            Ok(g) => g.clone(),
            Err(_) => return,
        };
        if let Ok(json) = serde_json::to_string(&ServerMsg::SendspinStatus(snapshot)) {
            let _ = tx.send(json);
        }
    }

    fn broadcast_config(&self, cfg: &encore_common::config::EncoreConfigFile) {
        let Some(ref tx) = self.ws_tx else {
            return;
        };
        let mut proto = encore_common::protocol::EncoreConfig::from_file(cfg);
        proto.redact_secrets();
        if let Ok(json) = serde_json::to_string(&ServerMsg::ConfigLoaded(Box::new(proto))) {
            let _ = tx.send(json);
        }
    }

    fn update_status(&self, f: impl FnOnce(&mut SendspinStatus)) {
        if let Ok(mut g) = self.status.lock() {
            f(&mut g);
        }
        self.broadcast_status();
    }

    fn clear_session_status(&self) {
        clear_cached_artwork();
        self.update_status(|st| {
            st.enabled = self.enabled.load(Ordering::Acquire);
            st.connected = false;
            st.server_name.clear();
            st.group_name.clear();
            st.is_playing = false;
            st.volume = self.volume.load(Ordering::Acquire).min(100);
            st.muted = self.muted.load(Ordering::Acquire);
            st.output_delay_ms = self.output_delay_ms.load(Ordering::Acquire).min(5000) as u16;
            st.title.clear();
            st.artist.clear();
            st.album.clear();
            st.artwork_url.clear();
            st.position_ms = 0;
            st.duration_ms = 0;
            st.playback_speed = 0;
            st.repeat = "off".into();
            st.shuffle = false;
            st.supported_commands.clear();
            st.clock_synced = false;
            st.clock_offset_us = 0;
            st.format.clear();
        });
    }

    fn record_last_playback_server(&self, server_id: &str) {
        let changed = if let Ok(mut guard) = self.last_playback_server.lock() {
            if guard.as_deref() != Some(server_id) {
                *guard = Some(server_id.to_string());
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            if let Some(ref path) = self.last_server_path {
                let tmp = path.with_extension("tmp");
                if std::fs::write(&tmp, server_id).is_ok() {
                    let _ = std::fs::rename(&tmp, path);
                }
            }
        }
    }

    fn persist_output_delay(&self, delay_ms: u32) {
        let clamped = delay_ms.min(5000) as u16;
        self.output_delay_ms
            .store(clamped as u64, Ordering::Release);
        self.update_status(|st| {
            st.output_delay_ms = clamped;
        });
        let Some(ref path) = self.config_path else {
            return;
        };
        let mut cfg = encore_common::config::EncoreConfigFile::load(path).unwrap_or_default();
        cfg.sendspin.output_delay_ms = clamped;
        match cfg.save(path) {
            Ok(()) => self.broadcast_config(&cfg),
            Err(e) => warn!("Sendspin: failed to persist output_delay_ms: {e}"),
        }
    }

    fn persist_enabled(&self, enabled: bool) {
        let Some(ref path) = self.config_path else {
            return;
        };
        let mut cfg = encore_common::config::EncoreConfigFile::load(path).unwrap_or_default();
        if cfg.sendspin.enabled != enabled {
            cfg.sendspin.enabled = enabled;
            match cfg.save(path) {
                Ok(()) => self.broadcast_config(&cfg),
                Err(e) => warn!("Sendspin: failed to persist enabled state: {e}"),
            }
        }
    }

    fn has_active_session(&self) -> bool {
        self.active.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    /// Arbitrate whether `conn_id` (`server_id`, `new_activities`) wins admission
    /// against any currently admitted connection (spec §6.1.1).
    ///
    /// Returns `Ok(displace_rx)` if admitted (displacing any prior connection with
    /// `another_server`), or `Err(GoodbyeReason::ConcurrentAttempt)` if rejected.
    fn arbitrate_admission(
        &self,
        conn_id: u64,
        server_id: &str,
        new_activities: &[Activity],
        already_admitted: bool,
    ) -> std::result::Result<Option<oneshot::Receiver<GoodbyeReason>>, GoodbyeReason> {
        let last_pb = self
            .last_playback_server
            .lock()
            .ok()
            .and_then(|g| g.clone());

        let mut active_guard = self
            .active
            .lock()
            .map_err(|_| GoodbyeReason::ConcurrentAttempt)?;

        if already_admitted {
            if let Some(ref mut cur) = *active_guard {
                if cur.conn_id == conn_id {
                    cur.activities = new_activities.to_vec();
                    if new_activities.contains(&Activity::Playback) {
                        drop(active_guard);
                        self.record_last_playback_server(server_id);
                    }
                    return Ok(None);
                }
            }
            // Already displaced while processing.
            return Err(GoodbyeReason::AnotherServer);
        }

        if let Some(ref cur) = *active_guard {
            let new_rank = activity_rank(new_activities);
            let cur_rank = activity_rank(&cur.activities);
            let wins = if new_rank == 0 && cur_rank == 0 {
                last_pb.as_deref() == Some(server_id)
                    && last_pb.as_deref() != Some(cur.server_id.as_str())
            } else {
                new_rank >= cur_rank
            };
            if !wins {
                return Err(GoodbyeReason::ConcurrentAttempt);
            }
        }

        // Displace existing admitted session if present.
        if let Some(mut old) = active_guard.take() {
            if let Some(tx) = old.displace_tx.take() {
                let _ = tx.send(GoodbyeReason::AnotherServer);
            }
        }

        let (displace_tx, displace_rx) = oneshot::channel();
        *active_guard = Some(ActiveSession {
            conn_id,
            server_id: server_id.to_string(),
            activities: new_activities.to_vec(),
            displace_tx: Some(displace_tx),
        });
        drop(active_guard);

        if new_activities.contains(&Activity::Playback) {
            self.record_last_playback_server(server_id);
        }

        Ok(Some(displace_rx))
    }

    fn release_if_owner(&self, conn_id: u64) {
        let released = if let Ok(mut guard) = self.active.lock() {
            if guard.as_ref().map(|a| a.conn_id) == Some(conn_id) {
                guard.take();
                self.playing.store(false, Ordering::Release);
                true
            } else {
                false
            }
        } else {
            false
        };
        if released {
            self.clear_session_status();
        }
    }
}

/// Sendspin subsystem managed by `SubsystemManager`.
pub struct SendspinSubsystem {
    config: SendspinConfig,
    device_name: String,
    initial_volume: u8,
    slot: Arc<MixerSlot>,
    cmd_rx: Option<mpsc::Receiver<SendspinCmd>>,
    vol_tx: Option<mpsc::Sender<u8>>,
    ws_tx: Option<broadcast::Sender<String>>,
    suspend_rx: Option<watch::Receiver<bool>>,
    playing_flag: Arc<AtomicBool>,
    source_started_tx: Option<mpsc::Sender<&'static str>>,
}

impl SendspinSubsystem {
    pub fn new(
        config: SendspinConfig,
        device_name: String,
        initial_volume: u8,
        slot: Arc<MixerSlot>,
        cmd_rx: Option<mpsc::Receiver<SendspinCmd>>,
    ) -> Self {
        Self {
            config,
            device_name,
            initial_volume: initial_volume.min(100),
            slot,
            cmd_rx,
            vol_tx: None,
            ws_tx: None,
            suspend_rx: None,
            playing_flag: Arc::new(AtomicBool::new(false)),
            source_started_tx: None,
        }
    }

    /// Channel for forwarding `server/command` volume changes to Encore's volume authority.
    pub fn set_vol_tx(&mut self, tx: mpsc::Sender<u8>) {
        self.vol_tx = Some(tx);
    }

    /// Subscribe to and publish on Encore's WebSocket broadcast channel.
    pub fn set_ws_tx(&mut self, tx: broadcast::Sender<String>) {
        self.ws_tx = Some(tx);
    }

    /// Respect Encore's local multi-speaker group follower suspend signal.
    pub fn set_suspend_rx(&mut self, rx: watch::Receiver<bool>) {
        self.suspend_rx = Some(rx);
    }

    /// Set the source-arbitration channel to pause other music sources on playback start.
    pub fn set_source_started_tx(&mut self, tx: mpsc::Sender<&'static str>) {
        self.source_started_tx = Some(tx);
    }

    /// Shared flag indicating whether Sendspin is currently playing audio.
    pub fn playing_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.playing_flag)
    }
}

struct ListenerHandle {
    stop_tx: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

fn spawn_listener(port: u16, shared: Arc<SharedState>) -> Result<ListenerHandle> {
    let effective_port = if port == 0 { DEFAULT_PORT } else { port };
    let socket = tokio::net::TcpSocket::new_v4().context("create Sendspin TCP socket")?;
    socket.set_reuseaddr(true).ok();
    socket
        .bind(std::net::SocketAddr::from(([0, 0, 0, 0], effective_port)))
        .with_context(|| format!("bind Sendspin listener on :{effective_port}"))?;
    let listener = socket.listen(16).context("listen Sendspin TCP")?;

    info!(
        "Sendspin: listening on ws://0.0.0.0:{}{} (client_id={}, unpaired_access={})",
        effective_port,
        WS_PATH,
        shared.identity.client_id(),
        shared.unpaired_access.load(Ordering::Acquire)
    );

    let app = build_router(shared);
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let result = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = stop_rx.await;
            })
            .await;
        if let Err(e) = result {
            warn!("Sendspin: HTTP server error: {e}");
        }
    });

    Ok(ListenerHandle { stop_tx, task })
}

async fn stop_listener(handle: &mut Option<ListenerHandle>) {
    if let Some(h) = handle.take() {
        let _ = h.stop_tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), h.task).await;
    }
}

#[async_trait::async_trait]
impl Subsystem for SendspinSubsystem {
    fn name(&self) -> &'static str {
        "sendspin"
    }

    async fn run(&mut self, mut ctx: SubsystemContext) -> Result<()> {
        let identity = match Identity::load_or_create(Path::new(IDENTITY_PATH)) {
            Ok(id) => id,
            Err(e) => {
                warn!("Sendspin: failed to load/create persistent key ({e}), using ephemeral key");
                Identity::generate()?
            }
        };

        let last_server = std::fs::read_to_string(LAST_SERVER_PATH)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let initial_delay = self.config.output_delay_ms.min(5000);
        let initial_status = SendspinStatus {
            enabled: self.config.enabled,
            volume: self.initial_volume,
            output_delay_ms: initial_delay,
            repeat: "off".into(),
            ..Default::default()
        };

        let (ctrl_tx, _) = broadcast::channel::<SessionCtrl>(32);
        let shared = Arc::new(SharedState {
            identity,
            device_name: Mutex::new(self.device_name.clone()),
            enabled: AtomicBool::new(self.config.enabled),
            unpaired_access: AtomicBool::new(self.config.unpaired_access),
            output_delay_ms: AtomicU64::new(initial_delay as u64),
            volume: AtomicU8::new(self.initial_volume),
            muted: AtomicBool::new(false),
            suspended: AtomicBool::new(false),
            slot: Arc::clone(&self.slot),
            vol_tx: self.vol_tx.clone(),
            ws_tx: self.ws_tx.clone(),
            status: Mutex::new(initial_status),
            active: Mutex::new(None),
            last_playback_server: Mutex::new(last_server),
            next_conn_id: AtomicU64::new(1),
            ctrl_tx: ctrl_tx.clone(),
            playing: Arc::clone(&self.playing_flag),
            source_started_tx: self.source_started_tx.clone(),
            config_path: Some(PathBuf::from(CONFIG_PATH)),
            last_server_path: Some(PathBuf::from(LAST_SERVER_PATH)),
        });

        let mut configured_port = if self.config.port == 0 {
            DEFAULT_PORT
        } else {
            self.config.port
        };

        let mut listener_handle: Option<ListenerHandle> = if self.config.enabled {
            let h = spawn_listener(configured_port, Arc::clone(&shared))?;
            ctx.health.set_state(SubsystemState::Running);
            Some(h)
        } else {
            info!("Sendspin: disabled in config, standing by");
            ctx.health.set_state(SubsystemState::Stopped);
            None
        };
        shared.broadcast_status();

        let mut cmd_rx = self.cmd_rx.take();
        let has_suspend = self.suspend_rx.is_some();
        let (_dummy_susp_tx, dummy_susp_rx) = watch::channel(false);
        let mut suspend_rx = self.suspend_rx.take().unwrap_or(dummy_susp_rx);
        let mut ws_rx = self.ws_tx.as_ref().map(|tx| tx.subscribe());

        loop {
            tokio::select! {
                cmd = async {
                    match cmd_rx {
                        Some(ref mut rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match cmd {
                        Some(SendspinCmd::PlayPause) => {
                            let _ = ctrl_tx.send(SessionCtrl::PlayPause);
                        }
                        Some(SendspinCmd::SetDeviceName(name)) => {
                            if let Ok(mut guard) = shared.device_name.lock() {
                                *guard = name;
                            }
                        }
                        Some(SendspinCmd::UpdateConfig {
                            enabled,
                            port,
                            unpaired_access,
                            output_delay_ms,
                        }) => {
                            let new_port = if port == 0 { DEFAULT_PORT } else { port };
                            let clamped_delay = output_delay_ms.min(5000);
                            let was_unpaired = shared
                                .unpaired_access
                                .swap(unpaired_access, Ordering::AcqRel);
                            if was_unpaired && !unpaired_access {
                                info!("Sendspin: guest access disabled — disconnecting unpaired sessions");
                                let _ = ctrl_tx.send(SessionCtrl::UnpairedAccessDisabled);
                            }
                            let prev_delay = shared.output_delay_ms.swap(clamped_delay as u64, Ordering::AcqRel);
                            if prev_delay != clamped_delay as u64 {
                                let _ = ctrl_tx.send(SessionCtrl::SetOutputDelay(clamped_delay));
                                shared.update_status(|st| {
                                    st.output_delay_ms = clamped_delay;
                                });
                            }
                            let was_enabled = shared.enabled.swap(enabled, Ordering::AcqRel);
                            let port_changed = new_port != configured_port;
                            configured_port = new_port;

                            if !enabled {
                                if was_enabled || listener_handle.is_some() {
                                    info!("Sendspin: disabled via config");
                                    let _ = ctrl_tx.send(SessionCtrl::Disable);
                                    stop_listener(&mut listener_handle).await;
                                    shared.slot.clear();
                                    shared.slot.set_active(false);
                                    shared.playing.store(false, Ordering::Release);
                                    ctx.health.set_state(SubsystemState::Stopped);
                                    shared.clear_session_status();
                                }
                            } else if !was_enabled || port_changed || listener_handle.is_none() {
                                if port_changed && listener_handle.is_some() {
                                    info!("Sendspin: port changed to {new_port}, restarting listener");
                                    let _ = ctrl_tx.send(SessionCtrl::Disable);
                                    stop_listener(&mut listener_handle).await;
                                }
                                match spawn_listener(configured_port, Arc::clone(&shared)) {
                                    Ok(h) => {
                                        listener_handle = Some(h);
                                        ctx.health.set_state(SubsystemState::Running);
                                        shared.update_status(|st| {
                                            st.enabled = true;
                                        });
                                    }
                                    Err(e) => {
                                        warn!("Sendspin: failed to start listener on :{configured_port}: {e}");
                                        ctx.health.set_state(SubsystemState::Degraded);
                                    }
                                }
                            }
                        }
                        Some(SendspinCmd::Control(action)) => {
                            match action {
                                SendspinAction::RequestStatus => {
                                    if shared.has_active_session() {
                                        let _ = ctrl_tx.send(SessionCtrl::RequestStatus);
                                    } else {
                                        shared.broadcast_status();
                                    }
                                }
                                SendspinAction::SetVolume { level } => {
                                    let clamped = level.min(100);
                                    if let Some(ref tx) = shared.vol_tx {
                                        let _ = tx.try_send(clamped);
                                    } else {
                                        let prev = shared.volume.swap(clamped, Ordering::AcqRel);
                                        if prev != clamped {
                                            let _ = ctrl_tx.send(SessionCtrl::VolumeFromDevice(clamped));
                                        }
                                        shared.update_status(|st| st.volume = clamped);
                                    }
                                }
                                SendspinAction::SetMute { muted } => {
                                    shared.muted.store(muted, Ordering::Release);
                                    let _ = ctrl_tx.send(SessionCtrl::SetMute(muted));
                                    shared.update_status(|st| st.muted = muted);
                                }
                                SendspinAction::SetOutputDelay { delay_ms } => {
                                    let clamped = delay_ms.min(5000);
                                    shared.persist_output_delay(clamped as u32);
                                    let _ = ctrl_tx.send(SessionCtrl::SetOutputDelay(clamped));
                                }
                                SendspinAction::SetEnabled { enabled } => {
                                    shared.persist_enabled(enabled);
                                    let was_enabled = shared.enabled.swap(enabled, Ordering::AcqRel);
                                    if !enabled && (was_enabled || listener_handle.is_some()) {
                                        info!("Sendspin: disabled via control action");
                                        let _ = ctrl_tx.send(SessionCtrl::Disable);
                                        stop_listener(&mut listener_handle).await;
                                        shared.slot.clear();
                                        shared.slot.set_active(false);
                                        shared.playing.store(false, Ordering::Release);
                                        ctx.health.set_state(SubsystemState::Stopped);
                                        shared.clear_session_status();
                                    } else if enabled && (!was_enabled || listener_handle.is_none()) {
                                        match spawn_listener(configured_port, Arc::clone(&shared)) {
                                            Ok(h) => {
                                                listener_handle = Some(h);
                                                ctx.health.set_state(SubsystemState::Running);
                                                shared.update_status(|st| st.enabled = true);
                                            }
                                            Err(e) => {
                                                warn!("Sendspin: failed to enable listener: {e}");
                                                ctx.health.set_state(SubsystemState::Degraded);
                                            }
                                        }
                                    }
                                }
                                other => {
                                    let _ = ctrl_tx.send(SessionCtrl::ControllerAction(other));
                                }
                            }
                        }
                        None => {
                            cmd_rx = None;
                        }
                    }
                }
                ws_msg = async {
                    match ws_rx {
                        Some(ref mut rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match ws_msg {
                        Ok(json) => {
                            if let Ok(ServerMsg::VolumeChanged { level, .. }) =
                                serde_json::from_str::<ServerMsg>(&json)
                            {
                                let clamped = level.min(100);
                                let prev = shared.volume.swap(clamped, Ordering::AcqRel);
                                if prev != clamped {
                                    let _ = ctrl_tx.send(SessionCtrl::VolumeFromDevice(clamped));
                                    shared.update_status(|st| st.volume = clamped);
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => {
                            ws_rx = None;
                        }
                    }
                }
                Ok(()) = suspend_rx.changed(), if has_suspend => {
                    let susp = *suspend_rx.borrow_and_update();
                    shared.suspended.store(susp, Ordering::Release);
                    if susp {
                        info!("Sendspin: suspended by Encore group follower mode");
                        shared.slot.set_active(false);
                    } else {
                        info!("Sendspin: resumed from Encore group follower mode");
                    }
                    let _ = ctrl_tx.send(SessionCtrl::SuspendChanged(susp));
                }
                _ = ctx.shutdown.recv() => {
                    info!("Sendspin: shutdown requested");
                    let _ = ctrl_tx.send(SessionCtrl::Shutdown);
                    stop_listener(&mut listener_handle).await;
                    break;
                }
            }
        }

        stop_listener(&mut listener_handle).await;
        shared.slot.clear();
        shared.slot.set_active(false);
        shared.playing.store(false, Ordering::Release);
        Ok(())
    }
}

fn build_router(state: Arc<SharedState>) -> Router {
    Router::new()
        .route(WS_PATH, get(ws_upgrade_handler))
        .with_state(state)
}

/// WebSocket upgrade handler for `/sendspin`.
///
/// Spec §6.1: "The client MUST reject a WebSocket upgrade request to its Sendspin
/// endpoint that carries an `Origin` header."
async fn ws_upgrade_handler(
    headers: HeaderMap,
    ws: WebSocketUpgrade,
    State(state): State<Arc<SharedState>>,
) -> impl IntoResponse {
    if !state.enabled.load(Ordering::Acquire) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if headers.contains_key(axum::http::header::ORIGIN) {
        warn!("Sendspin: rejecting WebSocket upgrade with Origin header (spec §6.1)");
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            let conn_id = state.next_conn_id.fetch_add(1, Ordering::Relaxed);
            if let Err(e) = handle_connection(socket, Arc::clone(&state), conn_id).await {
                debug!("Sendspin[#{conn_id}]: connection closed: {e}");
            }
            state.release_if_owner(conn_id);
        })
}

/// Read lowercase colon-separated MAC address from `wlan0` if present.
fn read_mac_address() -> Option<String> {
    let raw = std::fs::read_to_string(WIFI_MAC_PATH).ok()?;
    let mac = raw.trim().to_ascii_lowercase();
    if mac.len() == 17 && mac.bytes().filter(|&b| b == b':').count() == 5 {
        Some(mac)
    } else {
        None
    }
}

fn build_client_hello(state: &SharedState) -> OutgoingMessage {
    let name = truncate_utf8(&state.device_name(), 64);
    OutgoingMessage::ClientHello(ClientHello {
        name,
        device_info: Some(DeviceInfo {
            product_name: Some("Harman Kardon Invoke".into()),
            manufacturer: Some("Encore".into()),
            software_version: Some(encore_common::VERSION.to_string()),
            mac_address: read_mac_address(),
        }),
        supported_roles: vec![
            ROLE_PLAYER_V1.into(),
            ROLE_CONTROLLER_V1.into(),
            ROLE_METADATA_V1.into(),
            ROLE_ARTWORK_V1.into(),
        ],
        player_v1_support: Some(PlayerV1Support {
            supported_formats: player::supported_pcm_formats(),
            buffer_capacity: BUFFER_CAPACITY_BYTES,
        }),
        supported_pair_methods: SupportedPairMethods::default(),
        unpaired_access: UnpairedAccess {
            enabled: state.unpaired_access.load(Ordering::Acquire),
        },
    })
}

fn build_client_state(
    state: &SharedState,
    player_active: bool,
    artwork_active: bool,
    playout: &PlayoutEngine,
) -> OutgoingMessage {
    let available = !state.suspended.load(Ordering::Acquire);
    let player = if player_active {
        Some(PlayerState {
            volume: state.volume.load(Ordering::Acquire).min(100),
            muted: playout.is_muted(),
            output_delay_ms: playout.output_delay_ms(),
            required_lead_time_ms: REQUIRED_LEAD_TIME_MS,
            min_buffer_ms: MIN_BUFFER_MS,
            supported_commands: vec!["volume".into(), "mute".into(), "set_output_delay".into()],
        })
    } else {
        None
    };
    let artwork = artwork_active.then(|| ArtworkClientState {
        channels: vec![ArtworkChannelConfig {
            source: "album".into(),
            format: Some("jpeg".into()),
            width: Some(512),
            height: Some(512),
        }],
    });
    OutgoingMessage::ClientState(ClientState {
        available,
        player,
        artwork,
    })
}

/// Receive and decrypt the next encrypted JSON message during setup (with timeout).
async fn recv_setup_json(
    socket: &mut WebSocket,
    decryptor: &mut noise::NoiseDecryptor,
    timeout: Duration,
) -> Result<IncomingMessage> {
    loop {
        let frame = tokio::time::timeout(timeout, socket.recv())
            .await
            .map_err(|_| anyhow!("timed out waiting for encrypted setup message"))?;
        match frame {
            Some(Ok(WsMessage::Ping(d))) => {
                let _ = socket.send(WsMessage::Pong(d)).await;
            }
            Some(Ok(WsMessage::Pong(_))) => continue,
            Some(Ok(WsMessage::Binary(data))) => {
                let Some(plain) = decryptor.open(&data)? else {
                    continue;
                };
                if plain[0] != BIN_TYPE_JSON {
                    bail!(
                        "expected JSON message during setup, got binary type {}",
                        plain[0]
                    );
                }
                return parse_incoming_json(&plain[1..]);
            }
            Some(Ok(WsMessage::Text(_))) => {
                bail!("cleartext text message received after Noise handshake");
            }
            Some(Ok(WsMessage::Close(_))) | None => bail!("peer closed connection during setup"),
            Some(Err(e)) => bail!("WebSocket error during setup: {e}"),
        }
    }
}

async fn send_goodbye_and_close(
    socket: &mut WebSocket,
    encryptor: &mut noise::NoiseEncryptor,
    reason: GoodbyeReason,
) {
    let msg = OutgoingMessage::ClientGoodbye(ClientGoodbye { reason });
    let _ = send_encrypted_json(socket, encryptor, &msg).await;
    let _ = socket.send(WsMessage::Close(None)).await;
}

/// Format a concise human-readable stream format string for the dashboard.
fn format_stream_label(cfg: &PlayerStreamConfig) -> String {
    let codec = cfg.codec.to_ascii_uppercase();
    let rate = if cfg.sample_rate.is_multiple_of(1000) {
        format!("{} kHz", cfg.sample_rate / 1000)
    } else {
        format!("{:.1} kHz", cfg.sample_rate as f64 / 1000.0)
    };
    let ch = match cfg.channels {
        1 => "Mono",
        2 => "Stereo",
        _ => "Multi",
    };
    format!("{codec} {rate} · {}-bit · {ch}", cfg.bit_depth)
}

/// Spec §17.1.2: extrapolate current track position in ms from metadata timestamp + speed.
fn extrapolate_position_ms(meta: &MetadataState, filter: &TimeFilter, now_client_us: i64) -> u32 {
    let Some(ref prog) = meta.progress else {
        return 0;
    };
    let server_now = filter
        .compute_server_time(now_client_us)
        .unwrap_or(meta.timestamp);
    let delta_us = server_now.saturating_sub(meta.timestamp);
    let calc =
        prog.track_progress as f64 + (delta_us as f64) * (prog.playback_speed as f64) / 1_000_000.0;
    let clamped = if prog.track_duration > 0 {
        calc.clamp(0.0, prog.track_duration as f64)
    } else {
        calc.max(0.0)
    };
    clamped.min(u32::MAX as f64) as u32
}

/// Apply an active `MetadataState` snapshot onto `SharedState::status` and broadcast.
fn apply_metadata_to_status(
    state: &SharedState,
    meta: &MetadataState,
    filter: &TimeFilter,
    now_client_us: i64,
) {
    let pos_ms = extrapolate_position_ms(meta, filter, now_client_us);
    let (dur_ms, speed) = match meta.progress {
        Some(ref p) => (
            p.track_duration.clamp(0, u32::MAX as i64) as u32,
            p.playback_speed,
        ),
        None => (0, 0),
    };
    let artist = meta
        .artist
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| meta.album_artist.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_string();
    state.update_status(|st| {
        st.title = meta.title.clone().unwrap_or_default();
        st.artist = artist;
        st.album = meta.album.clone().unwrap_or_default();
        st.position_ms = pos_ms;
        st.duration_ms = dur_ms;
        st.playback_speed = speed;
    });
}

/// Full Sendspin RC1 lifecycle for one accepted WebSocket connection.
async fn handle_connection(
    mut socket: WebSocket,
    state: Arc<SharedState>,
    conn_id: u64,
) -> Result<()> {
    // 1. Cleartext init + Noise KKpsk2 handshake
    let mut session = perform_handshake(&mut socket, &state.identity).await?;
    info!(
        "Sendspin[#{conn_id}]: Noise handshake complete (server_id={}, psk={:?})",
        session.server_id, session.psk_category
    );

    // 2. Expect encrypted server/hello
    let server_hello = match recv_setup_json(
        &mut socket,
        &mut session.decryptor,
        noise::HANDSHAKE_TIMEOUT,
    )
    .await?
    {
        IncomingMessage::ServerHello(h) => h,
        other => bail!("expected server/hello, got {other:?}"),
    };
    info!(
        "Sendspin[#{conn_id}]: connected to server '{}'",
        server_hello.name
    );

    // 3. Send encrypted client/hello
    let client_hello = build_client_hello(&state);
    send_encrypted_json(&mut socket, &mut session.encryptor, &client_hello).await?;

    // 4. Provisional phase: await initial server/activate within 30s (spec §6.1.1)
    let first_activate =
        match recv_setup_json(&mut socket, &mut session.decryptor, PROVISIONAL_TIMEOUT).await? {
            IncomingMessage::ServerActivate(act) => act,
            other => bail!("expected server/activate, got {other:?}"),
        };

    let mut active_roles: Vec<String>;
    let mut activities: Vec<Activity>;
    match admit_activation(
        None,
        first_activate,
        session.psk_category,
        state.unpaired_access.load(Ordering::Acquire),
    ) {
        Ok(admitted) => {
            activities = admitted.activities;
            active_roles = admitted.active_roles;
        }
        Err(ActivationReject::Goodbye(reason)) => {
            warn!("Sendspin[#{conn_id}]: rejecting activation ({reason:?})");
            send_goodbye_and_close(&mut socket, &mut session.encryptor, reason).await;
            return Ok(());
        }
        Err(ActivationReject::PairAbortUnsupported) => {
            let abort = OutgoingMessage::PairAbort(PairAbort {
                reason: "method_not_supported".into(),
            });
            send_encrypted_json(&mut socket, &mut session.encryptor, &abort).await?;
            activities = Vec::new();
            active_roles = Vec::new();
        }
    }

    let mut displace_rx =
        match state.arbitrate_admission(conn_id, &session.server_id, &activities, false) {
            Ok(Some(rx)) => rx,
            Ok(None) => bail!("internal admission error"),
            Err(reason) => {
                info!("Sendspin[#{conn_id}]: lost multi-server arbitration ({reason:?})");
                send_goodbye_and_close(&mut socket, &mut session.encryptor, reason).await;
                return Ok(());
            }
        };

    info!("Sendspin[#{conn_id}]: admitted (activities={activities:?}, roles={active_roles:?})");

    state.update_status(|st| {
        st.enabled = true;
        st.connected = true;
        st.server_name = server_hello.name.clone();
        st.volume = state.volume.load(Ordering::Acquire).min(100);
        st.muted = state.muted.load(Ordering::Acquire);
        st.output_delay_ms = state.output_delay_ms.load(Ordering::Acquire).min(5000) as u16;
    });

    let clock = MonotonicClock::new();
    let mut filter = TimeFilter::new();
    let mut burst = BurstTracker::new();
    let mut initial_state_sent = false;
    let mut playback_state = PlaybackState::Stopped;
    let mut controller_commands: Vec<String> = Vec::new();
    let mut seek_max_ms: Option<u64> = None;
    let mut current_metadata: Option<MetadataState> = None;
    let mut pending_metadata: Option<MetadataState> = None;

    let mut playout = PlayoutEngine::new(state.output_delay_ms.load(Ordering::Acquire) as u32);
    playout.set_muted(state.muted.load(Ordering::Acquire));
    let mut artwork_rx = ArtworkReceiver::new();

    let player_role_active = |roles: &[String]| roles.iter().any(|r| r == ROLE_PLAYER_V1);
    let controller_role_active = |roles: &[String]| roles.iter().any(|r| r == ROLE_CONTROLLER_V1);
    let metadata_role_active = |roles: &[String]| roles.iter().any(|r| r == ROLE_METADATA_V1);
    let artwork_role_active = |roles: &[String]| roles.iter().any(|r| r == ROLE_ARTWORK_V1);

    let apply_artwork_update = |update: ArtworkUpdate| match update {
        ArtworkUpdate::Image(mime, bytes) => {
            let url = set_cached_artwork(mime, bytes);
            state.update_status(|s| s.artwork_url = url);
        }
        ArtworkUpdate::Clear => {
            clear_cached_artwork();
            state.update_status(|s| s.artwork_url.clear());
        }
    };

    // Start initial clock-sync burst right away (spec §9: must complete >=1 valid burst
    // before sending initial client/state when player role is active).
    if !active_roles.is_empty() {
        let t1 = burst.start(&clock);
        send_encrypted_json(
            &mut socket,
            &mut session.encryptor,
            &OutgoingMessage::ClientTime(ClientTime {
                client_transmitted: t1,
            }),
        )
        .await?;
    }

    let mut last_burst_start = Instant::now();
    let mut ctrl_rx = state.ctrl_tx.subscribe();
    let mut playout_ticker = tokio::time::interval(PLAYOUT_TICK);
    playout_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut sync_ticker = tokio::time::interval(Duration::from_millis(250));
    sync_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let result: Result<()> = loop {
        tokio::select! {
            biased;

            displace = &mut displace_rx => {
                let reason = displace.unwrap_or(GoodbyeReason::AnotherServer);
                info!("Sendspin[#{conn_id}]: displaced ({reason:?})");
                send_goodbye_and_close(&mut socket, &mut session.encryptor, reason).await;
                break Ok(());
            }

            _ = playout_ticker.tick(), if playout.is_active() => {
                playout.tick(clock.now_micros(), &filter, &state.slot);
            }

            frame = socket.recv() => {
                let recv_us = clock.now_micros();
                match frame {
                    Some(Ok(WsMessage::Ping(d))) => {
                        let _ = socket.send(WsMessage::Pong(d)).await;
                    }
                    Some(Ok(WsMessage::Pong(_))) => {}
                    Some(Ok(WsMessage::Close(_))) | None => {
                        info!("Sendspin[#{conn_id}]: server closed connection");
                        break Ok(());
                    }
                    Some(Ok(WsMessage::Text(_))) => {
                        break Err(anyhow!("cleartext WebSocket text received in transport mode"));
                    }
                    Some(Err(e)) => {
                        break Err(anyhow!("WebSocket recv error: {e}"));
                    }
                    Some(Ok(WsMessage::Binary(data))) => {
                        let plain = match session.decryptor.open(&data) {
                            Ok(Some(p)) => p,
                            Ok(None) => continue, // waiting for remaining fragments
                            Err(e) => break Err(e),
                        };

                        match plain[0] {
                            BIN_TYPE_AUDIO => {
                                if !player_role_active(&active_roles)
                                    || !activities.contains(&Activity::Playback)
                                    || state.suspended.load(Ordering::Acquire)
                                {
                                    // Spec §10.7 / §10.16 / §12.6: discard inactive/unavailable audio.
                                    continue;
                                }
                                let chunk = match parse_audio_chunk(&plain) {
                                    Ok(c) => c,
                                    Err(e) => break Err(e),
                                };
                                playout.on_audio_chunk(chunk);
                                // Drive an immediate tick when audio arrives for tight startup.
                                playout.tick(clock.now_micros(), &filter, &state.slot);
                            }
                            BIN_TYPE_JSON => {
                                let msg = match parse_incoming_json(&plain[1..]) {
                                    Ok(m) => m,
                                    Err(e) => break Err(e),
                                };
                                match msg {
                                    IncomingMessage::ServerTime(st) => {
                                        match burst.on_reply(
                                            st.client_transmitted,
                                            st.server_received,
                                            st.server_transmitted,
                                            recv_us,
                                        ) {
                                            BurstStep::Ignored => {}
                                            BurstStep::SendNext => {
                                                let t1 = burst.next_probe(&clock);
                                                if let Err(e) = send_encrypted_json(
                                                    &mut socket,
                                                    &mut session.encryptor,
                                                    &OutgoingMessage::ClientTime(ClientTime {
                                                        client_transmitted: t1,
                                                    }),
                                                ).await {
                                                    break Err(e);
                                                }
                                            }
                                            BurstStep::Completed(Some(sample)) => {
                                                let was_synced = filter.has_sync();
                                                if filter.update_from_exchange(
                                                    sample.t1, sample.t2, sample.t3, sample.t4
                                                ) {
                                                    if !was_synced {
                                                        info!(
                                                            "Sendspin[#{conn_id}]: clock synced (offset={:.0}us, rtt={}us)",
                                                            filter.offset_us(),
                                                            filter.last_rtt_us().unwrap_or(0)
                                                        );
                                                    }
                                                    let offset_us = filter.offset_us().round() as i64;
                                                    let pos = current_metadata.as_ref().map(|m| {
                                                        extrapolate_position_ms(m, &filter, clock.now_micros())
                                                    });
                                                    state.update_status(|s| {
                                                        s.clock_synced = filter.has_sync();
                                                        s.clock_offset_us = offset_us;
                                                        if let Some(p) = pos {
                                                            s.position_ms = p;
                                                        }
                                                    });
                                                }
                                                // Send initial client/state once time filter count >= 1 (spec §9).
                                                if !initial_state_sent && filter.has_sync() && !active_roles.is_empty() {
                                                    let cs = build_client_state(
                                                        &state,
                                                        player_role_active(&active_roles),
                                                        artwork_role_active(&active_roles),
                                                        &playout,
                                                    );
                                                    if let Err(e) = send_encrypted_json(
                                                        &mut socket,
                                                        &mut session.encryptor,
                                                        &cs,
                                                    ).await {
                                                        break Err(e);
                                                    }
                                                    initial_state_sent = true;
                                                }
                                            }
                                            BurstStep::Completed(None) => {
                                                debug!("Sendspin[#{conn_id}]: burst had no positive max_error sample");
                                            }
                                        }
                                    }

                                    IncomingMessage::ServerActivate(act) => {
                                        let had_player = player_role_active(&active_roles);
                                        let had_controller = controller_role_active(&active_roles);
                                        let had_metadata = metadata_role_active(&active_roles);
                                        let had_artwork = artwork_role_active(&active_roles);
                                        match admit_activation(
                                            Some(&active_roles),
                                            act,
                                            session.psk_category,
                                            state.unpaired_access.load(Ordering::Acquire),
                                        ) {
                                            Ok(admitted) => {
                                                if let Err(reason) = state.arbitrate_admission(
                                                    conn_id,
                                                    &session.server_id,
                                                    &admitted.activities,
                                                    true,
                                                ) {
                                                    send_goodbye_and_close(&mut socket, &mut session.encryptor, reason).await;
                                                    break Ok(());
                                                }
                                                activities = admitted.activities;
                                                active_roles = admitted.active_roles;
                                                let has_player = player_role_active(&active_roles);
                                                let has_controller = controller_role_active(&active_roles);
                                                let has_metadata = metadata_role_active(&active_roles);
                                                let has_artwork = artwork_role_active(&active_roles);

                                                // Spec §10.7: removed roles discard state immediately.
                                                if had_player && !has_player {
                                                    playout.stop_immediately(&state.slot);
                                                    state.playing.store(false, Ordering::Release);
                                                    state.update_status(|s| {
                                                        s.is_playing = false;
                                                        s.format.clear();
                                                    });
                                                }
                                                if had_controller && !has_controller {
                                                    controller_commands.clear();
                                                    seek_max_ms = None;
                                                    state.update_status(|s| {
                                                        s.supported_commands.clear();
                                                        s.repeat = "off".into();
                                                        s.shuffle = false;
                                                    });
                                                }
                                                if had_metadata && !has_metadata {
                                                    current_metadata = None;
                                                    pending_metadata = None;
                                                    state.update_status(|s| {
                                                        s.title.clear();
                                                        s.artist.clear();
                                                        s.album.clear();
                                                        s.position_ms = 0;
                                                        s.duration_ms = 0;
                                                        s.playback_speed = 0;
                                                    });
                                                }
                                                if had_artwork && !has_artwork {
                                                    artwork_rx.on_role_deactivated();
                                                    apply_artwork_update(ArtworkUpdate::Clear);
                                                }
                                                // Spec §10.10: newly added player/artwork role sends client/state once synced.
                                                if initial_state_sent
                                                    && (has_artwork != had_artwork || has_player != had_player)
                                                    && !active_roles.is_empty()
                                                {
                                                    let cs = build_client_state(
                                                        &state,
                                                        has_player,
                                                        has_artwork,
                                                        &playout,
                                                    );
                                                    if let Err(e) = send_encrypted_json(
                                                        &mut socket,
                                                        &mut session.encryptor,
                                                        &cs,
                                                    ).await {
                                                        break Err(e);
                                                    }
                                                } else if (!had_player && has_player)
                                                    || (!had_artwork && has_artwork)
                                                {
                                                    if filter.has_sync() {
                                                        let cs = build_client_state(
                                                            &state,
                                                            has_player,
                                                            has_artwork,
                                                            &playout,
                                                        );
                                                        if let Err(e) = send_encrypted_json(
                                                            &mut socket,
                                                            &mut session.encryptor,
                                                            &cs,
                                                        ).await {
                                                            break Err(e);
                                                        }
                                                        initial_state_sent = true;
                                                    } else if !burst.is_active() {
                                                        let t1 = burst.start(&clock);
                                                        last_burst_start = Instant::now();
                                                        let _ = send_encrypted_json(
                                                            &mut socket,
                                                            &mut session.encryptor,
                                                            &OutgoingMessage::ClientTime(ClientTime {
                                                                client_transmitted: t1,
                                                            }),
                                                        ).await;
                                                    }
                                                }
                                                info!(
                                                    "Sendspin[#{conn_id}]: updated activation (activities={activities:?}, roles={active_roles:?})"
                                                );
                                            }
                                            Err(ActivationReject::Goodbye(reason)) => {
                                                send_goodbye_and_close(&mut socket, &mut session.encryptor, reason).await;
                                                break Ok(());
                                            }
                                            Err(ActivationReject::PairAbortUnsupported) => {
                                                let abort = OutgoingMessage::PairAbort(PairAbort {
                                                    reason: "method_not_supported".into(),
                                                });
                                                if let Err(e) = send_encrypted_json(
                                                    &mut socket,
                                                    &mut session.encryptor,
                                                    &abort,
                                                ).await {
                                                    break Err(e);
                                                }
                                            }
                                        }
                                    }

                                    IncomingMessage::StreamStart(ss) => {
                                        if let Some(p_cfg) = ss.player {
                                            if player_role_active(&active_roles)
                                                && activities.contains(&Activity::Playback)
                                            {
                                                if player::is_supported_pcm_format(&p_cfg) {
                                                    let fmt_label = format_stream_label(&p_cfg);
                                                    info!(
                                                        "Sendspin[#{conn_id}]: stream/start {} {}Hz {}ch {}bit",
                                                        p_cfg.codec, p_cfg.sample_rate, p_cfg.channels, p_cfg.bit_depth
                                                    );
                                                    playout.on_stream_start(p_cfg);
                                                    state.update_status(|s| {
                                                        s.format = fmt_label;
                                                    });
                                                } else {
                                                    playout.on_stream_start(p_cfg);
                                                    state.update_status(|s| {
                                                        s.format.clear();
                                                    });
                                                }
                                            }
                                        }
                                        if let Some(a_cfg) = ss.artwork {
                                            if artwork_role_active(&active_roles)
                                                && activities.contains(&Activity::Playback)
                                                && artwork_rx.on_stream_start(&a_cfg) == ArtworkAction::Clear
                                            {
                                                apply_artwork_update(ArtworkUpdate::Clear);
                                            }
                                        }
                                    }

                                    IncomingMessage::StreamClear(sc) => {
                                        let targets_player = sc
                                            .roles
                                            .as_ref()
                                            .map(|r| r.iter().any(|x| x == "player"))
                                            .unwrap_or(true);
                                        if targets_player && player_role_active(&active_roles) {
                                            debug!(
                                                "Sendspin[#{conn_id}]: stream/clear (from_ts={:?})",
                                                sc.from_timestamp
                                            );
                                            playout.on_stream_clear(sc.from_timestamp, &state.slot);
                                        }
                                    }

                                    IncomingMessage::StreamEnd(se) => {
                                        let targets_player = se
                                            .roles
                                            .as_ref()
                                            .map(|r| r.iter().any(|x| x == "player"))
                                            .unwrap_or(true);
                                        if targets_player && player_role_active(&active_roles) {
                                            info!("Sendspin[#{conn_id}]: stream/end");
                                            playout.on_stream_end();
                                            state.update_status(|s| {
                                                s.format.clear();
                                            });
                                        }
                                        let targets_artwork = se
                                            .roles
                                            .as_ref()
                                            .map(|r| r.iter().any(|x| x == "artwork"))
                                            .unwrap_or(true);
                                        if targets_artwork
                                            && artwork_role_active(&active_roles)
                                            && artwork_rx.on_stream_end() == ArtworkAction::Clear
                                        {
                                            apply_artwork_update(ArtworkUpdate::Clear);
                                        }
                                    }

                                    IncomingMessage::ServerCommand(sc) => {
                                        if let Some(pc) = sc.player {
                                            if player_role_active(&active_roles) {
                                                let mut state_changed = false;
                                                match pc.command.as_str() {
                                                    "volume" => {
                                                        if let Some(vol) = pc.volume {
                                                            let level = vol.min(100);
                                                            info!("Sendspin[#{conn_id}]: server set volume -> {level}");
                                                            state.volume.store(level, Ordering::Release);
                                                            if let Some(ref tx) = state.vol_tx {
                                                                let _ = tx.try_send(level);
                                                            }
                                                            state.update_status(|s| s.volume = level);
                                                            state_changed = true;
                                                        }
                                                    }
                                                    "mute" => {
                                                        if let Some(m) = pc.mute {
                                                            info!("Sendspin[#{conn_id}]: server set mute -> {m}");
                                                            state.muted.store(m, Ordering::Release);
                                                            playout.set_muted(m);
                                                            state.update_status(|s| s.muted = m);
                                                            state_changed = true;
                                                        }
                                                    }
                                                    "set_output_delay" => {
                                                        if let Some(d) = pc.output_delay_ms {
                                                            let clamped = d.min(5000);
                                                            info!("Sendspin[#{conn_id}]: server set output_delay_ms -> {clamped}");
                                                            playout.set_output_delay_ms(clamped);
                                                            state.persist_output_delay(clamped);
                                                            state_changed = true;
                                                        }
                                                    }
                                                    other => {
                                                        debug!("Sendspin[#{conn_id}]: ignoring unsupported player command '{other}'");
                                                    }
                                                }
                                                if state_changed && initial_state_sent {
                                                    let cs = build_client_state(
                                                        &state,
                                                        true,
                                                        artwork_role_active(&active_roles),
                                                        &playout,
                                                    );
                                                    if let Err(e) = send_encrypted_json(
                                                        &mut socket,
                                                        &mut session.encryptor,
                                                        &cs,
                                                    ).await {
                                                        break Err(e);
                                                    }
                                                }
                                            }
                                        }
                                    }

                                    IncomingMessage::ServerState(ss) => {
                                        if let Some(ctrl) = ss.controller {
                                            if controller_role_active(&active_roles) {
                                                controller_commands = ctrl.supported_commands.clone();
                                                seek_max_ms = ctrl.seek_max_ms;
                                                let repeat = if ctrl.repeat.is_empty() {
                                                    "off".to_string()
                                                } else {
                                                    ctrl.repeat
                                                };
                                                state.update_status(|s| {
                                                    s.supported_commands = ctrl.supported_commands;
                                                    s.repeat = repeat;
                                                    s.shuffle = ctrl.shuffle;
                                                });
                                            }
                                        }
                                        if let Some(meta) = ss.metadata {
                                            if metadata_role_active(&active_roles) {
                                                let now_us = clock.now_micros();
                                                let is_future = filter
                                                    .compute_server_time(now_us)
                                                    .map(|srv_now| meta.timestamp > srv_now + 50_000)
                                                    .unwrap_or(false);
                                                if is_future {
                                                    // Spec §17.1.1: scheduled future update replaces any pending one.
                                                    pending_metadata = Some(meta);
                                                } else {
                                                    if let Some(ref title) = meta.title {
                                                        info!(
                                                            "Sendspin[#{conn_id}]: now playing '{}' - '{}'",
                                                            meta.artist.as_deref().unwrap_or(""),
                                                            title
                                                        );
                                                    }
                                                    pending_metadata = None;
                                                    apply_metadata_to_status(&state, &meta, &filter, now_us);
                                                    current_metadata = Some(meta);
                                                }
                                            }
                                        }
                                    }

                                    IncomingMessage::GroupUpdate(gu) => {
                                        if !is_valid_base64url_id(&gu.group_id) {
                                            break Err(anyhow!(
                                                "invalid group_id length/chars: {}",
                                                gu.group_id
                                            ));
                                        }
                                        playback_state = gu.playback_state;
                                        let is_playing = playback_state == PlaybackState::Playing;
                                        let was_playing =
                                            state.playing.swap(is_playing, Ordering::Release);
                                        if is_playing && !was_playing {
                                            if let Some(ref tx) = state.source_started_tx {
                                                let _ = tx.try_send("sendspin");
                                            }
                                        }
                                        let group_name = gu.group_name.clone();
                                        let pos = current_metadata.as_ref().map(|m| {
                                            extrapolate_position_ms(m, &filter, clock.now_micros())
                                        });
                                        state.update_status(|s| {
                                            s.is_playing = is_playing;
                                            s.group_name = group_name;
                                            if let Some(p) = pos {
                                                s.position_ms = p;
                                            }
                                        });
                                        debug!(
                                            "Sendspin[#{conn_id}]: group '{}' state={:?}",
                                            gu.group_name, gu.playback_state
                                        );
                                    }

                                    IncomingMessage::NoiseHandshake(nh) => {
                                        // Spec §7.8: in-band re-handshake using prior handshake hash as prologue.
                                        let msg1_bytes = match URL_SAFE_NO_PAD.decode(&nh.data) {
                                            Ok(b) => b,
                                            Err(e) => break Err(anyhow!("re-handshake base64url decode: {e}")),
                                        };
                                        let (msg2_bytes, new_session) = match complete_responder_handshake(
                                            &state.identity,
                                            &session.server_id,
                                            session.server_key,
                                            &session.handshake_hash,
                                            &msg1_bytes,
                                            false,
                                        ) {
                                            Ok(v) => v,
                                            Err(e) => break Err(e),
                                        };
                                        // Send msg2 under OLD transport keys, then swap to NEW keys (§10.3).
                                        let msg2_out = OutgoingMessage::NoiseHandshake(NoiseHandshake {
                                            data: URL_SAFE_NO_PAD.encode(&msg2_bytes),
                                        });
                                        if let Err(e) = send_encrypted_json(
                                            &mut socket,
                                            &mut session.encryptor,
                                            &msg2_out,
                                        ).await {
                                            break Err(e);
                                        }
                                        session = new_session;
                                        info!("Sendspin[#{conn_id}]: in-band Noise re-handshake complete");
                                    }

                                    IncomingMessage::ServerUnpair => {
                                        // Spec §10.22: on an unpaired session, ignore server/unpair.
                                        debug!("Sendspin[#{conn_id}]: ignoring server/unpair on unpaired session");
                                    }

                                    IncomingMessage::Unknown(t) => {
                                        debug!("Sendspin[#{conn_id}]: ignoring unknown message type '{t}'");
                                    }

                                    other => {
                                        debug!("Sendspin[#{conn_id}]: ignoring unexpected message {other:?}");
                                    }
                                }
                            }
                            BIN_TYPE_ARTWORK_CH0..=BIN_TYPE_ARTWORK_CH3 => {
                                if !artwork_role_active(&active_roles)
                                    || !activities.contains(&Activity::Playback)
                                {
                                    break Err(anyhow!(
                                        "artwork message received without active artwork role"
                                    ));
                                }
                                let unavailable = state.suspended.load(Ordering::Acquire);
                                match artwork_rx.on_binary_message(&plain, unavailable) {
                                    Ok(true) => {
                                        let srv_now = filter.compute_server_time(clock.now_micros());
                                        if let Some(update) = artwork_rx.poll_promote(srv_now) {
                                            apply_artwork_update(update);
                                        }
                                    }
                                    Ok(false) => {}
                                    Err(e) => break Err(e),
                                }
                            }
                            other_bin => {
                                // Spec §8: ignore unrecognized binary message types.
                                debug!("Sendspin[#{conn_id}]: ignoring binary type {other_bin}");
                            }
                        }
                    }
                }
            }

            _ = sync_ticker.tick() => {
                let now_us = clock.now_micros();
                let srv_now = filter.compute_server_time(now_us);
                // Promote scheduled metadata once its server timestamp is reached (spec §17.1.1).
                if let Some(ref pend) = pending_metadata {
                    if let Some(sn) = srv_now {
                        if sn >= pend.timestamp {
                            let promoted = pending_metadata.take().unwrap();
                            apply_metadata_to_status(&state, &promoted, &filter, now_us);
                            current_metadata = Some(promoted);
                        }
                    }
                }
                // Promote scheduled artwork once its server timestamp is reached.
                if let Some(update) = artwork_rx.poll_promote(srv_now) {
                    apply_artwork_update(update);
                }
                if burst.check_timeout() {
                    debug!("Sendspin[#{conn_id}]: time sync burst timed out, will retry");
                }
                if !burst.is_active() {
                    let interval = if filter.is_settled() {
                        BURST_INTERVAL_STEADY
                    } else {
                        BURST_INTERVAL_SETTLING
                    };
                    if last_burst_start.elapsed() >= interval {
                        let t1 = burst.start(&clock);
                        last_burst_start = Instant::now();
                        if let Err(e) = send_encrypted_json(
                            &mut socket,
                            &mut session.encryptor,
                            &OutgoingMessage::ClientTime(ClientTime {
                                client_transmitted: t1,
                            }),
                        ).await {
                            break Err(e);
                        }
                    }
                }
            }

            ctrl = ctrl_rx.recv() => {
                match ctrl {
                    Ok(SessionCtrl::VolumeFromDevice(level)) => {
                        if initial_state_sent && player_role_active(&active_roles) {
                            let cs = build_client_state(
                                &state,
                                true,
                                artwork_role_active(&active_roles),
                                &playout,
                            );
                            let _ = send_encrypted_json(&mut socket, &mut session.encryptor, &cs).await;
                            debug!("Sendspin[#{conn_id}]: synced local volume {level} to server");
                        }
                    }
                    Ok(SessionCtrl::SetMute(muted)) => {
                        playout.set_muted(muted);
                        if initial_state_sent && player_role_active(&active_roles) {
                            let cs = build_client_state(
                                &state,
                                true,
                                artwork_role_active(&active_roles),
                                &playout,
                            );
                            let _ = send_encrypted_json(&mut socket, &mut session.encryptor, &cs).await;
                        }
                    }
                    Ok(SessionCtrl::SetOutputDelay(delay_ms)) => {
                        playout.set_output_delay_ms(delay_ms as u32);
                        if initial_state_sent && player_role_active(&active_roles) {
                            let cs = build_client_state(
                                &state,
                                true,
                                artwork_role_active(&active_roles),
                                &playout,
                            );
                            let _ = send_encrypted_json(&mut socket, &mut session.encryptor, &cs).await;
                        }
                    }
                    Ok(SessionCtrl::RequestStatus) => {
                        if let Some(ref meta) = current_metadata {
                            let pos = extrapolate_position_ms(meta, &filter, clock.now_micros());
                            state.update_status(|s| s.position_ms = pos);
                        } else {
                            state.broadcast_status();
                        }
                    }
                    Ok(SessionCtrl::PlayPause) => {
                        if controller_role_active(&active_roles) {
                            let cmd_name = if playback_state == PlaybackState::Playing {
                                "pause"
                            } else {
                                "play"
                            };
                            if controller_commands.is_empty()
                                || controller_commands.iter().any(|c| c == cmd_name)
                            {
                                info!("Sendspin[#{conn_id}]: forwarding touch button -> {cmd_name}");
                                let cc = OutgoingMessage::ClientCommand(ClientCommand {
                                    controller: Some(ControllerCommand::simple(cmd_name)),
                                });
                                let _ = send_encrypted_json(&mut socket, &mut session.encryptor, &cc).await;
                            }
                        }
                    }
                    Ok(SessionCtrl::ControllerAction(action)) => {
                        if controller_role_active(&active_roles) {
                            let maybe_cmd = match action {
                                SendspinAction::Play => Some(ControllerCommand::simple("play")),
                                SendspinAction::Pause => Some(ControllerCommand::simple("pause")),
                                SendspinAction::Stop => Some(ControllerCommand::simple("stop")),
                                SendspinAction::Next => Some(ControllerCommand::simple("next")),
                                SendspinAction::Previous => Some(ControllerCommand::simple("previous")),
                                SendspinAction::Shuffle { enabled } => Some(ControllerCommand::simple(
                                    if enabled { "shuffle" } else { "unshuffle" },
                                )),
                                SendspinAction::Repeat { mode } => {
                                    let cmd = match mode.as_str() {
                                        "one" => "repeat_one",
                                        "all" => "repeat_all",
                                        _ => "repeat_off",
                                    };
                                    Some(ControllerCommand::simple(cmd))
                                }
                                SendspinAction::Seek { position_ms } => {
                                    let pos = if let Some(max) = seek_max_ms {
                                        (position_ms as u64).min(max)
                                    } else {
                                        position_ms as u64
                                    };
                                    Some(ControllerCommand::seek(pos))
                                }
                                _ => None,
                            };
                            if let Some(cmd) = maybe_cmd {
                                let allowed = if controller_commands.is_empty() {
                                    matches!(cmd.command.as_str(), "play" | "pause")
                                } else {
                                    controller_commands.iter().any(|c| c == &cmd.command)
                                };
                                if allowed {
                                    info!("Sendspin[#{conn_id}]: dashboard controller -> {}", cmd.command);
                                    let cc = OutgoingMessage::ClientCommand(ClientCommand {
                                        controller: Some(cmd),
                                    });
                                    let _ = send_encrypted_json(&mut socket, &mut session.encryptor, &cc).await;
                                } else {
                                    debug!(
                                        "Sendspin[#{conn_id}]: command '{}' not in server supported_commands",
                                        cmd.command
                                    );
                                }
                            }
                        }
                    }
                    Ok(SessionCtrl::SuspendChanged(susp)) => {
                        if susp {
                            playout.stop_immediately(&state.slot);
                            state.playing.store(false, Ordering::Release);
                        }
                        if initial_state_sent {
                            let cs = build_client_state(
                                &state,
                                player_role_active(&active_roles),
                                artwork_role_active(&active_roles),
                                &playout,
                            );
                            let _ = send_encrypted_json(&mut socket, &mut session.encryptor, &cs).await;
                        }
                    }
                    Ok(SessionCtrl::UnpairedAccessDisabled) => {
                        if session.psk_category != PskCategory::LongTerm {
                            info!("Sendspin[#{conn_id}]: unpaired access disabled, closing guest session");
                            send_goodbye_and_close(
                                &mut socket,
                                &mut session.encryptor,
                                GoodbyeReason::PairingRequired,
                            ).await;
                            break Ok(());
                        }
                    }
                    Ok(SessionCtrl::Disable) => {
                        send_goodbye_and_close(
                            &mut socket,
                            &mut session.encryptor,
                            GoodbyeReason::UserRequest,
                        ).await;
                        break Ok(());
                    }
                    Ok(SessionCtrl::Shutdown) => {
                        send_goodbye_and_close(
                            &mut socket,
                            &mut session.encryptor,
                            GoodbyeReason::Shutdown,
                        ).await;
                        break Ok(());
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break Ok(()),
                }
            }
        }
    };

    playout.stop_immediately(&state.slot);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use noise::{compute_psk_id, SENTINEL_PSK};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    /// Minimal RFC 6455 masked client frame writer for loopback Axum integration tests.
    async fn ws_write_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) {
        let mut header = Vec::new();
        header.push(0x80 | opcode); // FIN=1
        let len = payload.len();
        if len < 126 {
            header.push(0x80 | (len as u8));
        } else if len <= 65535 {
            header.push(0x80 | 126);
            header.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            header.push(0x80 | 127);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        header.extend_from_slice(&mask);
        stream.write_all(&header).await.unwrap();
        let masked: Vec<u8> = payload
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ mask[i % 4])
            .collect();
        stream.write_all(&masked).await.unwrap();
        stream.flush().await.unwrap();
    }

    /// Minimal RFC 6455 server->client (unmasked) frame reader.
    async fn ws_read_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
        let mut h2 = [0u8; 2];
        stream.read_exact(&mut h2).await.unwrap();
        let opcode = h2[0] & 0x0F;
        let len_code = h2[1] & 0x7F;
        let len = match len_code {
            0..=125 => len_code as usize,
            126 => {
                let mut b = [0u8; 2];
                stream.read_exact(&mut b).await.unwrap();
                u16::from_be_bytes(b) as usize
            }
            127 => {
                let mut b = [0u8; 8];
                stream.read_exact(&mut b).await.unwrap();
                u64::from_be_bytes(b) as usize
            }
            _ => unreachable!(),
        };
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf).await.unwrap();
        (opcode, buf)
    }

    async fn http_upgrade(addr: std::net::SocketAddr, extra_header: &str) -> (TcpStream, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET {WS_PATH} HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\
             {extra_header}\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        let mut byte = [0u8; 1];
        while !resp.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).await.unwrap();
            resp.push(byte[0]);
        }
        (stream, String::from_utf8_lossy(&resp).to_string())
    }

    async fn lock_loopback_tests() -> tokio::sync::MutexGuard<'static, ()> {
        static LOOPBACK_TEST_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        LOOPBACK_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await
    }

    #[tokio::test]
    async fn full_rc1_handshake_clock_sync_volume_and_pcm_playback() {
        let _guard = lock_loopback_tests().await;
        let slot = MixerSlot::new();
        let (vol_tx, mut vol_rx) = mpsc::channel::<u8>(8);
        let (ctrl_tx, _) = broadcast::channel::<SessionCtrl>(16);
        let client_identity = Identity::generate().unwrap();
        let state = Arc::new(SharedState {
            identity: client_identity.clone(),
            device_name: Mutex::new("Test Invoke".into()),
            enabled: AtomicBool::new(true),
            unpaired_access: AtomicBool::new(true),
            output_delay_ms: AtomicU64::new(0),
            volume: AtomicU8::new(50),
            muted: AtomicBool::new(false),
            suspended: AtomicBool::new(false),
            slot: Arc::clone(&slot),
            vol_tx: Some(vol_tx),
            ws_tx: None,
            status: Mutex::new(SendspinStatus::default()),
            active: Mutex::new(None),
            last_playback_server: Mutex::new(None),
            next_conn_id: AtomicU64::new(1),
            ctrl_tx,
            playing: Arc::new(AtomicBool::new(false)),
            source_started_tx: None,
            config_path: None,
            last_server_path: None,
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_router(Arc::clone(&state));
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Verify Origin header is strictly rejected with 403 Forbidden (spec §6.1)
        let (_s_bad, resp_bad) = http_upgrade(addr, "Origin: http://evil.example\r\n").await;
        assert!(resp_bad.starts_with("HTTP/1.1 403"), "got: {resp_bad}");

        // 2. Valid upgrade without Origin header
        let (mut ws, resp_ok) = http_upgrade(addr, "").await;
        assert!(resp_ok.starts_with("HTTP/1.1 101"), "got: {resp_ok}");

        // 3. Receive client/init (text)
        let (op, client_init_bytes) = ws_read_frame(&mut ws).await;
        assert_eq!(op, 1); // Text
        let client_init_val: serde_json::Value =
            serde_json::from_slice(&client_init_bytes).unwrap();
        assert_eq!(client_init_val["type"], "client/init");
        assert_eq!(client_init_val["payload"]["version"], 1);
        let client_pub_b64 = client_init_val["payload"]["client_id"].as_str().unwrap();
        let client_pub = URL_SAFE_NO_PAD.decode(client_pub_b64).unwrap();

        // 4. Send server/init + Noise msg 1 as server initiator
        let server_identity = Identity::generate().unwrap();
        let server_id = server_identity.client_id();
        let server_init_str = json!({
            "type": "server/init",
            "payload": { "server_id": server_id, "version": 1 }
        })
        .to_string();
        ws_write_frame(&mut ws, 1, server_init_str.as_bytes()).await;

        let prologue = [client_init_bytes.as_slice(), server_init_str.as_bytes()].concat();
        let client_pub_arr: [u8; 32] = client_pub.try_into().unwrap();
        let mut server_eph = [0u8; 32];
        getrandom::getrandom(&mut server_eph).unwrap();
        let mut initiator = noise::TestInitiator::new(
            server_identity,
            server_eph,
            client_pub_arr,
            &prologue,
            SENTINEL_PSK,
        );

        let msg1_inner = json!({
            "psk_id": compute_psk_id(&SENTINEL_PSK),
            "psk_category": "sn"
        })
        .to_string();
        let msg1_bytes = initiator.write_message1(msg1_inner.as_bytes()).unwrap();
        let nh1 = json!({
            "type": "noise/handshake",
            "payload": { "data": URL_SAFE_NO_PAD.encode(&msg1_bytes) }
        })
        .to_string();
        ws_write_frame(&mut ws, 1, nh1.as_bytes()).await;

        // 5. Receive Noise msg 2
        let (op2, msg2_raw) = ws_read_frame(&mut ws).await;
        assert_eq!(op2, 1);
        let msg2_val: serde_json::Value = serde_json::from_slice(&msg2_raw).unwrap();
        assert_eq!(msg2_val["type"], "noise/handshake");
        let msg2_bytes = URL_SAFE_NO_PAD
            .decode(msg2_val["payload"]["data"].as_str().unwrap())
            .unwrap();
        let (pt2, _h, mut srv_enc, mut srv_dec) = initiator.read_message2(&msg2_bytes).unwrap();
        assert_eq!(pt2, b"{}");

        // 6. Send server/hello (encrypted)
        let sh =
            json!({"type": "server/hello", "payload": {"name": "Music Assistant"}}).to_string();
        for f in srv_enc.seal(BIN_TYPE_JSON, sh.as_bytes()).unwrap() {
            ws_write_frame(&mut ws, 2, &f).await;
        }

        // 7. Read encrypted client/hello
        let (op_h, ct_h) = ws_read_frame(&mut ws).await;
        assert_eq!(op_h, 2);
        let pt = srv_dec.open(&ct_h).unwrap().unwrap();
        assert_eq!(pt[0], BIN_TYPE_JSON);
        let ch: serde_json::Value = serde_json::from_slice(&pt[1..]).unwrap();
        assert_eq!(ch["type"], "client/hello");
        assert_eq!(ch["payload"]["name"], "Test Invoke");

        // 8. Send server/activate with playback + player@v1 + controller@v1
        let act = json!({
            "type": "server/activate",
            "payload": {
                "activities": ["playback"],
                "active_roles": ["player@v1", "controller@v1"]
            }
        })
        .to_string();
        for f in srv_enc.seal(BIN_TYPE_JSON, act.as_bytes()).unwrap() {
            ws_write_frame(&mut ws, 2, &f).await;
        }

        // 9. Handle the 8-message client/time burst using an independent monotonic server clock
        let server_origin = Instant::now();
        let server_now = || 50_000_000i64 + server_origin.elapsed().as_micros() as i64;
        for _ in 0..clock::BURST_SIZE {
            let (op_t, ct_t) = ws_read_frame(&mut ws).await;
            assert_eq!(op_t, 2);
            let p = srv_dec.open(&ct_t).unwrap().unwrap();
            assert_eq!(p[0], BIN_TYPE_JSON);
            let v: serde_json::Value = serde_json::from_slice(&p[1..]).unwrap();
            assert_eq!(v["type"], "client/time");
            let t1 = v["payload"]["client_transmitted"].as_i64().unwrap();
            let t2 = server_now();
            let t3 = t2 + 10;
            // Simulate ~1 ms network transit so max_error > 0 reliably on loopback.
            tokio::time::sleep(Duration::from_millis(1)).await;
            let st = json!({
                "type": "server/time",
                "payload": {
                    "client_transmitted": t1,
                    "server_received": t2,
                    "server_transmitted": t3
                }
            })
            .to_string();
            for f in srv_enc.seal(BIN_TYPE_JSON, st.as_bytes()).unwrap() {
                ws_write_frame(&mut ws, 2, &f).await;
            }
        }

        // 10. Expect initial client/state right after the valid burst
        let (_, ct_s) = ws_read_frame(&mut ws).await;
        let p = srv_dec.open(&ct_s).unwrap().unwrap();
        let cs: serde_json::Value = serde_json::from_slice(&p[1..]).unwrap();
        assert_eq!(cs["type"], "client/state");
        assert_eq!(cs["payload"]["available"], true);
        assert_eq!(cs["payload"]["player"]["volume"], 50);

        // 11. Send server/command volume=72 and verify vol_tx + updated client/state
        let vcmd = json!({
            "type": "server/command",
            "payload": { "player": { "command": "volume", "volume": 72 } }
        })
        .to_string();
        for f in srv_enc.seal(BIN_TYPE_JSON, vcmd.as_bytes()).unwrap() {
            ws_write_frame(&mut ws, 2, &f).await;
        }
        assert_eq!(vol_rx.recv().await.unwrap(), 72);

        let (_, ct_s2) = ws_read_frame(&mut ws).await;
        let p2 = srv_dec.open(&ct_s2).unwrap().unwrap();
        let cs2: serde_json::Value = serde_json::from_slice(&p2[1..]).unwrap();
        assert_eq!(cs2["type"], "client/state");
        assert_eq!(cs2["payload"]["player"]["volume"], 72);

        // 12. Send stream/start (48kHz 16-bit stereo PCM) + 1 audio chunk scheduled 100ms ahead
        // (matching MIN_BUFFER_MS so unoptimized debug AEAD never makes the chunk arrive late).
        let now_srv = server_now();
        let ss = json!({
            "type": "stream/start",
            "payload": {
                "server_transmitted": now_srv,
                "player": { "codec": "pcm", "sample_rate": 48000, "channels": 2, "bit_depth": 16 }
            }
        })
        .to_string();
        for f in srv_enc.seal(BIN_TYPE_JSON, ss.as_bytes()).unwrap() {
            ws_write_frame(&mut ws, 2, &f).await;
        }

        let mut chunk_body = Vec::new();
        let play_server_ts = server_now() + player::HW_LATENCY_US + 100_000;
        chunk_body.extend_from_slice(&play_server_ts.to_be_bytes());
        chunk_body.extend_from_slice(&100_000u32.to_be_bytes());
        for _ in 0..480 {
            chunk_body.extend_from_slice(&4321i16.to_le_bytes());
            chunk_body.extend_from_slice(&(-4321i16).to_le_bytes());
        }
        for f in srv_enc.seal(BIN_TYPE_AUDIO, &chunk_body).unwrap() {
            ws_write_frame(&mut ws, 2, &f).await;
        }

        // Wait for startup schedule + playout tick to fill MixerSlot (up to 200ms).
        let deadline = Instant::now() + Duration::from_millis(200);
        while (!slot.is_active() || slot.available() < 480 * 2) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            slot.is_active(),
            "MixerSlot should be active after PCM chunk"
        );
        let avail = slot.available();
        let mut drained = vec![0i32; avail];
        slot.read_copy(&mut drained);
        let non_zero = drained.iter().filter(|&&s| s != 0).count();
        assert!(
            non_zero >= 470 * 2,
            "MixerSlot should contain decoded PCM: avail={}, non_zero={}, first={:?}, last={:?}",
            avail,
            non_zero,
            drained.first(),
            drained.last()
        );
        assert!(
            drained.contains(&(4321i32 << 16)),
            "decoded Sendspin PCM sample should reach MixerSlot"
        );

        server_handle.abort();
    }

    async fn setup_test_server(
        unpaired_access: bool,
    ) -> (
        std::net::SocketAddr,
        Arc<SharedState>,
        broadcast::Sender<SessionCtrl>,
        tokio::task::JoinHandle<()>,
    ) {
        let slot = MixerSlot::new();
        let (ctrl_tx, _) = broadcast::channel::<SessionCtrl>(16);
        let client_identity = Identity::generate().unwrap();
        let state = Arc::new(SharedState {
            identity: client_identity,
            device_name: Mutex::new("Test Invoke".into()),
            enabled: AtomicBool::new(true),
            unpaired_access: AtomicBool::new(unpaired_access),
            output_delay_ms: AtomicU64::new(0),
            volume: AtomicU8::new(50),
            muted: AtomicBool::new(false),
            suspended: AtomicBool::new(false),
            slot,
            vol_tx: None,
            ws_tx: None,
            status: Mutex::new(SendspinStatus::default()),
            active: Mutex::new(None),
            last_playback_server: Mutex::new(None),
            next_conn_id: AtomicU64::new(1),
            ctrl_tx: ctrl_tx.clone(),
            playing: Arc::new(AtomicBool::new(false)),
            source_started_tx: None,
            config_path: None,
            last_server_path: None,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_router(Arc::clone(&state));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, state, ctrl_tx, handle)
    }

    async fn complete_guest_handshake(
        addr: std::net::SocketAddr,
        roles: &[&str],
    ) -> (TcpStream, noise::NoiseEncryptor, noise::NoiseDecryptor) {
        let (mut ws, resp_ok) = http_upgrade(addr, "").await;
        assert!(resp_ok.starts_with("HTTP/1.1 101"), "got: {resp_ok}");

        let (_, client_init_bytes) = ws_read_frame(&mut ws).await;
        let client_init_val: serde_json::Value =
            serde_json::from_slice(&client_init_bytes).unwrap();
        let client_pub: [u8; 32] = URL_SAFE_NO_PAD
            .decode(client_init_val["payload"]["client_id"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();

        let server_identity = Identity::generate().unwrap();
        let server_id = server_identity.client_id();
        let server_init_str = json!({
            "type": "server/init",
            "payload": { "server_id": server_id, "version": 1 }
        })
        .to_string();
        ws_write_frame(&mut ws, 1, server_init_str.as_bytes()).await;

        let prologue = [client_init_bytes.as_slice(), server_init_str.as_bytes()].concat();
        let mut server_eph = [0u8; 32];
        getrandom::getrandom(&mut server_eph).unwrap();
        let mut initiator = noise::TestInitiator::new(
            server_identity,
            server_eph,
            client_pub,
            &prologue,
            SENTINEL_PSK,
        );
        let msg1_payload = json!({
            "psk_id": compute_psk_id(&SENTINEL_PSK),
            "psk_category": "sn"
        })
        .to_string();
        let msg1 = initiator.write_message1(msg1_payload.as_bytes()).unwrap();
        let nh1 = json!({
            "type": "noise/handshake",
            "payload": { "data": URL_SAFE_NO_PAD.encode(&msg1) }
        })
        .to_string();
        ws_write_frame(&mut ws, 1, nh1.as_bytes()).await;

        let (_, msg2_raw) = ws_read_frame(&mut ws).await;
        let msg2_val: serde_json::Value = serde_json::from_slice(&msg2_raw).unwrap();
        let msg2_bytes = URL_SAFE_NO_PAD
            .decode(msg2_val["payload"]["data"].as_str().unwrap())
            .unwrap();
        let (_, _, mut srv_enc, mut srv_dec) = initiator.read_message2(&msg2_bytes).unwrap();

        let sh =
            json!({"type": "server/hello", "payload": {"name": "Music Assistant"}}).to_string();
        for f in srv_enc.seal(BIN_TYPE_JSON, sh.as_bytes()).unwrap() {
            ws_write_frame(&mut ws, 2, &f).await;
        }
        let (_, ct_h) = ws_read_frame(&mut ws).await;
        let _ = srv_dec.open(&ct_h).unwrap().unwrap();

        let act = json!({
            "type": "server/activate",
            "payload": {
                "activities": ["playback"],
                "active_roles": roles,
            }
        })
        .to_string();
        for f in srv_enc.seal(BIN_TYPE_JSON, act.as_bytes()).unwrap() {
            ws_write_frame(&mut ws, 2, &f).await;
        }
        // Drain first client/time probe started upon admission.
        let (_, ct_t) = ws_read_frame(&mut ws).await;
        let _ = srv_dec.open(&ct_t).unwrap().unwrap();

        (ws, srv_enc, srv_dec)
    }

    #[tokio::test]
    async fn ws_oversized_frame_disconnects_cleanly() {
        let _guard = lock_loopback_tests().await;
        let (addr, state, _ctrl_tx, handle) = setup_test_server(true).await;
        let (mut ws, resp_ok) = http_upgrade(addr, "").await;
        assert!(resp_ok.starts_with("HTTP/1.1 101"));

        // Drain client/init
        let _ = ws_read_frame(&mut ws).await;

        // Send a binary frame exceeding MAX_WS_MESSAGE_BYTES (64 KiB)
        let big = vec![0u8; MAX_WS_MESSAGE_BYTES + 1024];
        ws_write_frame(&mut ws, 2, &big).await;

        // Server must close the connection cleanly (Close frame or EOF) and release owner.
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            let mut h2 = [0u8; 2];
            match ws.read_exact(&mut h2).await {
                Ok(_) => (h2[0] & 0x0F) == 8, // Close opcode
                Err(_) => true,
            }
        })
        .await
        .unwrap();
        assert!(closed, "oversized frame should close WebSocket");
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!state.has_active_session());
        handle.abort();
    }

    #[tokio::test]
    async fn guest_session_disconnects_when_unpaired_access_disabled() {
        let _guard = lock_loopback_tests().await;
        let (addr, state, ctrl_tx, handle) = setup_test_server(true).await;
        let (mut ws, _srv_enc, mut srv_dec) =
            complete_guest_handshake(addr, &[ROLE_PLAYER_V1]).await;
        assert!(state.has_active_session());

        state.unpaired_access.store(false, Ordering::Release);
        let _ = ctrl_tx.send(SessionCtrl::UnpairedAccessDisabled);

        let (op, ct) = tokio::time::timeout(Duration::from_secs(2), ws_read_frame(&mut ws))
            .await
            .unwrap();
        assert_eq!(op, 2);
        let plain = srv_dec.open(&ct).unwrap().unwrap();
        let val: serde_json::Value = serde_json::from_slice(&plain[1..]).unwrap();
        assert_eq!(val["type"], "client/goodbye");
        assert_eq!(val["payload"]["reason"], "pairing_required");

        handle.abort();
    }

    #[tokio::test]
    async fn encrypted_artwork_transfer_updates_and_clears_cache() {
        let _guard = lock_loopback_tests().await;
        let (addr, state, _ctrl_tx, handle) = setup_test_server(true).await;
        let (mut ws, mut srv_enc, _srv_dec) =
            complete_guest_handshake(addr, &[ROLE_ARTWORK_V1]).await;

        let ss = json!({
            "type": "stream/start",
            "payload": {
                "server_transmitted": 1000,
                "artwork": {
                    "channels": [{
                        "source": "album",
                        "format": "jpeg",
                        "width": 512,
                        "height": 512
                    }]
                }
            }
        })
        .to_string();
        for f in srv_enc.seal(BIN_TYPE_JSON, ss.as_bytes()).unwrap() {
            ws_write_frame(&mut ws, 2, &f).await;
        }

        let jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];
        let mut announce = Vec::with_capacity(14);
        announce.push(BIN_TYPE_ARTWORK_CH0);
        announce.push(artwork::ARTWORK_FLAG_ANNOUNCE);
        announce.extend_from_slice(&0i64.to_be_bytes()); // immediate display
        announce.extend_from_slice(&(jpeg.len() as u32).to_be_bytes());
        for f in srv_enc.seal(BIN_TYPE_ARTWORK_CH0, &announce[1..]).unwrap() {
            ws_write_frame(&mut ws, 2, &f).await;
        }

        let mut part = Vec::with_capacity(1 + jpeg.len());
        part.push(0x00); // flags = part
        part.extend_from_slice(&jpeg);
        for f in srv_enc.seal(BIN_TYPE_ARTWORK_CH0, &part).unwrap() {
            ws_write_frame(&mut ws, 2, &f).await;
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut seen = false;
        while Instant::now() < deadline {
            if let Some((mime, bytes)) = cached_artwork() {
                if mime == "image/jpeg" && bytes == jpeg {
                    seen = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(seen, "encrypted artwork@v1 image should populate cache");
        assert!(
            state
                .status
                .lock()
                .unwrap()
                .artwork_url
                .starts_with("/api/sendspin/artwork?v="),
            "status artwork_url should point to cached endpoint"
        );

        // Send stream/end for artwork and confirm cache clears.
        let se = json!({
            "type": "stream/end",
            "payload": { "roles": ["artwork"] }
        })
        .to_string();
        for f in srv_enc.seal(BIN_TYPE_JSON, se.as_bytes()).unwrap() {
            ws_write_frame(&mut ws, 2, &f).await;
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        while cached_artwork().is_some() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            cached_artwork().is_none(),
            "stream/end should clear artwork cache"
        );
        assert!(
            state.status.lock().unwrap().artwork_url.is_empty(),
            "stream/end should clear status artwork_url"
        );

        handle.abort();
    }
}
