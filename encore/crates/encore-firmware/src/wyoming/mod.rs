//! Wyoming voice satellite subsystem.
//!
//! TCP server on port 10700 (configurable). Advertised via mDNS as
//! `_wyoming._tcp.local.` so Home Assistant auto-discovers it.
//!
//! Home Assistant connects and routes audio through its Assist voice pipeline
//! (openWakeWord / microWakeWord → Whisper → LLM/Intent → Piper TTS) as well
//! as `assist_satellite.announce` announcements and voice timers.
//!
//! Mic audio comes from the native ALSA capture pipeline (16 kHz mono S16,
//! far-field beamformed by the SHARC DSP) and is streamed as `audio-chunk`
//! events. TTS responses and announcements are buffered and paced into
//! `MixerSlot` so arbitrary-length speech plays smoothly to completion before
//! emitting `played` back to Home Assistant, while driving live voice-reactive
//! Cortana LED animations on the 13-LED ring.

pub mod protocol;

#[cfg(target_os = "linux")]
use crate::audio::capture::CaptureConsumer;
#[cfg(target_os = "linux")]
use crate::audio::mixer::MixerSlot;
#[cfg(target_os = "linux")]
use crate::audio::resample::resample_linear;
#[cfg(target_os = "linux")]
use crate::led::LedCmd;
#[cfg(target_os = "linux")]
use crate::subsystem::{Subsystem, SubsystemContext};
#[cfg(target_os = "linux")]
use crate::wakeword::VoiceCmd;
#[cfg(target_os = "linux")]
use anyhow::{Context, Result};
#[cfg(target_os = "linux")]
use encore_common::protocol::{LedAnimation, ServerMsg, SubsystemState, VoiceStatus};
#[cfg(target_os = "linux")]
use protocol::{read_event, write_event, WyomingEvent};
#[cfg(target_os = "linux")]
use serde_json::json;
#[cfg(target_os = "linux")]
use std::collections::VecDeque;
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use tokio::io::BufReader;
#[cfg(target_os = "linux")]
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
#[cfg(target_os = "linux")]
use tokio::sync::{broadcast, mpsc};
#[cfg(target_os = "linux")]
use tokio::time::{Duration, Instant};
#[cfg(target_os = "linux")]
use tracing::{debug, info, warn};

/// Default Wyoming satellite TCP listen port.
pub const DEFAULT_PORT: u16 = 10700;
#[cfg(target_os = "linux")]
const DEFAULT_NAME: &str = "Invoke";

// Mic capture settings (from capture pipeline — 16 kHz mono S16)
#[cfg(target_os = "linux")]
const MIC_RATE: u32 = 16000;
#[cfg(target_os = "linux")]
const MIC_WIDTH: u16 = 2; // S16_LE
#[cfg(target_os = "linux")]
const MIC_CHANNELS: u16 = 1;

// Mixer output rate (must match audio subsystem)
#[cfg(target_os = "linux")]
const MIXER_RATE: u32 = 48000;

/// Runtime commands sent to the Wyoming subsystem from buttons, WebUI, or config saves.
#[derive(Debug, Clone)]
pub enum WyomingCmd {
    /// Push-to-talk trigger (long-press top touch or WebUI "Talk" button).
    Trigger,
    /// Cancel an active timer/alarm alert LED on any button press.
    CancelAlert,
    /// Re-broadcast current `VoiceStatus` to connected WebUI clients.
    RequestStatus,
    /// Live-update Wyoming settings without rebooting.
    UpdateConfig {
        enabled: bool,
        led_style: String,
        local_vad: bool,
    },
}

/// Pure-Rust energy + zero-crossing-rate local Voice Activity Detector (VAD)
/// with a ~500 ms pre-roll ring buffer and 1.5 s hangover.
///
/// Optional (off by default): when enabled, silences LAN streaming while the
/// room is quiet and flushes the pre-roll buffer on speech onset so wake-word
/// detection in Home Assistant never clips the first syllable.
pub struct LocalVad {
    /// Pre-roll ring buffer (up to ~500 ms at 16 kHz = 8000 samples).
    pre_roll: VecDeque<Vec<i16>>,
    pre_roll_samples: usize,
    max_pre_roll_samples: usize,
    /// Remaining hangover samples to keep streaming after speech drops.
    hangover_remaining: usize,
    hangover_samples: usize,
    /// Smoothed background noise floor (RMS in i16 units).
    noise_floor: f32,
    active: bool,
}

impl LocalVad {
    pub fn new() -> Self {
        Self {
            pre_roll: VecDeque::new(),
            pre_roll_samples: 0,
            max_pre_roll_samples: 8000, // 500 ms @ 16 kHz
            hangover_remaining: 0,
            hangover_samples: 24000, // 1500 ms @ 16 kHz
            noise_floor: 180.0,
            active: false,
        }
    }

    pub fn reset(&mut self) {
        self.pre_roll.clear();
        self.pre_roll_samples = 0;
        self.hangover_remaining = 0;
        self.active = false;
    }

