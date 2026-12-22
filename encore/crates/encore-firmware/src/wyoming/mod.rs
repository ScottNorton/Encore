//! Wyoming voice satellite subsystem.
//!
//! TCP server on port 10700. Home Assistant connects and routes
//! audio through its voice pipeline (openwakeword -> whisper ->
//! LLM -> piper). Mic audio comes from the native ALSA capture
//! pipeline (16kHz mono S16) and is streamed as `audio-chunk` events.
//! TTS responses play via MixerSlot.
//!
//! The port is open only while voice is on and a Home Assistant address is set,
//! and only that address may connect. See [`publish_access`].

pub mod protocol;

#[cfg(target_os = "linux")]
use crate::audio::capture::CaptureConsumer;
#[cfg(target_os = "linux")]
use crate::audio::mixer::MixerSlot;
#[cfg(target_os = "linux")]
use crate::audio::resample::resample_linear;
#[cfg(target_os = "linux")]
use crate::subsystem::{Subsystem, SubsystemContext};
#[cfg(target_os = "linux")]
use crate::wakeword::VoiceCmd;
#[cfg(target_os = "linux")]
use anyhow::{Context, Result};
#[cfg(target_os = "linux")]
use encore_common::protocol::SubsystemState;
#[cfg(target_os = "linux")]
use protocol::{read_event, tts_rate, write_event, WyomingEvent};
#[cfg(target_os = "linux")]
use serde_json::json;
#[cfg(target_os = "linux")]
use std::net::{IpAddr, Ipv4Addr};
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};
#[cfg(target_os = "linux")]
use tokio::io::BufReader;
#[cfg(target_os = "linux")]
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
#[cfg(target_os = "linux")]
use tokio::sync::watch;
#[cfg(target_os = "linux")]
use tracing::{debug, info, warn};

#[cfg(target_os = "linux")]
const DEFAULT_PORT: u16 = 10700;
#[cfg(target_os = "linux")]
const DEFAULT_NAME: &str = "Invoke";

// Mic capture settings (from capture pipeline — 16kHz mono S16)
#[cfg(target_os = "linux")]
const MIC_RATE: u32 = 16000;
#[cfg(target_os = "linux")]
const MIC_WIDTH: u16 = 2; // S16_LE
#[cfg(target_os = "linux")]
const MIC_CHANNELS: u16 = 1;

// Mixer output rate (must match audio subsystem)
#[cfg(target_os = "linux")]
const MIXER_RATE: u32 = 48000;

/// How long a client has to finish the handshake. Home Assistant sends
/// `run-satellite` as soon as it connects, and gives up on `describe` after 5s.
#[cfg(target_os = "linux")]
const HANDSHAKE_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(10)
};

/// Least time between log lines about refused connections.
#[cfg(target_os = "linux")]
const REFUSED_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Tell the subsystem who may connect, after `[wyoming]` settings are saved.
/// `None` closes the port. Saving without changing the answer does nothing, so
/// it doesn't interrupt a voice session.
#[cfg(target_os = "linux")]
pub fn publish_access(
    tx: &watch::Sender<Option<Ipv4Addr>>,
    config: &encore_common::config::WyomingConfig,
) {
    let access = config.allowed_client();
    tx.send_if_modified(|current| std::mem::replace(current, access) != access);
}

/// When someone last talked to the assistant on this speaker.
static LAST_USE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

fn note_use() {
    *LAST_USE.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
}

/// Whether someone talked to the assistant on this speaker within the last `time`.
pub fn was_used_within(time: std::time::Duration) -> bool {
    let last = LAST_USE.lock().unwrap_or_else(|e| e.into_inner());
    last.is_some_and(|at| at.elapsed() < time)
}

