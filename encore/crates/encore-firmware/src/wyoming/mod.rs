//! Wyoming voice satellite loop managed by [`crate::voice::VoiceSubsystem`].
//!
//! TCP server on port 10700 (configurable). Advertised via mDNS as
//! `_wyoming._tcp.local.` only when enabled with an `allowed_ip` set.
//!
//! Home Assistant connects and routes audio through its Assist voice pipeline
//! (openWakeWord / microWakeWord → Whisper → LLM/Intent → Piper TTS) as well
//! as `assist_satellite.announce` announcements and voice timers.

pub mod protocol;

#[cfg(target_os = "linux")]
use crate::led::LedCmd;
#[cfg(target_os = "linux")]
use crate::subsystem::SubsystemContext;
#[cfg(target_os = "linux")]
use crate::voice::audio::{
    decode_tts_to_mixer_stereo, generate_timer_chime_cycle, normalize_led_style,
    pcm_i32_speech_level, set_tcp_keepalive, LocalVad, MAX_TTS_QUEUE_SAMPLES, MIC_RATE, MIXER_RATE,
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
use protocol::{read_event, write_event, WyomingEvent};
#[cfg(target_os = "linux")]
use serde_json::json;
#[cfg(target_os = "linux")]
use std::collections::VecDeque;
#[cfg(target_os = "linux")]
use std::net::IpAddr;
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;
#[cfg(target_os = "linux")]
use tokio::io::BufReader;
#[cfg(target_os = "linux")]
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
#[cfg(target_os = "linux")]
use tokio::sync::mpsc;
#[cfg(target_os = "linux")]
use tokio::time::{Duration, Instant};
#[cfg(target_os = "linux")]
use tracing::{debug, info, warn};

/// Default Wyoming satellite TCP listen port.
pub const DEFAULT_PORT: u16 = 10700;
#[cfg(target_os = "linux")]
const DEFAULT_NAME: &str = "Invoke";
#[cfg(target_os = "linux")]
const MIC_WIDTH: u16 = 2; // S16_LE
#[cfg(target_os = "linux")]
const MIC_CHANNELS: u16 = 1;
#[cfg(target_os = "linux")]
const LISTENING_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(target_os = "linux")]
const THINKING_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(target_os = "linux")]
const REFUSED_LOG_INTERVAL: Duration = Duration::from_secs(10);

#[cfg(target_os = "linux")]
fn effective_port(cfg: &VoiceRuntimeConfig) -> u16 {
    if cfg.wyoming_port == 0 {
        DEFAULT_PORT
    } else {
        cfg.wyoming_port
    }
}

#[cfg(target_os = "linux")]
fn effective_name(cfg: &VoiceRuntimeConfig) -> String {
    let trimmed = cfg.device_name.trim();
    if trimmed.is_empty() {
        DEFAULT_NAME.to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(target_os = "linux")]
fn waiting_detail(cfg: &VoiceRuntimeConfig) -> String {
    if let Some(ip) = cfg.allowed_ip {
        format!("Waiting for Home Assistant ({ip} only)")
    } else {
        "Set Allowed Home Assistant IP to enable Wyoming".to_string()
    }
}

#[cfg(target_os = "linux")]
fn bind_listener(port: u16) -> Result<tokio::net::TcpListener> {
    let socket = tokio::net::TcpSocket::new_v4().context("create Wyoming socket")?;
    socket.set_reuseaddr(true).ok();
    socket
        .bind(std::net::SocketAddr::from(([0, 0, 0, 0], port)))
        .context("bind Wyoming TCP")?;
    socket.listen(16).context("listen Wyoming TCP")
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
fn broadcast_idle_status(
    res: &VoiceResources,
    cfg: &VoiceRuntimeConfig,
    key_path: &Path,
    state: &str,
    detail: &str,
) {
    res.interruptible.store(false, Ordering::Release);
    let (has_key, fp) = crate::esphome::noise::psk_status(key_path);
    if let Some(ref tx) = res.ws_tx {
        let msg = ServerMsg::VoiceStatus(VoiceStatus {
            protocol: "wyoming".into(),
            enabled: cfg.enabled,
            connected: false,
            state: state.into(),
            port: effective_port(cfg),
            wake_word: String::new(),
            last_transcript: String::new(),
            led_style: normalize_led_style(&cfg.led_style),
            local_vad: cfg.local_vad,
            esphome_has_key: has_key,
            esphome_key_fingerprint: fp,
            status_detail: detail.to_string(),
        });
        if let Ok(json) = serde_json::to_string(&msg) {
            let _ = tx.send(json);
        }
    }
}

#[cfg(target_os = "linux")]
fn handle_idle_cmd(
    cmd: Option<VoiceSubsystemCmd>,
    cfg: &mut VoiceRuntimeConfig,
    res: &VoiceResources,
    key_path: &Path,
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
            let detail = waiting_detail(cfg);
            broadcast_idle_status(res, cfg, key_path, "idle", &detail);
            None
        }
        VoiceSubsystemCmd::EsphomeKeyUpdated | VoiceSubsystemCmd::RequestStatus => {
            let detail = waiting_detail(cfg);
            broadcast_idle_status(res, cfg, key_path, "idle", &detail);
            None
        }
        VoiceSubsystemCmd::Trigger => {
            info!("Wyoming: PTT trigger ignored (no Home Assistant connected)");
            None
        }
        VoiceSubsystemCmd::CancelAlert => None,
    }
}