    /// Feed a 16 kHz mono S16 chunk. Returns chunks to stream to Home Assistant
    /// (empty when silent; flushed pre-roll + current chunk on speech onset).
    pub fn process(&mut self, samples: &[i16]) -> Vec<Vec<i16>> {
        if samples.is_empty() {
            return Vec::new();
        }
        let rms = chunk_rms_i16(samples);
        let threshold = (self.noise_floor * 2.6).max(320.0);
        let is_speech = rms >= threshold;

        if is_speech {
            self.hangover_remaining = self.hangover_samples;
            if !self.active {
                self.active = true;
                let mut out: Vec<Vec<i16>> = self.pre_roll.drain(..).collect();
                self.pre_roll_samples = 0;
                out.push(samples.to_vec());
                return out;
            }
            return vec![samples.to_vec()];
        }

        // Adapt noise floor slowly during non-speech
        self.noise_floor = (self.noise_floor * 0.985 + rms * 0.015).clamp(60.0, 2000.0);

        if self.active {
            if self.hangover_remaining > samples.len() {
                self.hangover_remaining -= samples.len();
                return vec![samples.to_vec()];
            }
            self.hangover_remaining = 0;
            self.active = false;
        }

        // Buffer into pre-roll ring while silent
        self.pre_roll.push_back(samples.to_vec());
        self.pre_roll_samples += samples.len();
        while self.pre_roll_samples > self.max_pre_roll_samples {
            if let Some(old) = self.pre_roll.pop_front() {
                self.pre_roll_samples = self.pre_roll_samples.saturating_sub(old.len());
            } else {
                break;
            }
        }

        Vec::new()
    }
}

impl Default for LocalVad {
    fn default() -> Self {
        Self::new()
    }
}

/// Compute RMS amplitude of an `i16` PCM slice.
fn chunk_rms_i16(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let f = s as f64;
            f * f
        })
        .sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

/// Compute normalized speech envelope level (`0..=100`) from stereo 32-bit PCM
/// samples (`i16 << 16`) for driving the voice-reactive `CortanaSpeaking` LED.
pub fn pcm_i32_speech_level(samples: &[i32]) -> u8 {
    if samples.is_empty() {
        return 0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let norm = (s >> 16) as f64 / 32768.0;
            norm * norm
        })
        .sum();
    let rms = (sum_sq / samples.len() as f64).sqrt();
    // Speech RMS typically sits around 0.03..0.25; curve softly into 0..=100.
    let shaped = (rms * 4.5).sqrt().clamp(0.0, 1.0);
    (shaped * 100.0).round() as u8
}

/// Convert raw S16_LE PCM bytes (mono or stereo) at `src_rate` into 48 kHz
/// stereo `i32` (`i16 << 16`) samples suitable for `MixerSlot`.
#[cfg(target_os = "linux")]
fn decode_tts_to_mixer_stereo(data: &[u8], src_rate: u32, channels: u16) -> Vec<i32> {
    if data.len() < 2 {
        return Vec::new();
    }
    let raw: Vec<i16> = data
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();

    if channels >= 2 {
        let mut left = Vec::with_capacity(raw.len() / 2);
        let mut right = Vec::with_capacity(raw.len() / 2);
        for pair in raw.chunks_exact(2) {
            left.push(pair[0]);
            right.push(pair[1]);
        }
        let l_res = resample_linear(&left, src_rate, MIXER_RATE);
        let r_res = resample_linear(&right, src_rate, MIXER_RATE);
        let n = l_res.len().min(r_res.len());
        let mut stereo = Vec::with_capacity(n * 2);
        for i in 0..n {
            stereo.push((l_res[i] as i32) << 16);
            stereo.push((r_res[i] as i32) << 16);
        }
        stereo
    } else {
        let resampled = resample_linear(&raw, src_rate, MIXER_RATE);
        let mut stereo = Vec::with_capacity(resampled.len() * 2);
        for &s in &resampled {
            let s32 = (s as i32) << 16;
            stereo.push(s32);
            stereo.push(s32);
        }
        stereo
    }
}

/// Wyoming voice satellite subsystem.
#[cfg(target_os = "linux")]
pub struct WyomingSubsystem {
    port: u16,
    name: String,
    enabled: bool,
    led_style: String,
    local_vad: bool,
    slot: Arc<MixerSlot>,
    mic_rx: Option<CaptureConsumer>,
    voice_cmd_tx: Option<mpsc::Sender<VoiceCmd>>,
    led_tx: Option<mpsc::Sender<LedCmd>>,
    cmd_rx: Option<mpsc::Receiver<WyomingCmd>>,
    ws_tx: Option<broadcast::Sender<String>>,
    suspend_rx: Option<tokio::sync::watch::Receiver<bool>>,
    /// True while Wyoming TTS or a timer alert is active, so a hardware tap
    /// can interrupt voice without also toggling music playback.
    interruptible: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(target_os = "linux")]