/// Wyoming voice satellite subsystem.
#[cfg(target_os = "linux")]
pub struct WyomingSubsystem {
    port: u16,
    name: String,
    /// The one address that may connect, or `None` to keep the port closed.
    access_rx: watch::Receiver<Option<Ipv4Addr>>,
    slot: Arc<MixerSlot>,
    /// Lent to each session, so ending one abruptly can't lose the mic.
    mic_rx: CaptureConsumer,
    voice_cmd_tx: Option<tokio::sync::mpsc::Sender<VoiceCmd>>,
    led_tx: Option<tokio::sync::mpsc::Sender<crate::led::LedCmd>>,
    trigger_rx: Option<tokio::sync::mpsc::Receiver<()>>,
    suspend_rx: Option<tokio::sync::watch::Receiver<bool>>,
}

#[cfg(target_os = "linux")]
impl WyomingSubsystem {
    pub fn new(
        access_rx: watch::Receiver<Option<Ipv4Addr>>,
        slot: Arc<MixerSlot>,
        mic_rx: CaptureConsumer,
        voice_cmd_tx: Option<tokio::sync::mpsc::Sender<VoiceCmd>>,
        port: Option<u16>,
        name: Option<String>,
        led_tx: Option<tokio::sync::mpsc::Sender<crate::led::LedCmd>>,
        trigger_rx: Option<tokio::sync::mpsc::Receiver<()>>,
    ) -> Self {
        Self {
            port: port.unwrap_or(DEFAULT_PORT),
            name: name.unwrap_or_else(|| DEFAULT_NAME.to_string()),
            access_rx,
            slot,
            mic_rx,
            voice_cmd_tx,
            led_tx,
            trigger_rx,
            suspend_rx: None,
        }
    }

    /// Set the suspend channel for group sync (follower mode pauses Wyoming).
    pub fn set_suspend_rx(&mut self, rx: tokio::sync::watch::Receiver<bool>) {
        self.suspend_rx = Some(rx);
    }

    /// Open the voice port. Dropping the listener closes it.
    fn listen(&self) -> Result<tokio::net::TcpListener> {
        let socket = tokio::net::TcpSocket::new_v4().context("create Wyoming socket")?;
        socket.set_reuseaddr(true).ok();
        socket
            .bind(std::net::SocketAddr::from(([0, 0, 0, 0], self.port)))
            .context("bind Wyoming TCP")?;
        socket.listen(128).context("listen Wyoming TCP")
    }
}