/// Main Wyoming accept loop managed by [`crate::voice::VoiceSubsystem`].
#[cfg(target_os = "linux")]
pub async fn run_wyoming_loop(
    mut cfg: VoiceRuntimeConfig,
    res: &mut VoiceResources,
    key_path: &Path,
    ctx: &SubsystemContext,
    suspend_rx: &mut tokio::sync::watch::Receiver<bool>,
    mut suspended: bool,
) -> VoiceLoopExit {
    let mut refused_logged: Option<Instant> = None;
    let mut shutdown_rx = ctx.shutdown.resubscribe();

    // Open TCP listener only when unsuspended and an allowed Home Assistant IP is configured.
    let (allowed_ip, listener) = loop {
        if suspended {
            broadcast_idle_status(res, &cfg, key_path, "disabled", "Suspended by group");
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
                    if let Some(exit) = handle_idle_cmd(cmd, &mut cfg, res, key_path) {
                        return exit;
                    }
                }
            }
            continue;
        }

        let Some(allowed_ip) = cfg.allowed_ip else {
            let port = effective_port(&cfg);
            info!(
                "Wyoming: no allowed_ip configured, keeping port {} closed",
                port
            );
            broadcast_idle_status(
                res,
                &cfg,
                key_path,
                "idle",
                "Set Allowed Home Assistant IP to enable Wyoming",
            );
            tokio::select! {
                biased;
                _ = shutdown_rx.recv() => return VoiceLoopExit::Shutdown,
                Ok(()) = suspend_rx.changed() => {
                    suspended = *suspend_rx.borrow_and_update();
                }
                cmd = recv_cmd(res) => {
                    if let Some(exit) = handle_idle_cmd(cmd, &mut cfg, res, key_path) {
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
                    "Wyoming: listening on port {} (name='{}', allowed_ip={}, led_style={}, local_vad={})",
                    port,
                    effective_name(&cfg),
                    allowed_ip,
                    normalize_led_style(&cfg.led_style),
                    cfg.local_vad
                );
                let detail = waiting_detail(&cfg);
                broadcast_idle_status(res, &cfg, key_path, "idle", &detail);
                break (allowed_ip, l);
            }
            Err(e) => {
                warn!("Wyoming: failed to bind TCP port {}: {}", port, e);
                broadcast_idle_status(
                    res,
                    &cfg,
                    key_path,
                    "error",
                    &format!("Bind port {port} failed: {e}"),
                );
                tokio::select! {
                    biased;
                    _ = shutdown_rx.recv() => return VoiceLoopExit::Shutdown,
                    Ok(()) = suspend_rx.changed() => {
                        suspended = *suspend_rx.borrow_and_update();
                    }
                    cmd = recv_cmd(res) => {
                        if let Some(exit) = handle_idle_cmd(cmd, &mut cfg, res, key_path) {
                            return exit;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }
        }
    };

    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.recv() => {
                info!("Wyoming: shutdown");
                return VoiceLoopExit::Shutdown;
            }
            Ok(()) = suspend_rx.changed() => {
                if *suspend_rx.borrow_and_update() {
                    info!("Wyoming: suspended by group (follower mode)");
                    return VoiceLoopExit::Reload(cfg);
                }
            }
            cmd = recv_cmd(res) => {
                if let Some(exit) = handle_idle_cmd(cmd, &mut cfg, res, key_path) {
                    return exit;
                }
            }
            accept = listener.accept() => {
                match accept {
                    Ok((stream, addr)) => {
                        let peer_v4 = match addr.ip() {
                            IpAddr::V4(v4) => Some(v4),
                            IpAddr::V6(v6) => v6.to_ipv4_mapped(),
                        };
                        if peer_v4 != Some(allowed_ip) {
                            let should_log = refused_logged
                                .is_none_or(|t| t.elapsed() >= REFUSED_LOG_INTERVAL);
                            if should_log {
                                warn!(
                                    "Wyoming: refused connection from {} (allowed={})",
                                    addr, allowed_ip
                                );
                                refused_logged = Some(Instant::now());
                            }
                            drop(stream);
                            continue;
                        }

                        info!("Wyoming: client connected from {}", addr);
                        set_tcp_keepalive(&stream);
                        let (read_half, write_half) = stream.into_split();
                        let reader = BufReader::new(read_half);

                        let mut session = Session::new(cfg.clone(), key_path);
                        let exit = session
                            .run(reader, write_half, res, ctx, suspend_rx)
                            .await;
                        session.cleanup(res, key_path);
                        ctx.health.inc_msg();
                        if let Some(exit) = exit {
                            return exit;
                        }
                        cfg = session.cfg;
                        let detail = waiting_detail(&cfg);
                        broadcast_idle_status(res, &cfg, key_path, "idle", &detail);
                    }
                    Err(e) => {
                        warn!("Wyoming: accept error: {}", e);
                    }
                }
            }
        }
    }
}