impl WyomingSubsystem {
    pub fn new(
        slot: Arc<MixerSlot>,
        mic_rx: CaptureConsumer,
        voice_cmd_tx: Option<mpsc::Sender<VoiceCmd>>,
        port: Option<u16>,
        name: Option<String>,
        led_tx: Option<mpsc::Sender<LedCmd>>,
        cmd_rx: Option<mpsc::Receiver<WyomingCmd>>,
        ws_tx: Option<broadcast::Sender<String>>,
        enabled: bool,
        led_style: String,
        local_vad: bool,
    ) -> Self {
        Self {
            port: port.filter(|&p| p > 0).unwrap_or(DEFAULT_PORT),
            name: name
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_NAME.to_string()),
            enabled,
            led_style: if led_style == "stock" {
                "stock".to_string()
            } else {
                "cortana".to_string()
            },
            local_vad,
            slot,
            mic_rx: Some(mic_rx),
            voice_cmd_tx,
            led_tx,
            cmd_rx,
            ws_tx,
            suspend_rx: None,
            interruptible: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Shared flag set while Wyoming TTS or a timer alert is active.
    pub fn interruptible_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&self.interruptible)
    }

    /// Set the suspend channel for group sync (follower mode pauses Wyoming).
    pub fn set_suspend_rx(&mut self, rx: tokio::sync::watch::Receiver<bool>) {
        self.suspend_rx = Some(rx);
    }

    fn broadcast_idle_status(&self) {
        if let Some(ref tx) = self.ws_tx {
            let msg = ServerMsg::VoiceStatus(VoiceStatus {
                enabled: self.enabled,
                connected: false,
                state: if self.enabled {
                    "idle".into()
                } else {
                    "disabled".into()
                },
                port: self.port,
                wake_word: String::new(),
                last_transcript: String::new(),
                led_style: self.led_style.clone(),
                local_vad: self.local_vad,
            });
            if let Ok(json) = serde_json::to_string(&msg) {
                let _ = tx.send(json);
            }
        }
    }
}

/// Enable TCP keepalive on an accepted satellite connection so a silently dead
/// peer (half-open: the HA host vanished with no FIN/RST — e.g. the satellite's
/// link flips from USB-RNDIS to Wi-Fi) is detected by the kernel within ~35s.
#[cfg(target_os = "linux")]
fn set_tcp_keepalive(stream: &tokio::net::TcpStream) {
    use std::os::unix::io::AsRawFd;
    let fd = stream.as_raw_fd();
    let on: libc::c_int = 1;
    let idle: libc::c_int = 20;
    let intvl: libc::c_int = 5;
    let cnt: libc::c_int = 3;
    let set = |level: libc::c_int, name: libc::c_int, val: &libc::c_int| unsafe {
        libc::setsockopt(
            fd,
            level,
            name,
            val as *const libc::c_int as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, &on);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, &idle);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, &intvl);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, &cnt);
}

#[cfg(target_os = "linux")]
#[async_trait::async_trait]
impl Subsystem for WyomingSubsystem {
    fn name(&self) -> &'static str {
        "wyoming"
    }

    async fn run(&mut self, mut ctx: SubsystemContext) -> Result<()> {
        ctx.health.set_state(SubsystemState::Running);

        let socket = tokio::net::TcpSocket::new_v4().context("create Wyoming socket")?;
        socket.set_reuseaddr(true).ok();
        socket
            .bind(std::net::SocketAddr::from(([0, 0, 0, 0], self.port)))
            .context("bind Wyoming TCP")?;
        let listener = socket.listen(128).context("listen Wyoming TCP")?;

        info!(
            "Wyoming: listening on port {} (name='{}', enabled={}, led_style={}, local_vad={})",
            self.port, self.name, self.enabled, self.led_style, self.local_vad
        );
        self.broadcast_idle_status();

        let has_suspend = self.suspend_rx.is_some();
        let (_suspend_dummy_tx, suspend_dummy_rx) = tokio::sync::watch::channel(false);
        let mut suspend_rx = self.suspend_rx.take().unwrap_or(suspend_dummy_rx);
        let mut suspended = false;

        loop {
            let can_accept = self.enabled && !suspended;
            tokio::select! {
                accept = listener.accept(), if can_accept => {
                    match accept {
                        Ok((stream, addr)) => {
                            info!("Wyoming: client connected from {}", addr);
                            set_tcp_keepalive(&stream);
                            let (read_half, write_half) = stream.into_split();
                            let reader = BufReader::new(read_half);

                            let cmd_rx = self.cmd_rx.take();
                            let mic_rx = self.mic_rx.take();
                            let mut session = Session::new(
                                &self.name,
                                self.port,
                                self.enabled,
                                self.led_style.clone(),
                                self.local_vad,
                                self.slot.clone(),
                                mic_rx,
                                self.voice_cmd_tx.clone(),
                                self.led_tx.clone(),
                                cmd_rx,
                                self.ws_tx.clone(),
                                self.interruptible.clone(),
                            );
                            match session.run(reader, write_half, &ctx).await {
                                Ok(()) => info!("Wyoming: session ended normally"),
                                Err(e) => warn!("Wyoming: session error: {}", e),
                            }
                            // Recover owned resources and any live config updates
                            self.enabled = session.enabled;
                            self.led_style = session.led_style;
                            self.local_vad = session.local_vad;
                            self.cmd_rx = session.cmd_rx.take();
                            self.mic_rx = session.mic_rx.take();
                            self.broadcast_idle_status();
                            ctx.health.inc_msg();
                        }
                        Err(e) => {
                            warn!("Wyoming: accept error: {}", e);
                        }
                    }
                }
                cmd = async {
                    if let Some(ref mut rx) = self.cmd_rx {
                        rx.recv().await
                    } else {
                        std::future::pending().await
                    }
                } => {
                    if let Some(cmd) = cmd {
                        match cmd {
                            WyomingCmd::UpdateConfig { enabled, led_style, local_vad } => {
                                self.enabled = enabled;
                                self.led_style = if led_style == "stock" {
                                    "stock".to_string()
                                } else {
                                    "cortana".to_string()
                                };
                                self.local_vad = local_vad;
                                info!(
                                    "Wyoming: config updated (enabled={}, led_style={}, local_vad={})",
                                    self.enabled, self.led_style, self.local_vad
                                );
                                self.broadcast_idle_status();
                            }
                            WyomingCmd::RequestStatus => {
                                self.broadcast_idle_status();
                            }
                            WyomingCmd::Trigger => {
                                info!("Wyoming: PTT trigger ignored (no Home Assistant connected)");
                            }
                            WyomingCmd::CancelAlert => {}
                        }
                    }
                }
                Ok(()) = suspend_rx.changed(), if has_suspend => {
                    let suspend = *suspend_rx.borrow_and_update();
                    if suspend && !suspended {
                        info!("Wyoming: suspended by group (follower mode)");
                        suspended = true;
                        self.slot.set_active(false);
                        self.slot.set_duck_requested(false);
                    } else if !suspend && suspended {
                        info!("Wyoming: resumed by group");
                        suspended = false;
                    }
                }
                _ = ctx.shutdown.recv() => {
                    info!("Wyoming: shutdown");
                    break;
                }
            }
        }

        Ok(())
    }
}