/// Enable TCP keepalive on an accepted satellite connection so a silently dead
/// peer (half-open: the HA host vanished with no FIN/RST — e.g. the satellite's
/// link flips from USB-RNDIS to Wi-Fi) is detected by the kernel within ~35s.
/// Without this the single-session accept loop blocks forever in `read_event` on
/// the dead socket and never accepts HA's reconnect — the socket sits LISTEN with
/// a stuck backlog while HA retries every 10s in vain.
#[cfg(target_os = "linux")]
fn set_tcp_keepalive(stream: &tokio::net::TcpStream) {
    use std::os::unix::io::AsRawFd;
    let fd = stream.as_raw_fd();
    let on: libc::c_int = 1;
    let idle: libc::c_int = 20; // begin probing after 20s idle
    let intvl: libc::c_int = 5; // probe every 5s
    let cnt: libc::c_int = 3; // drop after 3 missed probes (~35s total)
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
        let has_suspend = self.suspend_rx.is_some();
        let (_suspend_dummy_tx, suspend_dummy_rx) = tokio::sync::watch::channel(false);
        let mut suspend_rx = self.suspend_rx.take().unwrap_or(suspend_dummy_rx);
        let mut suspended = false;
        let mut refused_logged: Option<Instant> = None;

        // The open port and who may use it. `None` while voice is closed.
        let mut open: Option<(tokio::net::TcpListener, Ipv4Addr)> = None;
        self.access_rx.mark_changed();

        loop {
            tokio::select! {
                biased;
                _ = ctx.shutdown.recv() => {
                    info!("Wyoming: shutdown");
                    break;
                }
                Ok(()) = self.access_rx.changed() => {
                    // Close the old port before opening the new one.
                    drop(open.take());
                    let access = *self.access_rx.borrow_and_update();
                    match access {
                        Some(allowed) => {
                            open = Some((self.listen()?, allowed));
                            ctx.health.set_state(SubsystemState::Running);
                            info!("Wyoming: port {} open to {}", self.port, allowed);
                        }
                        None => {
                            ctx.health.set_state(SubsystemState::Stopped);
                            info!(
                                "Wyoming: port closed (voice is off, or has no valid Home Assistant IP address)"
                            );
                        }
                    }
                }
                Ok(()) = suspend_rx.changed(), if has_suspend => {
                    let suspend = *suspend_rx.borrow_and_update();
                    if suspend && !suspended {
                        info!("Wyoming: suspended by group (follower mode)");
                        suspended = true;
                        self.slot.set_active(false);
                    } else if !suspend && suspended {
                        info!("Wyoming: resumed by group");
                        suspended = false;
                        // No set_active(true): the voice slot is session-scoped
                        // (activated with TTS data per session), unlike the
                        // persistent BT/Spotify stream slots.
                    }
                }
                (accept, allowed) = async {
                    match &open {
                        Some((listener, allowed)) => (listener.accept().await, *allowed),
                        None => std::future::pending().await,
                    }
                }, if !suspended => {
                    match accept {
                        Ok((_, addr)) if addr.ip() != IpAddr::V4(allowed) => {
                            if refused_logged.is_none_or(|t| t.elapsed() >= REFUSED_LOG_INTERVAL) {
                                refused_logged = Some(Instant::now());
                                warn!(
                                    "Wyoming: refused {}, only {} may connect",
                                    addr.ip(),
                                    allowed
                                );
                            }
                        }
                        Ok((stream, addr)) => {
                            info!("Wyoming: client connected from {}", addr);
                            // Detect a half-open HA connection in ~35s instead of never.
                            set_tcp_keepalive(&stream);
                            let (read_half, write_half) = stream.into_split();
                            let mut reader = BufReader::new(read_half);

                            let mut session = Session::new(
                                &self.name, self.slot.clone(),
                                self.voice_cmd_tx.clone(), self.led_tx.clone(),
                            );
                            tokio::select! {
                                biased;
                                // Voice was switched off or its address changed: hang
                                // up now. The outer loop then applies the new setting.
                                Ok(()) = self.access_rx.changed() => {
                                    info!("Wyoming: voice settings changed, ending session");
                                    self.access_rx.mark_changed();
                                }
                                result = session.run(
                                    &mut reader, write_half,
                                    &mut self.mic_rx, &mut self.trigger_rx, &ctx,
                                ) => match result {
                                    Ok(()) => info!("Wyoming: session ended normally"),
                                    Err(e) => warn!("Wyoming: session error: {:#}", e),
                                }
                            }
                            if session.streaming {
                                session.cleanup();
                            }
                            ctx.health.inc_msg();
                        }
                        Err(e) => {
                            warn!("Wyoming: accept error: {}", e);
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

/// A single HA client session through the full voice cycle.
///
/// Lifecycle:
///   1. Handshake: describe -> info, wait for run-satellite
///   2. Streaming: mic audio -> HA, HA events <- handled
///   3. Cleanup: stop playback
#[cfg(target_os = "linux")]
struct Session {
    name: String,
    slot: Arc<MixerSlot>,
    voice_cmd_tx: Option<tokio::sync::mpsc::Sender<VoiceCmd>>,
    led_tx: Option<tokio::sync::mpsc::Sender<crate::led::LedCmd>>,
    tts_rate: u32,
    muted: bool,
    streaming: bool,
}

#[cfg(target_os = "linux")]
impl Session {
    fn new(
        name: &str,
        slot: Arc<MixerSlot>,
        voice_cmd_tx: Option<tokio::sync::mpsc::Sender<VoiceCmd>>,
        led_tx: Option<tokio::sync::mpsc::Sender<crate::led::LedCmd>>,
    ) -> Self {
        Self {
            name: name.to_string(),
            slot,
            voice_cmd_tx,
            led_tx,
            tts_rate: 22050,
            muted: false,
            streaming: false,
        }
    }

    fn send_led(&self, cmd: crate::led::LedCmd) {
        if let Some(ref tx) = self.led_tx {
            let _ = tx.try_send(cmd);
        }
    }

    async fn run(
        &mut self,
        reader: &mut BufReader<OwnedReadHalf>,
        mut writer: OwnedWriteHalf,
        mic_rx: &mut CaptureConsumer,
        trigger_rx: &mut Option<tokio::sync::mpsc::Receiver<()>>,
        ctx: &SubsystemContext,
    ) -> Result<()> {
        // Phase 1: Handshake
        let handshake = self.handshake(reader, &mut writer);
        if !tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
            .await
            .context("handshake timed out")??
        {
            return Ok(());
        }

        // Phase 2: Streaming loop
        let result = self
            .streaming_loop(reader, &mut writer, mic_rx, trigger_rx, ctx)
            .await;

        // Phase 3: Cleanup — always runs, even if the streaming loop errored, so the
        // mixer slot / LED / voice-cmd state never leaks into the next session.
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
    /// Empty wake/asr/tts lists tell HA to use its own pipeline
    /// services for all processing including wake word detection.
    async fn send_info(&self, writer: &mut OwnedWriteHalf) -> Result<()> {
        let info = WyomingEvent::new(
            "info",
            json!({
                "satellite": {
                    "name": self.name,
                    // HA's wyoming `Satellite` dataclass requires these (verified via
                    // Info.from_event introspection + a parse test): without
                    // attribution/installed, Info.from_event raises and the integration
                    // setup fails ("missing required arguments 'attribution' and 'installed'").
                    "attribution": { "name": "Encore", "url": "https://github.com/ScottNorton/Encore" },
                    "installed": true,
                    "description": null,
                    "version": null,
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

    /// Send a VoiceCmd to the voice session (if connected).
    fn send_voice_cmd(&self, cmd: VoiceCmd) {
        if let Some(ref tx) = self.voice_cmd_tx {
            let _ = tx.try_send(cmd);
        }
    }

    // ── Streaming ──

    async fn streaming_loop(
        &mut self,
        reader: &mut BufReader<OwnedReadHalf>,
        writer: &mut OwnedWriteHalf,
        mic_rx: &mut CaptureConsumer,
        trigger_rx: &mut Option<tokio::sync::mpsc::Receiver<()>>,
        ctx: &SubsystemContext,
    ) -> Result<()> {
        self.streaming = true;

        info!("Wyoming: streaming started (capture pipeline)");

        // The queue filled up while nobody was connected. Send live audio only.
        while mic_rx.rx.try_recv().is_ok() {}

        while self.streaming {
            tokio::select! {
                mic_data = mic_rx.rx.recv() => {
                    match mic_data {
                        Some(samples) if !self.muted => {
                            // Convert i16 samples to raw bytes for Wyoming audio-chunk
                            let bytes: Vec<u8> = samples.iter()
                                .flat_map(|s| s.to_le_bytes())
                                .collect();
                            let event = WyomingEvent::with_payload(
                                "audio-chunk",
                                json!({
                                    "rate": MIC_RATE,
                                    "width": MIC_WIDTH,
                                    "channels": MIC_CHANNELS,
                                }),
                                bytes,
                            );
                            if write_event(writer, &event).await.is_err() {
                                warn!("Wyoming: write failed, disconnecting");
                                break;
                            }
                        }
                        Some(_) => {} // muted, discard
                        None => {
                            warn!("Wyoming: mic capture channel closed");
                            break;
                        }
                    }
                }
                event = read_event(reader) => {
                    match event {
                        Ok(Some(ev)) => {
                            if let Err(e) = self.handle_event(ev, writer, ctx).await {
                                warn!("Wyoming: handle_event error: {}, disconnecting", e);
                                break;
                            }
                        }
                        Ok(None) => {
                            info!("Wyoming: client disconnected");
                            break;
                        }
                        Err(e) => {
                            warn!("Wyoming: read error: {}", e);
                            break;
                        }
                    }
                }
                trigger = async {
                    if let Some(rx) = trigger_rx {
                        rx.recv().await
                    } else {
                        std::future::pending().await
                    }
                } => {
                    if trigger.is_some() {
                        info!("Wyoming: PTT trigger received, sending run-pipeline");
                        let pipeline = WyomingEvent::new("run-pipeline", json!({
                            "start_stage": "wake",
                            "end_stage": "tts",
                        }));
                        write_event(writer, &pipeline).await.ok();
                    }
                }
            }
        }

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

        if matches!(
            event.event_type.as_str(),
            "detection" | "voice-started" | "voice-stopped" | "transcript" | "audio-start"
        ) {
            note_use();
        }
        match event.event_type.as_str() {
            "detection" => {
                let name = event
                    .data
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                info!("Wyoming: wake word '{}' detected", name);
                ctx.health.beat(now);
                ctx.health.inc_msg();
                self.send_voice_cmd(VoiceCmd::PipelineStarted);
                self.send_led(crate::led::LedCmd::PlayBin {
                    name: "L_101_c_listening".into(),
                    repeat: true,
                });
            }

            "voice-started" => {
                debug!("Wyoming: voice started");
            }

            "voice-stopped" => {
                debug!("Wyoming: voice stopped");
                self.send_led(crate::led::LedCmd::PlayBin {
                    name: "L_104_c_thinking".into(),
                    repeat: true,
                });
            }

            "transcript" => {
                let text = event
                    .data
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                info!("Wyoming: STT \"{}\"", text);
            }

            "audio-start" => {
                let rate = tts_rate(&event.data)?;
                info!("Wyoming: TTS start {}Hz", rate);
                self.muted = true;
                self.start_playback(rate);
                self.send_voice_cmd(VoiceCmd::TtsStarted);
                self.send_led(crate::led::LedCmd::PlayBin {
                    name: "L_105_c_cortanaspeaking".into(),
                    repeat: true,
                });
            }

            "audio-chunk" => {
                if !event.payload.is_empty() {
                    self.write_playback(&event.payload);
                }
            }

            "audio-stop" => {
                info!("Wyoming: TTS done");
                self.stop_playback();
                self.muted = false;
                self.send_voice_cmd(VoiceCmd::TtsDone);
                write_event(writer, &WyomingEvent::new("played", json!({})))
                    .await
                    .ok();
                self.send_led(crate::led::LedCmd::Animate(
                    encore_common::protocol::LedAnimation::Off,
                ));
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
                debug!("Wyoming: pipeline {} -> {}", start, end);
            }

            "ping" => {
                write_event(writer, &WyomingEvent::new("pong", event.data)).await?;
            }

            "pause-satellite" => {
                info!("Wyoming: paused");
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
                self.send_voice_cmd(VoiceCmd::Abort);
                // Play the dedicated error animation once (stock state "voice:error"),
                // then playback ends and the ring falls back to the idle animation.
                self.send_led(crate::led::LedCmd::PlayBin {
                    name: "L_108_c_error".into(),
                    repeat: false,
                });
            }

            other => {
                debug!("Wyoming: event {}", other);
            }
        }

        Ok(())
    }

    // ── TTS Playback via MixerSlot ──

    /// Prepare MixerSlot for TTS output.
    fn start_playback(&mut self, rate: u32) {
        self.tts_rate = rate;
        self.slot.clear();
        self.slot.set_active(true);
        debug!(
            "Wyoming: playback started ({}Hz → {}Hz via MixerSlot)",
            rate, MIXER_RATE
        );
    }

    /// Write TTS PCM data to MixerSlot. Mono S16_LE input is resampled to
    /// 48kHz and interleaved to stereo.
    fn write_playback(&self, data: &[u8]) {
        // Parse raw bytes as mono S16_LE samples
        let mono: Vec<i16> = data
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();

        // Resample to mixer rate
        let resampled = resample_linear(&mono, self.tts_rate, MIXER_RATE);

        // Mono → stereo interleave, upscale i16 → i32 for 32-bit pipeline
        let mut stereo: Vec<i32> = Vec::with_capacity(resampled.len() * 2);
        for &s in &resampled {
            let s32 = (s as i32) << 16;
            stereo.push(s32);
            stereo.push(s32);
        }

        let written = self.slot.push(&stereo);
        if written < stereo.len() {
            debug!(
                "Wyoming: ring full, dropped {} samples",
                stereo.len() - written
            );
        }
    }

    /// Stop TTS playback.
    fn stop_playback(&self) {
        self.slot.set_active(false);
    }

    // ── Cleanup ──

    fn cleanup(&mut self) {
        self.streaming = false;
        self.stop_playback();
        self.send_voice_cmd(VoiceCmd::PipelineComplete);
        self.send_led(crate::led::LedCmd::Animate(
            encore_common::protocol::LedAnimation::Off,
        ));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::audio::capture::{CaptureChannel, CaptureConsumer};
    use crate::subsystem::SubsystemHealth;
    use tokio::net::TcpStream;
    use tokio::sync::{broadcast, mpsc};
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(5);
    const LOCALHOST: Ipv4Addr = Ipv4Addr::LOCALHOST;

    struct Speaker {
        port: u16,
        access: watch::Sender<Option<Ipv4Addr>>,
        mic: mpsc::Sender<Vec<i16>>,
        health: Arc<SubsystemHealth>,
        _shutdown: broadcast::Sender<()>,
    }

    fn start(access: Option<Ipv4Addr>) -> Speaker {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);

        let (access_tx, access_rx) = watch::channel(access);
        let (mic, rx) = mpsc::channel(8);
        let mic_rx = CaptureConsumer {
            rx,
            channel: CaptureChannel::Left,
        };
        let mut subsystem = WyomingSubsystem::new(
            access_rx,
            MixerSlot::new(),
            mic_rx,
            None,
            Some(port),
            None,
            None,
            None,
        );
        let (shutdown, shutdown_rx) = broadcast::channel(1);
        let health = Arc::new(SubsystemHealth::new());
        let ctx = SubsystemContext {
            name: "wyoming",
            shutdown: shutdown_rx,
            health: health.clone(),
        };
        tokio::spawn(async move { subsystem.run(ctx).await });
        Speaker {
            port,
            access: access_tx,
            mic,
            health,
            _shutdown: shutdown,
        }
    }

    impl Speaker {
        async fn wait_for(&self, state: SubsystemState) {
            timeout(WAIT, async {
                while self.health.state.load(std::sync::atomic::Ordering::Relaxed) != state as u8 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("state was not reached");
        }

        async fn connect(&self) -> std::io::Result<Client> {
            let stream = TcpStream::connect((LOCALHOST, self.port)).await?;
            let (read, write) = stream.into_split();
            Ok(Client {
                read: BufReader::new(read),
                write,
            })
        }
    }

    struct Client {
        read: BufReader<OwnedReadHalf>,
        write: OwnedWriteHalf,
    }

    impl Client {
        async fn send(&mut self, event_type: &str, data: serde_json::Value) {
            let event = WyomingEvent::new(event_type, data);
            write_event(&mut self.write, &event).await.unwrap();
        }

        /// The next event, or `None` once the speaker has hung up.
        async fn next(&mut self) -> Option<WyomingEvent> {
            timeout(WAIT, read_event(&mut self.read))
                .await
                .expect("the speaker neither answered nor hung up")
                .unwrap_or(None)
        }

        /// Start streaming. The answer to `ping` shows that it has begun.
        async fn run_satellite(&mut self) {
            self.send("run-satellite", json!({})).await;
            self.send("ping", json!({})).await;
            assert_eq!(self.next().await.unwrap().event_type, "pong");
        }
    }

    #[tokio::test]
    async fn port_follows_the_voice_setting() {
        let speaker = start(None);
        speaker.wait_for(SubsystemState::Stopped).await;
        assert!(speaker.connect().await.is_err());

        speaker.access.send_replace(Some(LOCALHOST));
        speaker.wait_for(SubsystemState::Running).await;
        let mut client = speaker.connect().await.unwrap();
        client.send("describe", json!({})).await;
        assert_eq!(client.next().await.unwrap().event_type, "info");
        // Streaming has no time limit, so only the setting can end it below.
        client.run_satellite().await;

        // Switching voice off also ends the open connection.
        speaker.access.send_replace(None);
        assert!(client.next().await.is_none());
        speaker.wait_for(SubsystemState::Stopped).await;
        assert!(speaker.connect().await.is_err());
    }

    #[tokio::test]
    async fn other_addresses_are_refused() {
        let speaker = start(Some(Ipv4Addr::new(192, 168, 1, 10)));
        speaker.wait_for(SubsystemState::Running).await;
        let mut client = speaker.connect().await.unwrap();
        // The allowed address would get an answer to this.
        let describe = WyomingEvent::new("describe", json!({}));
        write_event(&mut client.write, &describe).await.ok();
        assert!(client.next().await.is_none());
    }

    #[tokio::test]
    async fn mic_reaches_the_allowed_address_and_survives_an_ended_session() {
        let speaker = start(Some(LOCALHOST));
        speaker.wait_for(SubsystemState::Running).await;

        for round in 1..=2i16 {
            // Recorded before anyone connected, so it must not be sent.
            speaker.mic.send(vec![-1; 4]).await.unwrap();
            let mut client = speaker.connect().await.unwrap();
            client.run_satellite().await;
            speaker.mic.send(vec![round; 4]).await.unwrap();
            let chunk = client.next().await.unwrap();
            assert_eq!(chunk.event_type, "audio-chunk");
            assert_eq!(chunk.payload, round.to_le_bytes().repeat(4));

            speaker.access.send_replace(None);
            assert!(client.next().await.is_none());
            speaker.wait_for(SubsystemState::Stopped).await;
            speaker.access.send_replace(Some(LOCALHOST));
            speaker.wait_for(SubsystemState::Running).await;
        }
    }

    #[tokio::test]
    async fn unfinished_handshake_times_out() {
        let speaker = start(Some(LOCALHOST));
        speaker.wait_for(SubsystemState::Running).await;
        let mut silent = speaker.connect().await.unwrap();
        assert!(silent.next().await.is_none());
        // The next client is served as usual.
        speaker.connect().await.unwrap().run_satellite().await;
    }

    #[tokio::test]
    async fn unsupported_sample_rate_ends_the_session() {
        let speaker = start(Some(LOCALHOST));
        speaker.wait_for(SubsystemState::Running).await;
        let mut client = speaker.connect().await.unwrap();
        client.run_satellite().await;
        client.send("audio-start", json!({ "rate": 1 })).await;
        assert!(client.next().await.is_none());
    }

    #[test]
    fn saving_unchanged_settings_does_not_interrupt_voice() {
        let mut config = encore_common::config::WyomingConfig {
            enabled: true,
            allowed_ip: Some("192.168.1.10".into()),
            ..Default::default()
        };
        let (tx, mut rx) = watch::channel(config.allowed_client());
        publish_access(&tx, &config);
        assert!(!rx.has_changed().unwrap());

        config.enabled = false;
        publish_access(&tx, &config);
        assert!(rx.has_changed().unwrap());
        assert_eq!(*rx.borrow_and_update(), None);
    }
}