/// A single Home Assistant client session through the full Wyoming voice cycle.
#[cfg(target_os = "linux")]
struct Session {
    cfg: VoiceRuntimeConfig,
    name: String,
    key_fingerprint: String,
    has_key: bool,
    /// Incoming TTS audio format.
    tts_rate: u32,
    tts_channels: u16,
    /// Bounded queue (120 s max) of resampled 48 kHz stereo `i32` samples awaiting MixerSlot.
    tts_queue: VecDeque<i32>,
    /// True from `audio-start` until the last sample drains out of `MixerSlot`.
    tts_active: bool,
    /// True once HA sends `audio-stop` (draining remaining queued samples).
    tts_eof: bool,
    /// Mute outgoing mic stream while TTS plays.
    muted: bool,
    /// True while a push-to-talk (ASR-only) pipeline is in flight.
    ptt_active: bool,
    /// True while inside `streaming_loop`.
    streaming: bool,
    /// Current pipeline phase for WebUI status.
    phase: String,
    wake_word: String,
    last_transcript: String,
    /// Auto-clear error LED after a brief display window.
    error_clear_at: Option<Instant>,
    /// Separate watchdogs: 20 s for `listening`, 60 s for `thinking`.
    phase_deadline: Option<Instant>,
    /// True while a synthesized timer alert chime is looping on `res.slot`.
    timer_chime_active: bool,
    /// Auto-stop deadline for an unattended timer alert (60 s).
    timer_deadline: Option<Instant>,
    /// Local VAD state (used only when `cfg.local_vad == true`).
    vad: LocalVad,
}

#[cfg(target_os = "linux")]
impl Session {
    fn new(cfg: VoiceRuntimeConfig, key_path: &Path) -> Self {
        let (has_key, key_fingerprint) = crate::esphome::noise::psk_status(key_path);
        let name = effective_name(&cfg);
        Self {
            cfg,
            name,
            key_fingerprint,
            has_key,
            tts_rate: 22050,
            tts_channels: 1,
            tts_queue: VecDeque::new(),
            tts_active: false,
            tts_eof: false,
            muted: false,
            ptt_active: false,
            streaming: false,
            phase: "idle".to_string(),
            wake_word: String::new(),
            last_transcript: String::new(),
            error_clear_at: None,
            phase_deadline: None,
            timer_chime_active: false,
            timer_deadline: None,
            vad: LocalVad::new(),
        }
    }

    fn start_timer_chime(&mut self, res: &VoiceResources) {
        self.timer_chime_active = true;
        self.timer_deadline = Some(Instant::now() + Duration::from_secs(60));
        res.slot.set_active(true);
        res.slot.set_duck_requested(true);
        if !self.tts_active {
            self.tts_queue.clear();
            self.tts_queue.extend(generate_timer_chime_cycle());
            self.pump_tts(res);
        }
    }