/// A single Home Assistant client session through the full voice cycle.
#[cfg(target_os = "linux")]
struct Session {
    name: String,
    port: u16,
    enabled: bool,
    led_style: String,
    local_vad: bool,
    slot: Arc<MixerSlot>,
    mic_rx: Option<CaptureConsumer>,
    voice_cmd_tx: Option<mpsc::Sender<VoiceCmd>>,
    led_tx: Option<mpsc::Sender<LedCmd>>,
    cmd_rx: Option<mpsc::Receiver<WyomingCmd>>,
    ws_tx: Option<broadcast::Sender<String>>,
    /// Incoming TTS audio format.
    tts_rate: u32,
    tts_channels: u16,
    /// Unbounded queue of resampled 48 kHz stereo `i32` samples awaiting MixerSlot.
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
    /// Watchdog deadline for `listening` / `thinking` phases so a dropped HA
    /// pipeline never leaves the Cortana ring or music ducking stuck.
    phase_deadline: Option<Instant>,
    /// Shared flag set while TTS or a timer alert is active.
    interruptible: Arc<std::sync::atomic::AtomicBool>,
    /// True while a synthesized timer alert chime is looping on `self.slot`.
    timer_chime_active: bool,
    /// Auto-stop deadline for an unattended timer alert (60 s).
    timer_deadline: Option<Instant>,
    /// Local VAD state (used only when `local_vad == true`).
    vad: LocalVad,
}

#[cfg(target_os = "linux")]
impl Session {
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: &str,
        port: u16,
        enabled: bool,
        led_style: String,
        local_vad: bool,
        slot: Arc<MixerSlot>,
        mic_rx: Option<CaptureConsumer>,
        voice_cmd_tx: Option<mpsc::Sender<VoiceCmd>>,
        led_tx: Option<mpsc::Sender<LedCmd>>,
        cmd_rx: Option<mpsc::Receiver<WyomingCmd>>,
        ws_tx: Option<broadcast::Sender<String>>,
        interruptible: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        Self {
            name: name.to_string(),
            port,
            enabled,
            led_style,
            local_vad,
            slot,
            mic_rx,
            voice_cmd_tx,
            led_tx,
            cmd_rx,
            ws_tx,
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
            interruptible,
            timer_chime_active: false,
            timer_deadline: None,
            vad: LocalVad::new(),
        }
    }

    fn start_timer_chime(&mut self) {
        self.timer_chime_active = true;
        self.timer_deadline = Some(Instant::now() + Duration::from_secs(60));
        self.slot.set_active(true);
        self.slot.set_duck_requested(true);
        if !self.tts_active {
            self.tts_queue.clear();
            self.tts_queue.extend(generate_timer_chime_cycle());
            self.pump_tts();
        }
    }

    fn stop_timer_chime(&mut self) {
        if !self.timer_chime_active {
            return;
        }
        self.timer_chime_active = false;
        self.timer_deadline = None;
        if !self.tts_active {
            self.tts_queue.clear();
            self.slot.clear();
            self.slot.set_active(false);
            self.slot.set_duck_requested(false);
        }
    }

    fn send_led(&self, cmd: LedCmd) {
        if let Some(ref tx) = self.led_tx {
            let _ = tx.try_send(cmd);
        }
    }

    fn send_voice_led(&self, stock_bin: &str, repeat: bool, fallback: LedAnimation) {
        let name = if self.led_style == "stock" {
            stock_bin.to_string()
        } else {
            String::new()
        };
        self.send_led(LedCmd::PlayBinOrFallback {
            name,
            repeat,
            fallback,
        });
    }

    fn send_voice_cmd(&self, cmd: VoiceCmd) {
        if let Some(ref tx) = self.voice_cmd_tx {
            let _ = tx.try_send(cmd);
        }
    }

    fn broadcast_status(&mut self, connected: bool) {
        let busy_voice = self.tts_active || self.phase == "timer";
        self.interruptible
            .store(busy_voice, std::sync::atomic::Ordering::Release);
        if matches!(self.phase.as_str(), "listening" | "thinking") {
            if self.phase_deadline.is_none() {
                self.phase_deadline = Some(Instant::now() + Duration::from_secs(20));
            }
        } else {
            self.phase_deadline = None;
        }
        if let Some(ref tx) = self.ws_tx {
            let msg = ServerMsg::VoiceStatus(VoiceStatus {
                enabled: self.enabled,
                connected,
                state: self.phase.clone(),
                port: self.port,
                wake_word: self.wake_word.clone(),
                last_transcript: self.last_transcript.clone(),
                led_style: self.led_style.clone(),
                local_vad: self.local_vad,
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
        ctx: &SubsystemContext,
    ) -> Result<()> {
        if !self.handshake(&mut reader, &mut writer).await? {
            return Ok(());
        }

        let result = self.streaming_loop(reader, &mut writer, ctx).await;
        self.cleanup();
        result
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
    ///
    /// Empty wake/asr/tts lists tell HA to use its own Assist pipeline services
    /// (openWakeWord / microWakeWord, Whisper, LLM, Piper).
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
                    "supports_trigger": false,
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
    async fn start_ptt_pipeline(&mut self, writer: &mut OwnedWriteHalf) -> Result<()> {
        // End any pending wake-word audio stream cleanly before starting ASR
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
        self.slot.set_duck_requested(true);
        self.send_voice_cmd(VoiceCmd::PipelineStarted);
        self.send_voice_led("L_101_c_listening", true, LedAnimation::CortanaListening);
        self.broadcast_status(true);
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
        ctx: &SubsystemContext,
    ) -> Result<()> {
        self.streaming = true;
        self.phase = "idle".to_string();
        self.vad.reset();
        self.broadcast_status(true);

        // Immediately arm hands-free wake-word detection so HA accepts mic chunks
        if let Err(e) = self.start_wake_pipeline(writer).await {
            warn!("Wyoming: failed to start initial wake pipeline: {}", e);
            return Err(e);
        }

        info!("Wyoming: streaming started (capture pipeline -> HA)");

        // Read Wyoming events in a dedicated task so `tokio::select!` never
        // cancels `read_event` mid-frame (between header/data and binary PCM
        // payload), which would desynchronize the TCP stream.
        let (event_tx, mut event_rx) = mpsc::channel::<Result<Option<WyomingEvent>>>(32);
        let reader_task = tokio::spawn(async move {
            loop {
                let res = read_event(&mut reader).await;
                let done = matches!(&res, Ok(None) | Err(_));
                if event_tx.send(res).await.is_err() || done {
                    break;
                }
            }
        });

        let mut cmd_rx = self.cmd_rx.take();
        let mut mic_rx = self.mic_rx.take();
        // 30 ms pacing tick: feeds queued TTS into MixerSlot, updates CortanaSpeaking
        // envelope level, finishes TTS drain + emits `played`, and clears error LED.
        let mut pace_tick = tokio::time::interval(Duration::from_millis(30));
        pace_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        while self.streaming {
            tokio::select! {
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
                            if self.local_vad && !force_stream {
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
                        Some(_) => {} // muted during TTS playback
                        None => {
                            warn!("Wyoming: mic capture channel closed");
                            break;
                        }
                    }
                }
                event = event_rx.recv() => {
                    match event {
                        Some(Ok(Some(ev))) => {
                            if let Err(e) = self.handle_event(ev, writer, ctx).await {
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
                            WyomingCmd::Trigger => {
                                if self.timer_chime_active {
                                    self.stop_timer_chime();
                                }
                                if self.tts_active {
                                    info!("Wyoming: TTS interrupted by Push-to-Talk");
                                    self.finish_tts(writer).await;
                                }
                                if let Err(e) = self.start_ptt_pipeline(writer).await {
                                    warn!("Wyoming: PTT trigger failed: {}", e);
                                    break;
                                }
                            }
                            WyomingCmd::CancelAlert => {
                                if self.tts_active {
                                    info!("Wyoming: TTS interrupted by button");
                                    self.finish_tts(writer).await;
                                } else if self.phase == "timer" {
                                    info!("Wyoming: timer alert cancelled by button");
                                    self.stop_timer_chime();
                                    self.phase = "idle".to_string();
                                    self.send_led(LedCmd::VoiceDone);
                                    self.broadcast_status(true);
                                }
                            }
                            WyomingCmd::RequestStatus => {
                                self.broadcast_status(true);
                            }
                            WyomingCmd::UpdateConfig { enabled, led_style, local_vad } => {
                                self.enabled = enabled;
                                self.led_style = if led_style == "stock" {
                                    "stock".to_string()
                                } else {
                                    "cortana".to_string()
                                };
                                self.local_vad = local_vad;
                                self.vad.reset();
                                self.broadcast_status(true);
                                if !enabled {
                                    info!("Wyoming: disabled via config, closing session");
                                    self.streaming = false;
                                }
                            }
                        }
                    }
                }
                _ = pace_tick.tick() => {
                    if self.tts_active {
                        self.pump_tts();
                        // Mixer thread reads in 512-sample periods (256 stereo frames),
                        // so any tail < 512 samples will never be consumed.
                        if self.tts_eof && self.tts_queue.is_empty() && self.slot.available() < 512 {
                            self.finish_tts(writer).await;
                        }
                    } else if self.timer_chime_active {
                        if let Some(deadline) = self.timer_deadline {
                            if Instant::now() >= deadline {
                                info!("Wyoming: timer alert auto-stopped after 60s");
                                self.stop_timer_chime();
                                if self.phase == "timer" {
                                    self.phase = "idle".to_string();
                                    self.send_led(LedCmd::VoiceDone);
                                    self.broadcast_status(true);
                                }
                            } else {
                                // Keep at least ~100ms queued so the chime loops gaplessly.
                                if self.tts_queue.len() < 9600 {
                                    self.tts_queue.extend(generate_timer_chime_cycle());
                                }
                                self.pump_tts();
                            }
                        }
                    }
                    if let Some(clear_at) = self.error_clear_at {
                        if Instant::now() >= clear_at {
                            self.error_clear_at = None;
                            if self.phase == "error" {
                                self.phase = "idle".to_string();
                                self.send_led(LedCmd::VoiceDone);
                                self.broadcast_status(true);
                            }
                        }
                    }
                    if let Some(deadline) = self.phase_deadline {
                        if Instant::now() >= deadline {
                            if matches!(self.phase.as_str(), "listening" | "thinking") {
                                warn!(
                                    "Wyoming: {} timed out after 20s — resetting to idle",
                                    self.phase
                                );
                                self.phase_deadline = None;
                                self.ptt_active = false;
                                self.slot.set_duck_requested(false);
                                self.phase = "idle".to_string();
                                self.send_led(LedCmd::VoiceDone);
                                self.broadcast_status(true);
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

        // Always restore owned resources for reuse across sessions
        self.cmd_rx = cmd_rx;
        self.mic_rx = mic_rx;

        Ok(())
    }

    // ── Event Handling ──

    async fn handle_event(
        &mut self,
        event: WyomingEvent,
        writer: &mut OwnedWriteHalf,
        ctx: &SubsystemContext,
    ) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        match event.event_type.as_str() {
            "detect" => {
                // HA entered WAKE_WORD_START (listening passively for wake word).
                // Clear any lingering listening/thinking state from a silent pipeline.
                debug!("Wyoming: detect received (waiting for wake word)");
                if !self.tts_active && self.phase != "timer" {
                    self.ptt_active = false;
                    self.error_clear_at = None;
                    self.slot.set_duck_requested(false);
                    if self.phase != "idle" {
                        self.phase = "idle".to_string();
                        self.send_voice_cmd(VoiceCmd::PipelineComplete);
                        self.send_led(LedCmd::VoiceDone);
                        self.broadcast_status(true);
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
                self.slot.set_duck_requested(true);
                self.send_voice_cmd(VoiceCmd::PipelineStarted);
                self.send_voice_led("L_101_c_listening", true, LedAnimation::CortanaListening);
                self.broadcast_status(true);
            }

            "transcribe" => {
                debug!("Wyoming: STT started");
                self.error_clear_at = None;
                self.phase = "listening".to_string();
                self.slot.set_duck_requested(true);
                self.send_voice_led("L_101_c_listening", true, LedAnimation::CortanaListening);
                self.broadcast_status(true);
            }

            "voice-started" => {
                debug!("Wyoming: voice started");
            }

            "voice-stopped" => {
                debug!("Wyoming: voice stopped -> thinking");
                self.phase = "thinking".to_string();
                self.send_voice_led("L_104_c_thinking", true, LedAnimation::CortanaThinking);
                self.broadcast_status(true);
            }

            "transcript" => {
                let text = event
                    .data
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                info!("Wyoming: STT \"{}\"", text);
                self.last_transcript = text.to_string();
                self.broadcast_status(true);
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
                self.stop_timer_chime();
                self.muted = true;
                self.error_clear_at = None;
                self.phase = "speaking".to_string();
                self.start_playback(rate, channels);
                self.send_voice_cmd(VoiceCmd::TtsStarted);
                self.send_voice_led(
                    "L_105_c_cortanaspeaking",
                    true,
                    LedAnimation::CortanaSpeaking { level: 30 },
                );
                self.broadcast_status(true);
            }

            "audio-chunk" => {
                if self.tts_active && !event.payload.is_empty() {
                    self.enqueue_playback(&event.payload);
                }
            }

            "audio-stop" => {
                if !self.tts_active {
                    return Ok(());
                }
                debug!(
                    "Wyoming: TTS stream EOF (queued={} samples, slot={} samples)",
                    self.tts_queue.len(),
                    self.slot.available()
                );
                // Pad to a full 512-sample mixer period so the final <5ms tail plays cleanly.
                let total = self.tts_queue.len() + self.slot.available();
                let rem = total % 512;
                if rem != 0 {
                    let pad = 512 - rem;
                    self.tts_queue.extend(std::iter::repeat_n(0i32, pad));
                }
                self.tts_eof = true;
                if self.tts_queue.is_empty() && self.slot.available() < 512 {
                    self.finish_tts(writer).await;
                }
            }

            "timer-started" | "timer-updated" => {
                debug!("Wyoming: {}", event.event_type);
            }

            "timer-finished" => {
                info!("Wyoming: timer finished — starting audible chime");
                self.phase = "timer".to_string();
                self.start_timer_chime();
                self.send_voice_led("L_112_c_timer", true, LedAnimation::CortanaError);
                self.broadcast_status(true);
            }

            "timer-cancelled" => {
                debug!("Wyoming: timer cancelled");
                self.stop_timer_chime();
                if self.phase == "timer" {
                    self.phase = "idle".to_string();
                    self.send_led(LedCmd::VoiceDone);
                    self.broadcast_status(true);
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
                // Multi-turn follow-up (`continue_conversation` / `assist_satellite.ask_question`):
                // Home Assistant sends `run-pipeline` with `start_stage: "asr"` right after
                // `played` to listen for the user's reply without requiring a wake word.
                if start == "asr" {
                    self.stop_timer_chime();
                    self.muted = false;
                    self.streaming = true;
                    // Re-arm hands-free wake-word pipeline after this follow-up turn ends
                    // unless HA explicitly requested `restart_on_end: true`.
                    self.ptt_active = !restart_on_end;
                    self.error_clear_at = None;
                    self.phase = "listening".to_string();
                    self.phase_deadline = Some(Instant::now() + Duration::from_secs(20));
                    self.slot.set_duck_requested(true);
                    self.send_voice_cmd(VoiceCmd::PipelineStarted);
                    self.send_voice_led("L_101_c_listening", true, LedAnimation::CortanaListening);
                    self.broadcast_status(true);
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
                self.slot.set_duck_requested(false);
                self.phase = "error".to_string();
                self.error_clear_at = Some(Instant::now() + Duration::from_millis(1800));
                self.send_voice_cmd(VoiceCmd::Abort);
                self.send_voice_led("L_108_c_error", false, LedAnimation::CortanaError);
                self.broadcast_status(true);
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

    fn start_playback(&mut self, rate: u32, channels: u16) {
        self.tts_rate = rate.max(8000);
        self.tts_channels = channels.max(1);
        self.tts_queue.clear();
        self.tts_active = true;
        self.tts_eof = false;
        self.slot.clear();
        self.slot.set_duck_requested(true);
        self.slot.set_active(true);
        debug!(
            "Wyoming: playback started ({}Hz {}ch -> {}Hz stereo via MixerSlot)",
            self.tts_rate, self.tts_channels, MIXER_RATE
        );
    }

    fn enqueue_playback(&mut self, data: &[u8]) {
        let stereo = decode_tts_to_mixer_stereo(data, self.tts_rate, self.tts_channels);
        self.tts_queue.extend(stereo);
        self.pump_tts();
    }

    /// Move queued TTS samples into `MixerSlot` without overflowing, and update
    /// the live Cortana speaking LED envelope from the chunk currently entering playback.
    fn pump_tts(&mut self) {
        if self.tts_queue.is_empty() {
            if self.led_style != "stock" {
                // Keep a soft idle glow while the last buffered tail drains out
                let tail_level = if self.slot.available() > 0 { 22 } else { 0 };
                self.send_led(LedCmd::UpdateSpeakingLevel(tail_level));
            }
            return;
        }

        // Keep ~150 ms (~14400 stereo samples) buffered in MixerSlot so playback is
        // glitch-free while the Cortana speaking LED tracks the speech envelope closely.
        const TARGET_SLOT_SAMPLES: usize = 14_400;
        let cur_avail = self.slot.available();
        if cur_avail >= TARGET_SLOT_SAMPLES {
            return;
        }

        let want = (TARGET_SLOT_SAMPLES - cur_avail).min(self.tts_queue.len());
        let mut batch = Vec::with_capacity(want);
        for _ in 0..want {
            if let Some(s) = self.tts_queue.pop_front() {
                batch.push(s);
            }
        }

        if !batch.is_empty() {
            if self.led_style != "stock" {
                let level = pcm_i32_speech_level(&batch);
                self.send_led(LedCmd::UpdateSpeakingLevel(level));
            }
            let written = self.slot.push(&batch);
            if written < batch.len() {
                // Put unwritten tail back at the front so nothing is dropped
                for &s in batch[written..].iter().rev() {
                    self.tts_queue.push_front(s);
                }
            }
        }
    }

    /// Called only after the final TTS sample has finished draining out of `MixerSlot`.
    async fn finish_tts(&mut self, writer: &mut OwnedWriteHalf) {
        info!("Wyoming: TTS/announce playback complete");
        self.tts_active = false;
        self.tts_eof = false;
        self.tts_queue.clear();
        self.slot.set_active(false);
        self.slot.set_duck_requested(false);
        self.muted = false;
        self.phase = "idle".to_string();

        self.send_voice_cmd(VoiceCmd::TtsDone);
        write_event(writer, &WyomingEvent::new("played", json!({})))
            .await
            .ok();
        self.send_led(LedCmd::VoiceDone);
        self.broadcast_status(true);

        // If this was a one-shot PTT pipeline, immediately re-arm hands-free wake word
        if self.ptt_active {
            self.ptt_active = false;
            let _ = self.start_wake_pipeline(writer).await;
        }
    }

    // ── Cleanup ──

    fn cleanup(&mut self) {
        self.streaming = false;
        self.tts_active = false;
        self.tts_eof = false;
        self.tts_queue.clear();
        self.slot.set_active(false);
        self.slot.set_duck_requested(false);
        self.muted = false;
        self.ptt_active = false;
        self.phase = "idle".to_string();
        self.send_voice_cmd(VoiceCmd::PipelineComplete);
        self.send_led(LedCmd::VoiceDone);
        self.broadcast_status(false);
    }
}

/// Synthesize one 1.5-second stereo 48 kHz S32_LE timer chime cycle:
/// three warm ascending notes (C5 → E5 → G5, 120 ms each with smooth attack,
/// exponential decay, and a soft second harmonic) followed by 1.14 s of silence.
#[cfg(target_os = "linux")]
fn generate_timer_chime_cycle() -> Vec<i32> {
    const RATE: usize = MIXER_RATE as usize;
    const CYCLE_FRAMES: usize = RATE * 3 / 2; // 1.5 s = 72,000 stereo frames
    const NOTE_FRAMES: usize = RATE * 12 / 100; // 120 ms = 5,760 frames per note
    const ATTACK_FRAMES: usize = RATE * 6 / 1000; // 6 ms linear fade-in
    const NOTES_HZ: [f64; 3] = [523.25, 659.25, 783.99]; // C5, E5, G5
                                                         // Comfortable ~35% full-scale S32_LE amplitude (matches S16 << 16 mixer scale)
    const AMP: f64 = 0.35 * 32767.0 * 65536.0;

    let mut out = vec![0i32; CYCLE_FRAMES * 2];
    for (idx, &freq) in NOTES_HZ.iter().enumerate() {
        let start = idx * NOTE_FRAMES;
        for i in 0..NOTE_FRAMES {
            let t = i as f64 / RATE as f64;
            let attack = if i < ATTACK_FRAMES {
                i as f64 / ATTACK_FRAMES as f64
            } else {
                1.0
            };
            let decay = (-t * 14.0).exp();
            let wave = (2.0 * std::f64::consts::PI * freq * t).sin()
                + 0.20 * (2.0 * std::f64::consts::PI * freq * 2.0 * t).sin();
            let sample = (wave * (1.0 / 1.2) * attack * decay * AMP) as i32;
            let pos = (start + i) * 2;
            out[pos] = sample;
            out[pos + 1] = sample;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_vad_silences_quiet_audio_and_flushes_preroll_on_speech() {
        let mut vad = LocalVad::new();
        // Feed 3 quiet chunks (20 ms each = 320 samples) -> should buffer in pre-roll, emit nothing.
        let quiet = vec![40i16; 320];
        assert!(vad.process(&quiet).is_empty());
        assert!(vad.process(&quiet).is_empty());
        assert!(vad.process(&quiet).is_empty());

        // Loud speech chunk -> should flush the 3 pre-roll chunks + current chunk (4 total).
        let loud = vec![6000i16; 320];
        let emitted = vad.process(&loud);
        assert_eq!(emitted.len(), 4);

        // Next quiet chunk during hangover still streams.
        assert_eq!(vad.process(&quiet).len(), 1);
    }

    #[test]
    fn pcm_speech_level_tracks_amplitude() {
        let silence = vec![0i32; 512];
        assert_eq!(pcm_i32_speech_level(&silence), 0);

        let soft: Vec<i32> = vec![(1200i32) << 16; 512];
        let loud: Vec<i32> = vec![(16000i32) << 16; 512];
        let soft_lvl = pcm_i32_speech_level(&soft);
        let loud_lvl = pcm_i32_speech_level(&loud);
        assert!(soft_lvl > 10 && soft_lvl < loud_lvl);
        assert!((90..=100).contains(&loud_lvl));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn decode_tts_handles_mono_and_stereo() {
        // 4 mono samples at 24 kHz -> ~8 stereo samples at 48 kHz = 16 i32 values.
        let mut mono_bytes = Vec::new();
        for s in [1000i16, 2000, 3000, 4000] {
            mono_bytes.extend_from_slice(&s.to_le_bytes());
        }
        let out_mono = decode_tts_to_mixer_stereo(&mono_bytes, 24000, 1);
        assert!(!out_mono.is_empty());
        assert_eq!(out_mono.len() % 2, 0);
        // L and R channels match for mono input
        assert_eq!(out_mono[0], out_mono[1]);

        // Stereo input preserves distinct L/R channels
        let mut stereo_bytes = Vec::new();
        for (l, r) in [(1000i16, -1000i16), (2000, -2000)] {
            stereo_bytes.extend_from_slice(&l.to_le_bytes());
            stereo_bytes.extend_from_slice(&r.to_le_bytes());
        }
        let out_stereo = decode_tts_to_mixer_stereo(&stereo_bytes, 48000, 2);
        assert_eq!(out_stereo.len(), 4);
        assert_eq!(out_stereo[0], 1000 << 16);
        assert_eq!(out_stereo[1], (-1000) << 16);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn generate_timer_chime_cycle_produces_expected_stereo_length_and_signal() {
        let cycle = generate_timer_chime_cycle();
        // 1.5 s at 48 kHz stereo = 144,000 i32 samples
        assert_eq!(cycle.len(), 48000 * 3);
        // Active note region (first 360 ms) has non-zero L/R-matched signal
        let peak = cycle[..48000 * 36 / 100 * 2]
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 100_000_000, "chime should be clearly audible");
        assert_eq!(cycle[200], cycle[201]);
        // Trailing silence region is zeroed
        assert!(cycle[48000 * 2..].iter().all(|&s| s == 0));
    }
}