    fn stop_timer_chime(&mut self, res: &VoiceResources) {
        if !self.timer_chime_active {
            return;
        }
        self.timer_chime_active = false;
        self.timer_deadline = None;
        if !self.tts_active {
            self.tts_queue.clear();
            res.slot.clear();
            res.slot.set_active(false);
            res.slot.set_duck_requested(false);
        }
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

    fn refresh_key_status(&mut self, key_path: &Path) {
        let (has_key, fp) = crate::esphome::noise::psk_status(key_path);
        self.has_key = has_key;
        self.key_fingerprint = fp;
    }

    fn broadcast_status(&self, res: &VoiceResources, connected: bool) {
        let busy_voice = self.tts_active || self.phase == "timer";
        res.interruptible.store(busy_voice, Ordering::Release);
        if let Some(ref tx) = res.ws_tx {
            let detail = if connected {
                "Connected (Wyoming)".to_string()
            } else {
                waiting_detail(&self.cfg)
            };
            let msg = ServerMsg::VoiceStatus(VoiceStatus {
                protocol: "wyoming".into(),
                enabled: self.cfg.enabled,
                connected,
                state: self.phase.clone(),
                port: effective_port(&self.cfg),
                wake_word: self.wake_word.clone(),
                last_transcript: self.last_transcript.clone(),
                led_style: normalize_led_style(&self.cfg.led_style),
                local_vad: self.cfg.local_vad,
                esphome_has_key: self.has_key,
                esphome_key_fingerprint: self.key_fingerprint.clone(),
                status_detail: detail,
            });
            if let Ok(json) = serde_json::to_string(&msg) {
                let _ = tx.send(json);
            }
        }
    }

    async fn run(
        &mut self,
        mut reader: BufReader<OwnedReadHalf>,
        mut writer: OwnedWriteHalf,
        res: &mut VoiceResources,
        ctx: &SubsystemContext,
        suspend_rx: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Option<VoiceLoopExit> {
        let mut shutdown_rx = ctx.shutdown.resubscribe();
        let handshake = tokio::select! {
            biased;
            _ = shutdown_rx.recv() => return Some(VoiceLoopExit::Shutdown),
            Ok(()) = suspend_rx.changed() => {
                if *suspend_rx.borrow_and_update() {
                    return Some(VoiceLoopExit::Reload(self.cfg.clone()));
                }
                return None;
            }
            r = self.handshake(&mut reader, &mut writer) => r,
        };
        match handshake {
            Ok(true) => {}
            Ok(false) => return None,
            Err(e) => {
                warn!("Wyoming: handshake error: {}", e);
                return None;
            }
        }

        self.streaming_loop(reader, &mut writer, res, ctx, suspend_rx)
            .await
    }

    // ── Handshake ──

    async fn handshake(
        &self,
        reader: &mut BufReader<OwnedReadHalf>,
        writer: &mut OwnedWriteHalf,
    ) -> Result<bool> {
        loop {
            let event = match read_event(reader).await? {
                Some(e) => e,
                None => return Ok(false),
            };

            match event.event_type.as_str() {
                "describe" => {
                    self.send_info(writer).await?;
                }
                "run-satellite" => {
                    info!("Wyoming: run-satellite received");
                    return Ok(true);
                }
                "ping" => {
                    write_event(writer, &WyomingEvent::new("pong", event.data)).await?;
                }
                other => {
                    debug!("Wyoming: handshake ignoring {}", other);
                }
            }
        }
    }

    /// Respond with satellite capabilities.
    async fn send_info(&self, writer: &mut OwnedWriteHalf) -> Result<()> {
        let info = WyomingEvent::new(
            "info",
            json!({
                "satellite": {
                    "name": self.name,
                    "attribution": { "name": "Encore", "url": "https://github.com/ScottNorton/Encore" },
                    "installed": true,
                    "description": "Harman Kardon Invoke (Encore)",
                    "version": encore_common::VERSION,
                    "area": "",
                    "has_vad": false,
                    "active_wake_words": null,
                    "max_active_wake_words": null,
                    "supports_trigger": true,
                },
                "asr": [],
                "tts": [],
                "handle": [],
                "intent": [],
                "wake": [],
            }),
        );
        write_event(writer, &info).await?;
        info!("Wyoming: sent satellite info (name={})", self.name);
        Ok(())
    }

    /// Arm Home Assistant's always-on hands-free wake-word pipeline.
    async fn start_wake_pipeline(&self, writer: &mut OwnedWriteHalf) -> Result<()> {
        let pipeline = WyomingEvent::new(
            "run-pipeline",
            json!({
                "start_stage": "wake",
                "end_stage": "tts",
                "restart_on_end": true,
            }),
        );
        write_event(writer, &pipeline).await?;
        let audio_start = WyomingEvent::new(
            "audio-start",
            json!({
                "rate": MIC_RATE,
                "width": MIC_WIDTH,
                "channels": MIC_CHANNELS,
            }),
        );
        write_event(writer, &audio_start).await?;
        info!("Wyoming: armed hands-free wake-word pipeline (wake -> tts, restart_on_end=true)");
        Ok(())
    }

    /// Start a Push-to-Talk pipeline bypassing wake word (`asr -> tts`).
    async fn start_ptt_pipeline(
        &mut self,
        writer: &mut OwnedWriteHalf,
        res: &VoiceResources,
    ) -> Result<()> {
        let _ = write_event(writer, &WyomingEvent::new("audio-stop", json!({}))).await;

        let pipeline = WyomingEvent::new(
            "run-pipeline",
            json!({
                "start_stage": "asr",
                "end_stage": "tts",
                "restart_on_end": false,
            }),
        );
        write_event(writer, &pipeline).await?;
        let audio_start = WyomingEvent::new(
            "audio-start",
            json!({
                "rate": MIC_RATE,
                "width": MIC_WIDTH,
                "channels": MIC_CHANNELS,
            }),
        );
        write_event(writer, &audio_start).await?;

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
        info!("Wyoming: PTT triggered (asr -> tts)");
        Ok(())
    }

    async fn send_mic_chunk(&self, writer: &mut OwnedWriteHalf, samples: &[i16]) -> Result<()> {
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        let event = WyomingEvent::with_payload(
            "audio-chunk",
            json!({
                "rate": MIC_RATE,
                "width": MIC_WIDTH,
                "channels": MIC_CHANNELS,
            }),
            bytes,
        );
        write_event(writer, &event).await
    }

    // ── Streaming Loop ──

    async fn streaming_loop(
        &mut self,
        mut reader: BufReader<OwnedReadHalf>,
        writer: &mut OwnedWriteHalf,
        res: &mut VoiceResources,
        ctx: &SubsystemContext,
        suspend_rx: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Option<VoiceLoopExit> {
        self.streaming = true;
        self.phase = "idle".to_string();
        self.phase_deadline = None;
        self.vad.reset();
        self.broadcast_status(res, true);

        if let Err(e) = self.start_wake_pipeline(writer).await {
            warn!("Wyoming: failed to start initial wake pipeline: {}", e);
            return None;
        }

        info!("Wyoming: streaming started (capture pipeline -> HA)");

        // Read Wyoming events in a dedicated task so `tokio::select!` never
        // cancels `read_event` mid-frame.
        let (event_tx, mut event_rx) = mpsc::channel::<Result<Option<WyomingEvent>>>(32);
        let reader_task = tokio::spawn(async move {
            loop {
                let item = read_event(&mut reader).await;
                let done = matches!(&item, Ok(None) | Err(_));
                if event_tx.send(item).await.is_err() || done {
                    break;
                }
            }
        });

        let mut cmd_rx = res.cmd_rx.take();
        let mut mic_rx = res.mic_rx.take();
        let mut shutdown_rx = ctx.shutdown.resubscribe();
        let mut pace_tick = tokio::time::interval(Duration::from_millis(30));
        pace_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut exit_reason: Option<VoiceLoopExit> = None;

        while self.streaming {
            tokio::select! {
                biased;
                _ = shutdown_rx.recv() => {
                    exit_reason = Some(VoiceLoopExit::Shutdown);
                    break;
                }
                Ok(()) = suspend_rx.changed() => {
                    if *suspend_rx.borrow_and_update() {
                        info!("Wyoming: suspended by group during session");
                        exit_reason = Some(VoiceLoopExit::Reload(self.cfg.clone()));
                        break;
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
                        Some(samples) if !self.muted => {
                            let force_stream = self.phase == "listening" || self.ptt_active;
                            if self.cfg.local_vad && !force_stream {
                                let to_send = self.vad.process(&samples);
                                let mut write_err = false;
                                for chunk in to_send {
                                    if self.send_mic_chunk(writer, &chunk).await.is_err() {
                                        write_err = true;
                                        break;
                                    }
                                }
                                if write_err {
                                    warn!("Wyoming: write failed, disconnecting");
                                    break;
                                }
                            } else if self.send_mic_chunk(writer, &samples).await.is_err() {
                                warn!("Wyoming: write failed, disconnecting");
                                break;
                            }
                        }
                        Some(_) => {}
                        None => {
                            warn!("Wyoming: mic capture channel closed");
                            break;
                        }
                    }
                }
                event = event_rx.recv() => {
                    match event {
                        Some(Ok(Some(ev))) => {
                            if let Err(e) = self.handle_event(ev, writer, res, ctx).await {
                                warn!("Wyoming: handle_event error: {}, disconnecting", e);
                                break;
                            }
                        }
                        Some(Ok(None)) | None => {
                            info!("Wyoming: client disconnected");
                            break;
                        }
                        Some(Err(e)) => {
                            warn!("Wyoming: read error: {:#}", e);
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
                        match cmd {
                            VoiceSubsystemCmd::Trigger => {
                                if self.timer_chime_active {
                                    self.stop_timer_chime(res);
                                }
                                if self.tts_active {
                                    info!("Wyoming: TTS interrupted by Push-to-Talk");
                                    self.finish_tts(writer, res).await;
                                }
                                if let Err(e) = self.start_ptt_pipeline(writer, res).await {
                                    warn!("Wyoming: PTT trigger failed: {}", e);
                                    break;
                                }
                            }
                            VoiceSubsystemCmd::CancelAlert => {
                                if self.tts_active {
                                    info!("Wyoming: TTS interrupted by button");
                                    self.finish_tts(writer, res).await;
                                } else if self.phase == "timer" {
                                    info!("Wyoming: timer alert cancelled by button");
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
                                    exit_reason = Some(VoiceLoopExit::Reload(self.cfg.clone()));
                                    break;
                                }
                                self.vad.reset();
                                self.broadcast_status(res, true);
                            }
                            VoiceSubsystemCmd::EsphomeKeyUpdated => {
                                self.broadcast_status(res, true);
                            }
                        }
                    }
                }
                _ = pace_tick.tick() => {
                    if self.tts_active {
                        self.pump_tts(res);
                        if self.tts_eof && self.tts_queue.is_empty() && res.slot.available() < 512 {
                            self.finish_tts(writer, res).await;
                        }
                    } else if self.timer_chime_active {
                        if let Some(deadline) = self.timer_deadline {
                            if Instant::now() >= deadline {
                                info!("Wyoming: timer alert auto-stopped after 60s");
                                self.stop_timer_chime(res);
                                if self.phase == "timer" {
                                    self.phase = "idle".to_string();
                                    self.send_led(res, LedCmd::VoiceDone);
                                    self.broadcast_status(res, true);
                                }
                            } else {
                                if self.tts_queue.len() < 9600 {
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
                                warn!("Wyoming: {} timed out — resetting to idle", self.phase);
                                self.phase_deadline = None;
                                self.ptt_active = false;
                                res.slot.set_duck_requested(false);
                                self.phase = "idle".to_string();
                                self.send_led(res, LedCmd::VoiceDone);
                                self.broadcast_status(res, true);
                                let _ = self.start_wake_pipeline(writer).await;
                            } else {
                                self.phase_deadline = None;
                            }
                        }
                    }
                }
            }
        }

        reader_task.abort();
        res.cmd_rx = cmd_rx;
        res.mic_rx = mic_rx;
        exit_reason
    }

    // ── Event Handling ──

    async fn handle_event(
        &mut self,
        event: WyomingEvent,
        writer: &mut OwnedWriteHalf,
        res: &VoiceResources,
        ctx: &SubsystemContext,
    ) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        match event.event_type.as_str() {
            "detect" => {
                debug!("Wyoming: detect received (waiting for wake word)");
                if !self.tts_active && self.phase != "timer" {
                    self.ptt_active = false;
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

            "detection" => {
                let name = event
                    .data
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("wake_word");
                info!("Wyoming: wake word '{}' detected", name);
                ctx.health.beat(now);
                ctx.health.inc_msg();
                self.wake_word = name.to_string();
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

            "transcribe" => {
                debug!("Wyoming: STT started");
                self.error_clear_at = None;
                self.phase = "listening".to_string();
                self.phase_deadline = Some(Instant::now() + LISTENING_TIMEOUT);
                res.slot.set_duck_requested(true);
                self.send_voice_led(
                    res,
                    "L_101_c_listening",
                    true,
                    LedAnimation::CortanaListening,
                );
                self.broadcast_status(res, true);
            }

            "voice-started" => {
                debug!("Wyoming: voice started");
            }

            "voice-stopped" => {
                debug!("Wyoming: voice stopped -> thinking");
                self.phase = "thinking".to_string();
                self.phase_deadline = Some(Instant::now() + THINKING_TIMEOUT);
                self.send_voice_led(res, "L_104_c_thinking", true, LedAnimation::CortanaThinking);
                self.broadcast_status(res, true);
            }

            "transcript" => {
                let text = event
                    .data
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                info!("Wyoming: STT \"{}\"", text);
                self.last_transcript = text.to_string();
                if self.phase == "listening" {
                    self.phase = "thinking".to_string();
                    self.phase_deadline = Some(Instant::now() + THINKING_TIMEOUT);
                    self.send_voice_led(
                        res,
                        "L_104_c_thinking",
                        true,
                        LedAnimation::CortanaThinking,
                    );
                }
                self.broadcast_status(res, true);
            }

            "synthesize" => {
                let text = event
                    .data
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                debug!("Wyoming: synthesize \"{}\"", text);
            }

            "audio-start" => {
                let rate = event
                    .data
                    .get("rate")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(22050) as u32;
                let width = event
                    .data
                    .get("width")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(2) as u16;
                let channels = event
                    .data
                    .get("channels")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1) as u16;

                info!(
                    "Wyoming: TTS/announce start {}Hz {}bit {}ch",
                    rate,
                    width * 8,
                    channels
                );
                self.stop_timer_chime(res);
                self.muted = true;
                self.error_clear_at = None;
                self.phase = "speaking".to_string();
                self.phase_deadline = None;
                self.start_playback(res, rate, channels);
                self.send_voice_cmd(res, VoiceCmd::TtsStarted);
                self.send_voice_led(
                    res,
                    "L_105_c_cortanaspeaking",
                    true,
                    LedAnimation::CortanaSpeaking { level: 30 },
                );
                self.broadcast_status(res, true);
            }

            "audio-chunk" => {
                if self.tts_active && !event.payload.is_empty() {
                    self.enqueue_playback(res, &event.payload);
                }
            }

            "audio-stop" => {
                if !self.tts_active {
                    return Ok(());
                }
                debug!(
                    "Wyoming: TTS stream EOF (queued={} samples, slot={} samples)",
                    self.tts_queue.len(),
                    res.slot.available()
                );
                let total = self.tts_queue.len() + res.slot.available();
                let rem = total % 512;
                if rem != 0 {
                    let pad = 512 - rem;
                    self.tts_queue.extend(std::iter::repeat_n(0i32, pad));
                }
                self.tts_eof = true;
                if self.tts_queue.is_empty() && res.slot.available() < 512 {
                    self.finish_tts(writer, res).await;
                }
            }

            "timer-started" | "timer-updated" => {
                debug!("Wyoming: {}", event.event_type);
            }

            "timer-finished" => {
                info!("Wyoming: timer finished — starting audible chime");
                self.phase = "timer".to_string();
                self.phase_deadline = None;
                self.start_timer_chime(res);
                self.send_voice_led(res, "L_112_c_timer", true, LedAnimation::CortanaError);
                self.broadcast_status(res, true);
            }

            "timer-cancelled" => {
                debug!("Wyoming: timer cancelled");
                self.stop_timer_chime(res);
                if self.phase == "timer" {
                    self.phase = "idle".to_string();
                    self.phase_deadline = None;
                    self.send_led(res, LedCmd::VoiceDone);
                    self.broadcast_status(res, true);
                }
            }

            "run-pipeline" => {
                let start = event
                    .data
                    .get("start_stage")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                let end = event
                    .data
                    .get("end_stage")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                let restart_on_end = event
                    .data
                    .get("restart_on_end")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                info!(
                    "Wyoming: HA requested pipeline {} -> {} (restart_on_end={})",
                    start, end, restart_on_end
                );
                if start == "asr" {
                    self.stop_timer_chime(res);
                    self.muted = false;
                    self.streaming = true;
                    self.ptt_active = !restart_on_end;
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
                    let audio_start = WyomingEvent::new(
                        "audio-start",
                        json!({
                            "rate": MIC_RATE,
                            "width": MIC_WIDTH,
                            "channels": MIC_CHANNELS,
                        }),
                    );
                    write_event(writer, &audio_start).await?;
                }
            }

            "ping" => {
                write_event(writer, &WyomingEvent::new("pong", event.data)).await?;
            }

            "pause-satellite" => {
                info!("Wyoming: paused by Home Assistant");
                self.streaming = false;
            }

            "run-satellite" => {
                debug!("Wyoming: re-run (already streaming)");
            }

            "describe" => {
                self.send_info(writer).await?;
            }

            "error" => {
                let text = event
                    .data
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                warn!("Wyoming: HA error: {}", text);
                self.muted = false;
                res.slot.set_duck_requested(false);
                self.phase = "error".to_string();
                self.phase_deadline = None;
                self.error_clear_at = Some(Instant::now() + Duration::from_millis(1800));
                self.send_voice_cmd(res, VoiceCmd::Abort);
                self.send_voice_led(res, "L_108_c_error", false, LedAnimation::CortanaError);
                self.broadcast_status(res, true);
                if self.ptt_active {
                    self.ptt_active = false;
                    let _ = self.start_wake_pipeline(writer).await;
                }
            }

            other => {
                debug!("Wyoming: event {}", other);
            }
        }

        Ok(())
    }

    // ── Buffered & Paced TTS Playback via MixerSlot ──

    fn start_playback(&mut self, res: &VoiceResources, rate: u32, channels: u16) {
        self.tts_rate = rate.max(8000);
        self.tts_channels = channels.max(1);
        self.tts_queue.clear();
        self.tts_active = true;
        self.tts_eof = false;
        res.slot.clear();
        res.slot.set_duck_requested(true);
        res.slot.set_active(true);
        debug!(
            "Wyoming: playback started ({}Hz {}ch -> {}Hz stereo via MixerSlot)",
            self.tts_rate, self.tts_channels, MIXER_RATE
        );
    }

    fn enqueue_playback(&mut self, res: &VoiceResources, data: &[u8]) {
        let stereo = decode_tts_to_mixer_stereo(data, self.tts_rate, self.tts_channels);
        let room = MAX_TTS_QUEUE_SAMPLES.saturating_sub(self.tts_queue.len());
        if stereo.len() <= room {
            self.tts_queue.extend(stereo);
        } else {
            if room > 0 {
                self.tts_queue.extend(stereo.into_iter().take(room));
            }
            warn!("Wyoming: TTS queue reached 120 s cap, dropping excess");
        }
        self.pump_tts(res);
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

        const TARGET_SLOT_SAMPLES: usize = 14_400;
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

    async fn finish_tts(&mut self, writer: &mut OwnedWriteHalf, res: &VoiceResources) {
        info!("Wyoming: TTS/announce playback complete");
        self.tts_active = false;
        self.tts_eof = false;
        self.tts_queue.clear();
        res.slot.clear();
        res.slot.set_active(false);
        self.muted = false;

        self.send_voice_cmd(res, VoiceCmd::TtsDone);
        write_event(writer, &WyomingEvent::new("played", json!({})))
            .await
            .ok();

        if self.timer_chime_active {
            self.phase = "timer".to_string();
            res.slot.set_active(true);
            res.slot.set_duck_requested(true);
            self.send_voice_led(res, "L_112_c_timer", true, LedAnimation::CortanaError);
        } else {
            res.slot.set_duck_requested(false);
            self.phase = "idle".to_string();
            self.send_led(res, LedCmd::VoiceDone);
        }
        self.broadcast_status(res, true);

        if self.ptt_active {
            self.ptt_active = false;
            let _ = self.start_wake_pipeline(writer).await;
        }
    }

    // ── Cleanup ──

    fn cleanup(&mut self, res: &VoiceResources, key_path: &Path) {
        self.streaming = false;
        self.tts_active = false;
        self.tts_eof = false;
        self.tts_queue.clear();
        self.timer_chime_active = false;
        self.timer_deadline = None;
        self.phase_deadline = None;
        res.slot.clear();
        res.slot.set_active(false);
        res.slot.set_duck_requested(false);
        self.muted = false;
        self.ptt_active = false;
        self.phase = "idle".to_string();
        self.refresh_key_status(key_path);
        self.send_voice_cmd(res, VoiceCmd::PipelineComplete);
        self.send_led(res, LedCmd::VoiceDone);
        self.broadcast_status(res, false);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::audio::mixer::MixerSlot;
    use crate::subsystem::SubsystemHealth;
    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicBool, AtomicU8};
    use std::sync::Arc;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::broadcast;

    #[tokio::test]
    async fn run_wyoming_loop_requires_allowed_ip_and_caps_queue() {
        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let key_path = std::env::temp_dir().join("encore_test_wyoming_nonexistent_key");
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
            protocol: "wyoming".into(),
            device_name: "Test".into(),
            wyoming_port: port,
            esphome_port: 6053,
            allowed_ip: None,
            led_style: "stock".into(),
            local_vad: true,
        };
        let ctx = SubsystemContext {
            name: "wyoming",
            shutdown: shutdown_rx,
            health: Arc::new(SubsystemHealth::new()),
        };

        let task = tokio::spawn(async move {
            run_wyoming_loop(cfg, &mut res, &key_path, &ctx, &mut suspend_rx, false).await
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());

        cmd_tx
            .send(VoiceSubsystemCmd::UpdateConfig(VoiceRuntimeConfig {
                enabled: true,
                protocol: "wyoming".into(),
                device_name: "Test".into(),
                wyoming_port: port,
                esphome_port: 6053,
                allowed_ip: Some(Ipv4Addr::LOCALHOST),
                led_style: "stock".into(),
                local_vad: true,
            }))
            .await
            .unwrap();
        let exit = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(exit, VoiceLoopExit::Reload(_)));
        let _ = shutdown_tx.send(());
    }
}
