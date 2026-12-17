//! LED ring controller subsystem.
//!
//! Receives LedAnimation commands, runs animation state machine at ~30fps,
//! and writes 39-byte frames to the MCU via I2C.

use crate::audio::subsystem::AudioCmd;
use crate::mcu::{Mcu, McuEvent, LED_COUNT, LED_FRAME_SIZE};
use crate::subsystem::{Subsystem, SubsystemContext};
use anyhow::Result;
use encore_common::protocol::{LedAnimation, ServerMsg, SubsystemState};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc};
use tokio::time::{interval, Duration};
use tracing::{debug, info};

/// Commands sent to the LED subsystem from the routing task.
pub enum LedCmd {
    /// Set a new persistent animation.
    Animate(LedAnimation),
    /// Set master volume (triggers VolumeArc overlay + forwards to audio).
    SetVolume(u8),
    /// Play a stock .bin animation file by name.
    PlayBin { name: String, repeat: bool },
    /// Play a stock .bin animation if `name` is non-empty and present in
    /// `/usr/share/lights/`, otherwise play `fallback` programmatically.
    /// Always broadcasts `fallback` to the WebUI so the live ring preview stays synced.
    PlayBinOrFallback {
        name: String,
        repeat: bool,
        fallback: LedAnimation,
    },
    /// Update the speech envelope level (0..=100) while `CortanaSpeaking` is active,
    /// without resetting frame phase or spamming logs.
    UpdateSpeakingLevel(u8),
    /// Track hardware/dashboard mic-mute state so the red mic-off indicator
    /// is preserved after voice interactions finish.
    SetMicMuted(bool),
    /// End a voice animation cleanly, restoring mic-muted red if muted or Off otherwise.
    VoiceDone,
    /// Signal that all subsystems are ready (triggers boot-complete surge).
    BootComplete,
    /// Signal boot complete in safe mode (amber/blue surge then SafeMode animation).
    SafeBootComplete,
    /// Update the volume ring step size (1-5% per detent click).
    SetVolStep(u8),
}

/// Physical button actions routed from MCU events to main.rs.
pub enum ButtonAction {
    PlayPause,
    VoiceTrigger,
    MicToggle,
    WifiSetup,
    BluetoothToggle,
}

/// Target frame rate for animations.
const FPS: u64 = 30;
const FRAME_INTERVAL: Duration = Duration::from_millis(1000 / FPS);

/// How many frames to show the volume arc after a volume change.
const VOL_ARC_FRAMES: u32 = FPS as u32 * 2; // 2 seconds

/// Default volume at startup (percent).
const DEFAULT_VOLUME: u8 = 30;

/// Cache of stock .bin animation files (loaded once at startup).
struct AnimationCache {
    files: HashMap<String, Vec<[u8; LED_FRAME_SIZE]>>,
}

/// Brightness scale applied to persistent looping `.bin` animations (such as
/// `L_301_d_micoff` while the mic is muted). Running all 13 LEDs continuously
/// at stock brightness (~71-100% PWM) heats the top PCB beneath the capacitive
/// touch dome and causes the MSP430 MCU to fire phantom touch events.
const PERSISTENT_BIN_THERMAL_SCALE: f32 = 0.35;

/// Scale every RGB byte in a raw LED frame by `scale` (0.0..=1.0).
fn scale_bin_frame(frame: &[u8; LED_FRAME_SIZE], scale: f32) -> [u8; LED_FRAME_SIZE] {
    let mut out = [0u8; LED_FRAME_SIZE];
    for (dst, &src) in out.iter_mut().zip(frame.iter()) {
        *dst = scale_byte(src, scale);
    }
    out
}

impl AnimationCache {
    fn load(dir: &Path) -> Self {
        let mut files = HashMap::new();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("bin") {
                    continue;
                }
                let name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                match std::fs::read(&path) {
                    Ok(data) if !data.is_empty() && data.len() % LED_FRAME_SIZE == 0 => {
                        let frames: Vec<[u8; LED_FRAME_SIZE]> = data
                            .chunks_exact(LED_FRAME_SIZE)
                            .map(|c| {
                                let mut f = [0u8; LED_FRAME_SIZE];
                                f.copy_from_slice(c);
                                f
                            })
                            .collect();
                        info!("LED: cached {} ({} frames)", name, frames.len());
                        files.insert(name, frames);
                    }
                    Ok(data) => {
                        info!(
                            "LED: skipped {} ({}B, not multiple of {})",
                            name,
                            data.len(),
                            LED_FRAME_SIZE
                        );
                    }
                    Err(e) => {
                        info!("LED: failed to read {}: {}", name, e);
                    }
                }
            }
        }
        info!("LED: loaded {} animation files", files.len());
        AnimationCache { files }
    }

    fn get(&self, name: &str) -> Option<&Vec<[u8; LED_FRAME_SIZE]>> {
        self.files.get(name)
    }
}

/// State for .bin file playback.
struct BinPlayer {
    frames: Vec<[u8; LED_FRAME_SIZE]>,
    position: usize,
    repeat: bool,
    is_first_batch: bool,
}

/// LED controller that runs animations on the 13-LED ring.
/// Also polls MCU events and routes volume changes to the audio subsystem.
pub struct LedSubsystem {
    cmd_rx: mpsc::Receiver<LedCmd>,
    audio_tx: mpsc::Sender<AudioCmd>,
    button_tx: mpsc::Sender<ButtonAction>,
    mcu: Arc<std::sync::Mutex<Mcu>>,
    ws_tx: Option<broadcast::Sender<String>>,
    group_cmd_tx: Option<mpsc::Sender<crate::group::GroupCmd>>,
    brightness: u8,
    volume: u8,
    vol_step: u8,
}

impl LedSubsystem {
    pub fn new(
        cmd_rx: mpsc::Receiver<LedCmd>,
        audio_tx: mpsc::Sender<AudioCmd>,
        button_tx: mpsc::Sender<ButtonAction>,
        mcu: Arc<std::sync::Mutex<Mcu>>,
        vol_step: u8,
    ) -> Self {
        Self {
            cmd_rx,
            audio_tx,
            button_tx,
            mcu,
            ws_tx: None,
            group_cmd_tx: None,
            brightness: 100,
            volume: DEFAULT_VOLUME,
            vol_step: vol_step.clamp(1, 5),
        }
    }

    pub fn set_ws_tx(&mut self, tx: broadcast::Sender<String>) {
        self.ws_tx = Some(tx);
    }

    /// Set the group command channel for outgoing volume sync.
    pub fn set_group_tx(&mut self, tx: mpsc::Sender<crate::group::GroupCmd>) {
        self.group_cmd_tx = Some(tx);
    }

    fn broadcast_led(&self, anim: &LedAnimation) {
        if let Some(ref tx) = self.ws_tx {
            let msg = ServerMsg::LedStateChanged(anim.clone());
            if let Ok(json) = serde_json::to_string(&msg) {
                let _ = tx.send(json);
            }
        }
    }

    fn broadcast_volume(&self) {
        if let Some(ref tx) = self.ws_tx {
            let msg = ServerMsg::VolumeChanged {
                source: encore_common::protocol::SourceId::System,
                level: self.volume,
            };
            if let Ok(json) = serde_json::to_string(&msg) {
                let _ = tx.send(json);
            }
        }
    }
}

#[async_trait::async_trait]
impl Subsystem for LedSubsystem {
    fn name(&self) -> &'static str {
        "led"
    }

    async fn run(&mut self, mut ctx: SubsystemContext) -> Result<()> {
        ctx.health.set_state(SubsystemState::Running);
        info!("LED: controller started ({}fps)", FPS);

        let cache = AnimationCache::load(Path::new("/usr/share/lights"));

        // Set initial volume on audio subsystem
        let _ = self.audio_tx.try_send(AudioCmd::SetVolume(self.volume));

        let mut animation = LedAnimation::BootSurge;
        let mut frame_num: u32 = 0;
        let mut vol_arc_countdown: u32 = 0;
        let mut display_volume: f32 = self.volume as f32;
        let mut is_first_frame: bool = true;
        let mut bin_playback: Option<BinPlayer> = None;
        let mut mic_muted: bool = false;
        let mut cortana_touch_guard_until: Option<std::time::Instant> = None;
        let mut ticker = interval(FRAME_INTERVAL);

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if matches!(
                        animation,
                        LedAnimation::CortanaListening
                            | LedAnimation::CortanaThinking
                            | LedAnimation::CortanaSpeaking { .. }
                    ) {
                        cortana_touch_guard_until =
                            Some(std::time::Instant::now() + Duration::from_secs(5));
                    } else if matches!(animation, LedAnimation::CortanaError) {
                        // Allow immediate tap-to-dismiss on blinking timer/error alerts.
                        cortana_touch_guard_until = None;
                    }
                    // Poll MCU events FIRST so volume changes affect this tick's frame.
                    if let Ok(mut mcu) = self.mcu.lock() {
                        match mcu.read_event() {
                            Ok(Some(McuEvent::VolumeUp(steps))) => {
                                let delta = (steps.max(1) as u16) * (self.vol_step as u16);
                                self.volume = (self.volume as u16 + delta).min(100) as u8;
                                let _ = self.audio_tx.try_send(AudioCmd::SetVolume(self.volume));
                                vol_arc_countdown = VOL_ARC_FRAMES;
                                self.broadcast_volume();
                                self.broadcast_led(&LedAnimation::VolumeArc { level: self.volume });
                                if let Some(ref tx) = self.group_cmd_tx {
                                    let _ = tx.try_send(crate::group::GroupCmd::SetVolume(self.volume));
                                }
                                info!("Volume: {} (+{})", self.volume, steps);
                            }
                            Ok(Some(McuEvent::VolumeDown(steps))) => {
                                let delta = (steps.max(1) as u16) * (self.vol_step as u16);
                                // Subtract in u16 like the up path — `delta as u8`
                                // truncated mod 256, so a large accumulated detent
                                // count (delta >= 256) under-decremented or no-oped.
                                self.volume = (self.volume as u16).saturating_sub(delta) as u8;
                                let _ = self.audio_tx.try_send(AudioCmd::SetVolume(self.volume));
                                vol_arc_countdown = VOL_ARC_FRAMES;
                                self.broadcast_volume();
                                self.broadcast_led(&LedAnimation::VolumeArc { level: self.volume });
                                if let Some(ref tx) = self.group_cmd_tx {
                                    let _ = tx.try_send(crate::group::GroupCmd::SetVolume(self.volume));
                                }
                                info!("Volume: {} (-{})", self.volume, steps);
                            }
                            Ok(Some(McuEvent::TouchShortPress)) => {
                                if cortana_touch_guard_until
                                    .is_some_and(|u| std::time::Instant::now() < u)
                                {
                                    debug!(
                                        "MCU: ignoring TouchShortPress during Cortana LED thermal guard"
                                    );
                                } else {
                                    let _ = self.button_tx.try_send(ButtonAction::PlayPause);
                                }
                            }
                            Ok(Some(McuEvent::TouchLongPress)) => {
                                if cortana_touch_guard_until
                                    .is_some_and(|u| std::time::Instant::now() < u)
                                {
                                    debug!(
                                        "MCU: ignoring TouchLongPress during Cortana LED thermal guard"
                                    );
                                } else {
                                    let _ = self.button_tx.try_send(ButtonAction::VoiceTrigger);
                                }
                            }
                            Ok(Some(McuEvent::BluetoothShort)) => {
                                let _ = self.button_tx.try_send(ButtonAction::BluetoothToggle);
                            }
                            Ok(Some(McuEvent::BluetoothLong)) => {
                                debug!("MCU: bluetooth long press (reserved)");
                            }
                            Ok(Some(McuEvent::MicShort)) => {
                                let _ = self.button_tx.try_send(ButtonAction::MicToggle);
                            }
                            Ok(Some(McuEvent::MicLong)) => {
                                let _ = self.button_tx.try_send(ButtonAction::WifiSetup);
                            }
                            Ok(Some(McuEvent::ResetShort)) | Ok(Some(McuEvent::ResetLong)) => {
                                debug!("MCU: reset button (hardware handles this)");
                            }
                            Ok(Some(McuEvent::BtMicCombo)) => {
                                // Developer gesture: stock ran `send-bugreport DSP_MEM_DUMP`.
                                // That binary does not exist here; wire to AudioCmd::DspDumpToFile
                                // if an on-device dump is ever wanted. For now, make it observable.
                                info!("MCU: [BT+MIC] long-press combo (developer diagnostic gesture)");
                            }
                            Ok(Some(event)) => {
                                debug!("MCU event: {:?}", event);
                            }
                            Ok(None) => {} // no event pending
                            Err(e) => {
                                debug!("MCU read_event error: {}", e);
                            }
                        }
                    }

                    // Volume arc overlay — smooth 30 fps glide, sub-LED fade, and 330 ms fade-out
                    if vol_arc_countdown > 0 {
                        vol_arc_countdown -= 1;
                        let target = self.volume as f32;
                        let diff = target - display_volume;
                        if diff.abs() < 0.15 {
                            display_volume = target;
                        } else {
                            display_volume += diff * 0.35;
                        }
                        let fade = (vol_arc_countdown as f32 / 10.0).min(1.0);
                        let frame = render_volume_arc_smooth(display_volume, self.brightness, fade);
                        if let Ok(mut mcu) = self.mcu.lock() {
                            if let Err(e) = mcu.set_led_frames(&[frame], is_first_frame) {
                                debug!("LED: I2C write failed: {}", e);
                            }
                            is_first_frame = false;
                        }
                        if vol_arc_countdown == 0 {
                            display_volume = target;
                            self.broadcast_led(&animation);
                        }
                    } else {
                        // .bin file playback takes priority over programmatic animations
                        let mut bin_done = false;
                        if let Some(ref mut player) = bin_playback {
                            // Only write a batch every ~8 ticks (8 x 33ms = 264ms, matching stock ~280ms timing)
                            if frame_num.is_multiple_of(8) {
                                let remaining = player.frames.len() - player.position;
                                if remaining == 0 {
                                    if player.repeat {
                                        player.position = 0;
                                        player.is_first_batch = true;
                                    } else {
                                        bin_done = true;
                                    }
                                } else {
                                    let batch_size = remaining.min(10);
                                    let batch = &player.frames[player.position..player.position + batch_size];
                                    if let Ok(mut mcu) = self.mcu.lock() {
                                        let _ = mcu.set_led_frames(batch, player.is_first_batch);
                                        player.is_first_batch = false;
                                    }
                                    player.position += batch_size;
                                }
                            }
                        }
                        if bin_done {
                            bin_playback = None;
                        }

                        if bin_playback.is_none() {
                            // Render either volume arc overlay or normal animation
                            let frame = render_frame(&animation, frame_num, self.brightness);

                            if let Ok(mut mcu) = self.mcu.lock() {
                                if let Err(e) = mcu.set_led_frames(&[frame], is_first_frame) {
                                    debug!("LED: I2C write failed: {}", e);
                                }
                                is_first_frame = false;
                            }
                        }
                    }

                    frame_num = frame_num.wrapping_add(1);

                    if frame_num.is_multiple_of(FPS as u32 * 10) {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs();
                        ctx.health.beat(now);
                    }
                }
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(LedCmd::Animate(new_anim)) => {
                            info!("LED: animation -> {:?}", new_anim);
                            self.broadcast_led(&new_anim);
                            animation = new_anim;
                            frame_num = 0;
                            vol_arc_countdown = 0; // cancel any active volume arc
                            bin_playback = None; // cancel any bin playback
                            is_first_frame = true;
                        }
                        Some(LedCmd::SetVolume(level)) => {
                            self.volume = level.min(100);
                            let _ = self.audio_tx.try_send(AudioCmd::SetVolume(self.volume));
                            vol_arc_countdown = VOL_ARC_FRAMES;
                            self.broadcast_volume();
                            self.broadcast_led(&LedAnimation::VolumeArc { level: self.volume });
                            debug!("Volume: {} (remote)", self.volume);
                        }
                        Some(LedCmd::PlayBin { name, repeat }) => {
                            if let Some(frames) = cache.get(&name) {
                                info!(
                                    "LED: playing {} ({} frames, repeat={})",
                                    name,
                                    frames.len(),
                                    repeat
                                );
                                // Cap persistent looping .bin animations (e.g. L_301_d_micoff)
                                // so sustained LED heat does not drift the capacitive touch dome
                                // into firing phantom presses.
                                let scaled_frames = if repeat {
                                    frames
                                        .iter()
                                        .map(|f| scale_bin_frame(f, PERSISTENT_BIN_THERMAL_SCALE))
                                        .collect()
                                } else {
                                    frames.clone()
                                };
                                bin_playback = Some(BinPlayer {
                                    frames: scaled_frames,
                                    position: 0,
                                    repeat,
                                    is_first_batch: true,
                                });
                            } else if name == "L_301_d_micoff" {
                                // Fallback dim red indicator when stock .bin is absent.
                                let fallback = LedAnimation::Solid { r: 64, g: 2, b: 2 };
                                self.broadcast_led(&fallback);
                                animation = fallback;
                                frame_num = 0;
                                bin_playback = None;
                                is_first_frame = true;
                            } else {
                                info!("LED: animation '{}' not found in cache", name);
                            }
                        }
                        Some(LedCmd::PlayBinOrFallback {
                            name,
                            repeat,
                            fallback,
                        }) => {
                            self.broadcast_led(&fallback);
                            vol_arc_countdown = 0;
                            if !name.is_empty() {
                                if let Some(frames) = cache.get(&name) {
                                    info!(
                                        "LED: playing stock {} ({} frames, repeat={})",
                                        name,
                                        frames.len(),
                                        repeat
                                    );
                                    bin_playback = Some(BinPlayer {
                                        frames: frames.clone(),
                                        position: 0,
                                        repeat,
                                        is_first_batch: true,
                                    });
                                    continue;
                                }
                                debug!(
                                    "LED: '{}' not in cache, falling back to {:?}",
                                    name, fallback
                                );
                            }
                            bin_playback = None;
                            animation = fallback;
                            frame_num = 0;
                            is_first_frame = true;
                        }
                        Some(LedCmd::UpdateSpeakingLevel(level)) => {
                            if let LedAnimation::CortanaSpeaking {
                                level: ref mut cur,
                            } = animation
                            {
                                *cur = level.min(100);
                            }
                        }
                        Some(LedCmd::SetMicMuted(muted)) => {
                            mic_muted = muted;
                            vol_arc_countdown = 0;
                            if muted {
                                let fallback = LedAnimation::Solid { r: 181, g: 3, b: 3 };
                                self.broadcast_led(&fallback);
                                if let Some(frames) = cache.get("L_301_d_micoff") {
                                    bin_playback = Some(BinPlayer {
                                        frames: frames.clone(),
                                        position: 0,
                                        repeat: true,
                                        is_first_batch: true,
                                    });
                                } else {
                                    bin_playback = None;
                                    animation = fallback;
                                    frame_num = 0;
                                    is_first_frame = true;
                                }
                            } else {
                                bin_playback = None;
                                animation = LedAnimation::Off;
                                frame_num = 0;
                                is_first_frame = true;
                                self.broadcast_led(&animation);
                            }
                        }
                        Some(LedCmd::VoiceDone) => {
                            vol_arc_countdown = 0;
                            if mic_muted {
                                let fallback = LedAnimation::Solid { r: 181, g: 3, b: 3 };
                                self.broadcast_led(&fallback);
                                if let Some(frames) = cache.get("L_301_d_micoff") {
                                    bin_playback = Some(BinPlayer {
                                        frames: frames.clone(),
                                        position: 0,
                                        repeat: true,
                                        is_first_batch: true,
                                    });
                                } else {
                                    bin_playback = None;
                                    animation = fallback;
                                    frame_num = 0;
                                    is_first_frame = true;
                                }
                            } else {
                                bin_playback = None;
                                animation = LedAnimation::Off;
                                frame_num = 0;
                                is_first_frame = true;
                                self.broadcast_led(&animation);
                            }
                        }
                        Some(LedCmd::SetVolStep(step)) => {
                            self.vol_step = step.clamp(1, 5);
                            debug!("LED: vol_step -> {}", self.vol_step);
                        }
                        Some(LedCmd::BootComplete) => {
                            info!("LED: boot complete -- surge sequence");
                            bin_playback = None; // Cancel any bin playback

                            // Phase 2: Surge to 100% gold over ~1 second
                            for surge in 0u32..30 {
                                let intensity = surge as f32 / 29.0;
                                let mut frame = [0u8; LED_FRAME_SIZE];
                                for i in 0..LED_COUNT {
                                    frame[i * 3] = scale_byte(255, intensity);
                                    frame[i * 3 + 1] = scale_byte(180, intensity);
                                    frame[i * 3 + 2] = scale_byte(30, intensity);
                                }
                                if let Ok(mut mcu) = self.mcu.lock() {
                                    let _ = mcu.set_led_frames(&[frame], false);
                                }
                                tokio::time::sleep(FRAME_INTERVAL).await;
                            }
                            // Hold at 100% for 300ms
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            // Phase 3: Fade to black over 2 seconds
                            for fade in 0u32..60 {
                                let intensity = 1.0 - (fade as f32 / 59.0);
                                let mut frame = [0u8; LED_FRAME_SIZE];
                                for i in 0..LED_COUNT {
                                    frame[i * 3] = scale_byte(255, intensity);
                                    frame[i * 3 + 1] = scale_byte(180, intensity);
                                    frame[i * 3 + 2] = scale_byte(30, intensity);
                                }
                                if let Ok(mut mcu) = self.mcu.lock() {
                                    let _ = mcu.set_led_frames(&[frame], false);
                                }
                                tokio::time::sleep(FRAME_INTERVAL).await;
                            }
                            // 500ms delay then show volume
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            animation = LedAnimation::Off;
                            let _ = self.audio_tx.try_send(AudioCmd::SetVolume(self.volume));
                            vol_arc_countdown = VOL_ARC_FRAMES;
                            self.broadcast_volume();
                            self.broadcast_led(&LedAnimation::VolumeArc { level: self.volume });
                            is_first_frame = true; // Reset for normal operation
                        }
                        Some(LedCmd::SafeBootComplete) => {
                            info!("LED: SAFE MODE boot complete -- amber/blue surge");
                            bin_playback = None;

                            // Phase 1: Surge 0→100% with amber/blue sector pattern (~1s)
                            for surge in 0u32..30 {
                                let intensity = surge as f32 / 29.0;
                                let mut frame = [0u8; LED_FRAME_SIZE];
                                let offset = (surge * 15 / FPS as u32) % 12;
                                for i in 0..12u32 {
                                    if (i + offset) % 12 < 6 {
                                        frame[i as usize * 3] = scale_byte(255, intensity);
                                        frame[i as usize * 3 + 1] = scale_byte(160, intensity);
                                        frame[i as usize * 3 + 2] = scale_byte(48, intensity);
                                    } else {
                                        frame[i as usize * 3] = scale_byte(32, intensity);
                                        frame[i as usize * 3 + 1] = scale_byte(96, intensity);
                                        frame[i as usize * 3 + 2] = scale_byte(255, intensity);
                                    }
                                }
                                // Center amber during surge
                                frame[12 * 3] = scale_byte(255, intensity);
                                frame[12 * 3 + 1] = scale_byte(160, intensity);
                                frame[12 * 3 + 2] = scale_byte(48, intensity);
                                if let Ok(mut mcu) = self.mcu.lock() {
                                    let _ = mcu.set_led_frames(&[frame], false);
                                }
                                tokio::time::sleep(FRAME_INTERVAL).await;
                            }
                            // Phase 2: Hold at full brightness for 300ms
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            // Phase 3: Transition into continuous SafeMode animation
                            animation = LedAnimation::SafeMode;
                            frame_num = 0;
                            is_first_frame = true;
                            self.broadcast_led(&animation);
                            // Show volume arc for 2s (same as normal boot)
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            let _ = self.audio_tx.try_send(AudioCmd::SetVolume(self.volume));
                            vol_arc_countdown = VOL_ARC_FRAMES;
                            self.broadcast_volume();
                            self.broadcast_led(&LedAnimation::VolumeArc { level: self.volume });
                        }
                        None => {
                            info!("LED: command channel closed");
                            break;
                        }
                    }
                }
                _ = ctx.shutdown.recv() => {
                    info!("LED: shutdown");
                    break;
                }
            }
        }

        // Turn off LEDs on exit
        if let Ok(mut mcu) = self.mcu.lock() {
            let _ = mcu.set_led_frames(&[[0u8; LED_FRAME_SIZE]], false);
        }

        Ok(())
    }
}

/// Render a single animation frame.
fn render_frame(animation: &LedAnimation, frame_num: u32, brightness: u8) -> [u8; LED_FRAME_SIZE] {
    let mut frame = [0u8; LED_FRAME_SIZE];
    let scale = brightness as f32 / 100.0;

    match animation {
        LedAnimation::Off => {} // all zeros

        LedAnimation::Solid { r, g, b } => {
            for i in 0..LED_COUNT {
                frame[i * 3] = scale_byte(*r, scale);
                frame[i * 3 + 1] = scale_byte(*g, scale);
                frame[i * 3 + 2] = scale_byte(*b, scale);
            }
        }

        LedAnimation::Breathe { r, g, b, period_ms } => {
            // Sinusoidal brightness modulation
            let period = (*period_ms).max(100) as f32;
            let t = (frame_num as f32 * (1000.0 / FPS as f32)) % period;
            let phase = (t / period) * std::f32::consts::TAU;
            // Map sin [-1,1] to [0,1] intensity
            let intensity = (phase.sin() + 1.0) / 2.0;
            let s = scale * intensity;

            for i in 0..LED_COUNT {
                frame[i * 3] = scale_byte(*r, s);
                frame[i * 3 + 1] = scale_byte(*g, s);
                frame[i * 3 + 2] = scale_byte(*b, s);
            }
        }

        LedAnimation::Spin { r, g, b, speed } => {
            // Single lit LED rotating around the 12-LED ring
            let ring_leds = 12u32;
            let speed_val = (*speed).max(1) as u32;
            // Advance position every (FPS / speed) frames. Widen to u64: frame_num
            // grows unbounded during a persistent Spin, so frame_num * speed_val
            // overflows u32 after long uptime (panics under overflow-checks).
            let pos = ((frame_num as u64 * speed_val as u64 / FPS) % ring_leds as u64) as u32;

            // Lit LED at pos, dimmer neighbors
            for i in 0..ring_leds {
                let dist = ring_distance(i, pos, ring_leds);
                let intensity = match dist {
                    0 => 1.0,
                    1 => 0.3,
                    2 => 0.08,
                    _ => 0.0,
                };
                let s = scale * intensity;
                frame[i as usize * 3] = scale_byte(*r, s);
                frame[i as usize * 3 + 1] = scale_byte(*g, s);
                frame[i as usize * 3 + 2] = scale_byte(*b, s);
            }
            // Center LED dim
            let cs = scale * 0.15;
            frame[12 * 3] = scale_byte(*r, cs);
            frame[12 * 3 + 1] = scale_byte(*g, cs);
            frame[12 * 3 + 2] = scale_byte(*b, cs);
        }

        LedAnimation::Pulse { r, g, b } => {
            // Quick flash then fade -- period fixed at 1s
            let t = frame_num % FPS as u32;
            let intensity = if t < 3 {
                1.0 // flash
            } else {
                let fade_t = (t - 3) as f32 / (FPS as f32 - 3.0);
                (1.0 - fade_t).max(0.0)
            };
            let s = scale * intensity;
            for i in 0..LED_COUNT {
                frame[i * 3] = scale_byte(*r, s);
                frame[i * 3 + 1] = scale_byte(*g, s);
                frame[i * 3 + 2] = scale_byte(*b, s);
            }
        }

        LedAnimation::VolumeArc { level } => {
            // Illuminate ring LEDs 0..N proportional to volume level
            // Color matches web UI knob: blue → yellow → red
            let lit_count = (*level as u32 * 12 + 50) / 100; // 0-12
            let (r, g, b) = volume_color(*level);
            for i in 0..12u32 {
                if i < lit_count {
                    frame[i as usize * 3] = scale_byte(r, scale);
                    frame[i as usize * 3 + 1] = scale_byte(g, scale);
                    frame[i as usize * 3 + 2] = scale_byte(b, scale);
                }
            }
            // Center LED at reduced brightness
            let cs = scale * 0.3;
            frame[12 * 3] = scale_byte(r, cs);
            frame[12 * 3 + 1] = scale_byte(g, cs);
            frame[12 * 3 + 2] = scale_byte(b, cs);
        }

        LedAnimation::BootSurge => {
            // Warm gold breathing that peaks at ~70% brightness -- never fully arrives.
            let period = 2000.0f32;
            let t = (frame_num as f32 * (1000.0 / FPS as f32)) % period;
            let phase = (t / period) * std::f32::consts::TAU;
            let intensity = 0.15 + (phase.sin() + 1.0) / 2.0 * 0.55;
            let s = scale * intensity;
            for i in 0..LED_COUNT {
                frame[i * 3] = scale_byte(255, s);
                frame[i * 3 + 1] = scale_byte(180, s);
                frame[i * 3 + 2] = scale_byte(30, s);
            }
        }

        LedAnimation::SafeMode => {
            // Amber/blue alternating sectors rotating at ~0.5 rev/sec.
            // 12 ring LEDs split into two 6-LED sectors.
            let speed = 15u32; // ~0.5 rev/sec at 30fps
                               // Widen to u64 (see Spin above): frame_num * speed overflows u32 after
                               // long continuous SafeMode uptime.
            let offset = ((frame_num as u64 * speed as u64 / FPS) % 12) as u32;
            let s = scale * 0.7;
            for i in 0..12u32 {
                if (i + offset) % 12 < 6 {
                    // Amber (255, 160, 48)
                    frame[i as usize * 3] = scale_byte(255, s);
                    frame[i as usize * 3 + 1] = scale_byte(160, s);
                    frame[i as usize * 3 + 2] = scale_byte(48, s);
                } else {
                    // Blue (32, 96, 255)
                    frame[i as usize * 3] = scale_byte(32, s);
                    frame[i as usize * 3 + 1] = scale_byte(96, s);
                    frame[i as usize * 3 + 2] = scale_byte(255, s);
                }
            }
            // Center LED: alternates amber/blue every 2 seconds (60 frames)
            let center_amber = (frame_num / 60).is_multiple_of(2);
            if center_amber {
                frame[12 * 3] = scale_byte(255, s);
                frame[12 * 3 + 1] = scale_byte(160, s);
                frame[12 * 3 + 2] = scale_byte(48, s);
            } else {
                frame[12 * 3] = scale_byte(32, s);
                frame[12 * 3 + 1] = scale_byte(96, s);
                frame[12 * 3 + 2] = scale_byte(255, s);
            }
        }

        LedAnimation::CortanaListening => {
            // Iconic Cortana electric cyan/azure breathing halo + bright pulsing center.
            // Scaled to 45% PWM to avoid thermal drift on the Invoke's capacitive dome.
            let cscale = scale * 0.45;
            let t_ms = frame_num as f32 * (1000.0 / FPS as f32);
            let breath = ((t_ms / 1800.0) * std::f32::consts::TAU).sin() * 0.5 + 0.5;
            let wave_phase = (t_ms / 2400.0) * std::f32::consts::TAU;
            for i in 0..12usize {
                let angle = (i as f32 / 12.0) * std::f32::consts::TAU;
                let shimmer = (angle - wave_phase).sin() * 0.12 + 0.88;
                let intensity = cscale * (0.48 + 0.52 * breath) * shimmer;
                frame[i * 3] = scale_byte(12, intensity);
                frame[i * 3 + 1] = scale_byte(195, intensity);
                frame[i * 3 + 2] = scale_byte(255, intensity);
            }
            let c_breath = ((t_ms / 1200.0) * std::f32::consts::TAU).sin() * 0.5 + 0.5;
            frame[12 * 3] = scale_byte((50.0 + 90.0 * c_breath) as u8, cscale);
            frame[12 * 3 + 1] = scale_byte((205.0 + 45.0 * c_breath) as u8, cscale);
            frame[12 * 3 + 2] = scale_byte(255, cscale);
        }

        LedAnimation::CortanaThinking => {
            // Signature Cortana dual-arc orbital spin in cyan/cobalt (45% PWM cap).
            let cscale = scale * 0.45;
            let t_ms = frame_num as f32 * (1000.0 / FPS as f32);
            let pos = (t_ms / 800.0 * 12.0) % 12.0;
            let opp = (pos + 6.0) % 12.0;
            for i in 0..12usize {
                let fi = i as f32;
                let d1 = {
                    let d = (fi - pos).rem_euclid(12.0);
                    d.min(12.0 - d)
                };
                let d2 = {
                    let d = (fi - opp).rem_euclid(12.0);
                    d.min(12.0 - d)
                };
                let d = d1.min(d2);
                let arc = (1.0 - d / 2.8).max(0.0);
                let intensity = 0.16 + 0.84 * arc * arc;
                frame[i * 3] = scale_byte((8.0 + 42.0 * arc) as u8, cscale);
                frame[i * 3 + 1] = scale_byte((40.0 + 185.0 * intensity) as u8, cscale);
                frame[i * 3 + 2] = scale_byte((145.0 + 110.0 * intensity) as u8, cscale);
            }
            let core = ((t_ms / 900.0) * std::f32::consts::TAU).sin() * 0.5 + 0.5;
            frame[12 * 3] = scale_byte((10.0 + 35.0 * core) as u8, cscale);
            frame[12 * 3 + 1] = scale_byte((110.0 + 110.0 * core) as u8, cscale);
            frame[12 * 3 + 2] = scale_byte((200.0 + 55.0 * core) as u8, cscale);
        }

        LedAnimation::CortanaSpeaking { level } => {
            // Voice-reactive Cortana bloom: expands from azure to ice-white with speech level (45% PWM cap).
            let cscale = scale * 0.45;
            let t_ms = frame_num as f32 * (1000.0 / FPS as f32);
            let env = (*level as f32 / 100.0).clamp(0.0, 1.0);
            let idle_wave = ((t_ms / 750.0) * std::f32::consts::TAU).sin() * 0.5 + 0.5;
            let energy = (env * 0.85 + idle_wave * 0.25).clamp(0.15, 1.0);
            let spin = (t_ms / 1400.0) * std::f32::consts::TAU;
            for i in 0..12usize {
                let angle = (i as f32 / 12.0) * std::f32::consts::TAU;
                let lobe = (2.0 * angle + spin).sin() * 0.18 + 0.82;
                let v = (energy * lobe).clamp(0.0, 1.0);
                frame[i * 3] = scale_byte((20.0 + 140.0 * v * v) as u8, cscale);
                frame[i * 3 + 1] = scale_byte((130.0 + 120.0 * v) as u8, cscale);
                frame[i * 3 + 2] = scale_byte(255, cscale);
            }
            frame[12 * 3] = scale_byte((80.0 + 165.0 * energy) as u8, cscale);
            frame[12 * 3 + 1] = scale_byte((215.0 + 40.0 * energy) as u8, cscale);
            frame[12 * 3 + 2] = scale_byte(255, cscale);
        }

        LedAnimation::CortanaError => {
            // Warm coral/violet double pulse over 900ms (45% PWM cap).
            let cscale = scale * 0.45;
            let t_ms = frame_num as f32 * (1000.0 / FPS as f32);
            let phase = (t_ms % 900.0) / 900.0;
            let pulse = if phase < 0.22 {
                (phase / 0.22 * std::f32::consts::PI).sin()
            } else if (0.32..0.54).contains(&phase) {
                ((phase - 0.32) / 0.22 * std::f32::consts::PI).sin()
            } else {
                0.08
            };
            let s = cscale * pulse;
            for i in 0..12usize {
                frame[i * 3] = scale_byte(255, s);
                frame[i * 3 + 1] = scale_byte(70, s);
                frame[i * 3 + 2] = scale_byte(95, s);
            }
            frame[12 * 3] = scale_byte(170, s);
            frame[12 * 3 + 1] = scale_byte(40, s);
            frame[12 * 3 + 2] = scale_byte(225, s);
        }

        LedAnimation::Custom { ref frames } => {
            // Play custom frame sequence — select frame by index wrapping at FPS
            if !frames.is_empty() {
                let idx = frame_num as usize % frames.len();
                let f = &frames[idx];
                for (i, &(r, g, b)) in f.colors.iter().enumerate() {
                    if i >= LED_COUNT {
                        break;
                    }
                    frame[i * 3] = scale_byte(r, scale);
                    frame[i * 3 + 1] = scale_byte(g, scale);
                    frame[i * 3 + 2] = scale_byte(b, scale);
                }
            }
        }
    }

    frame
}

/// Scale a color byte by a float factor.
fn scale_byte(val: u8, factor: f32) -> u8 {
    (val as f32 * factor).round().min(255.0) as u8
}

/// Distance between two positions on a ring.
fn ring_distance(a: u32, b: u32, ring_size: u32) -> u32 {
    let d = a.abs_diff(b);
    d.min(ring_size - d)
}

/// Volume level → RGB color (matches web UI knob gradient).
fn volume_color(level: u8) -> (u8, u8, u8) {
    if level > 80 {
        (248, 81, 73) // red — loud
    } else if level > 60 {
        (227, 179, 65) // yellow — moderate-high
    } else {
        (88, 166, 255) // blue — normal
    }
}

/// Render a smooth, sub-LED anti-aliased volume arc across the 12 outer ring
/// LEDs plus a subtle center LED, scaled by `brightness` (0-100) and `fade` (0.0..=1.0).
fn render_volume_arc_smooth(level: f32, brightness: u8, fade: f32) -> [u8; LED_FRAME_SIZE] {
    let mut frame = [0u8; LED_FRAME_SIZE];
    let clamped = level.clamp(0.0, 100.0);
    let scale = (brightness.min(100) as f32 / 100.0) * fade.clamp(0.0, 1.0);
    if scale <= 0.0 {
        return frame;
    }

    let exact = (clamped / 100.0) * 12.0; // 0.0..=12.0
    let (r, g, b) = volume_color(clamped.round() as u8);

    for i in 0..12usize {
        let led_fill = (exact - i as f32).clamp(0.0, 1.0);
        if led_fill > 0.0 {
            let s = scale * led_fill;
            frame[i * 3] = scale_byte(r, s);
            frame[i * 3 + 1] = scale_byte(g, s);
            frame[i * 3 + 2] = scale_byte(b, s);
        }
    }

    // Center LED at reduced brightness
    let cs = scale * 0.3;
    frame[12 * 3] = scale_byte(r, cs);
    frame[12 * 3 + 1] = scale_byte(g, cs);
    frame[12 * 3 + 2] = scale_byte(b, cs);
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- scale_byte ----

    #[test]
    fn scale_byte_identity_and_zero() {
        assert_eq!(scale_byte(255, 1.0), 255);
        assert_eq!(scale_byte(0, 1.0), 0);
        assert_eq!(scale_byte(255, 0.0), 0);
        assert_eq!(scale_byte(100, 0.5), 50);
    }

    #[test]
    fn scale_byte_clamps_above_255() {
        // 255 * 2.0 = 510 -> clamped to 255
        assert_eq!(scale_byte(255, 2.0), 255);
        // 200 * 10.0 = 2000 -> clamped to 255
        assert_eq!(scale_byte(200, 10.0), 255);
    }

    #[test]
    fn scale_byte_rounds_half_away_from_zero() {
        // 10 * 0.05 = 0.5 -> rounds to 1
        assert_eq!(scale_byte(10, 0.05), 1);
        // 10 * 0.04 = 0.4 -> rounds to 0
        assert_eq!(scale_byte(10, 0.04), 0);
    }

    // ---- ring_distance ----

    #[test]
    fn ring_distance_zero_when_equal() {
        assert_eq!(ring_distance(0, 0, 12), 0);
        assert_eq!(ring_distance(5, 5, 12), 0);
    }

    #[test]
    fn ring_distance_is_symmetric() {
        assert_eq!(ring_distance(0, 1, 12), 1);
        assert_eq!(ring_distance(1, 0, 12), 1);
        assert_eq!(ring_distance(2, 5, 12), 3);
        assert_eq!(ring_distance(5, 2, 12), 3);
    }

    #[test]
    fn ring_distance_takes_shorter_wrap_around() {
        // Direct distance 11, wrapped distance 1 -> 1
        assert_eq!(ring_distance(0, 11, 12), 1);
        assert_eq!(ring_distance(11, 0, 12), 1);
        // Halfway is the max distance on a 12-ring
        assert_eq!(ring_distance(0, 6, 12), 6);
    }

    // ---- volume_color ----

    #[test]
    fn volume_color_blue_at_low_and_lower_boundary() {
        assert_eq!(volume_color(0), (88, 166, 255));
        // 60 is NOT > 60, so still blue
        assert_eq!(volume_color(60), (88, 166, 255));
    }

    #[test]
    fn volume_color_yellow_band() {
        // 61 is the first yellow value
        assert_eq!(volume_color(61), (227, 179, 65));
        // 80 is NOT > 80, so still yellow
        assert_eq!(volume_color(80), (227, 179, 65));
    }

    #[test]
    fn volume_color_red_band() {
        // 81 is the first red value
        assert_eq!(volume_color(81), (248, 81, 73));
        assert_eq!(volume_color(100), (248, 81, 73));
    }

    // ---- render_frame ----

    #[test]
    fn render_frame_off_is_all_zeros() {
        // Off ignores frame_num and brightness.
        let frame = render_frame(&LedAnimation::Off, 0, 100);
        assert_eq!(frame, [0u8; LED_FRAME_SIZE]);
        let frame2 = render_frame(&LedAnimation::Off, 999, 50);
        assert_eq!(frame2, [0u8; LED_FRAME_SIZE]);
    }

    #[test]
    fn render_frame_solid_full_brightness() {
        // brightness=100 -> scale=1.0 -> every LED is the exact color.
        let frame = render_frame(
            &LedAnimation::Solid {
                r: 10,
                g: 20,
                b: 30,
            },
            0,
            100,
        );
        let mut expected = [0u8; LED_FRAME_SIZE];
        for i in 0..LED_COUNT {
            expected[i * 3] = 10;
            expected[i * 3 + 1] = 20;
            expected[i * 3 + 2] = 30;
        }
        assert_eq!(frame, expected);
    }

    #[test]
    fn render_frame_solid_zero_brightness_is_black() {
        // brightness=0 -> scale=0.0 -> all channels zero.
        let frame = render_frame(
            &LedAnimation::Solid {
                r: 255,
                g: 128,
                b: 64,
            },
            0,
            0,
        );
        assert_eq!(frame, [0u8; LED_FRAME_SIZE]);
    }

    /// Count how many of the 12 ring LEDs (indices 0..12) are lit, judged by a
    /// non-zero red channel. The center LED (index 12) is excluded.
    fn lit_ring_count(frame: &[u8; LED_FRAME_SIZE]) -> usize {
        (0..12).filter(|&i| frame[i * 3] != 0).count()
    }

    #[test]
    fn render_frame_volume_arc_lit_count_boundaries() {
        // lit_count = (level * 12 + 50) / 100
        // level 0  -> 0
        let f0 = render_frame(&LedAnimation::VolumeArc { level: 0 }, 0, 100);
        assert_eq!(lit_ring_count(&f0), 0);
        // level 5  -> (60+50)/100 = 1
        let f5 = render_frame(&LedAnimation::VolumeArc { level: 5 }, 0, 100);
        assert_eq!(lit_ring_count(&f5), 1);
        // level 50 -> (600+50)/100 = 6
        let f50 = render_frame(&LedAnimation::VolumeArc { level: 50 }, 0, 100);
        assert_eq!(lit_ring_count(&f50), 6);
        // level 100 -> (1200+50)/100 = 12 (full ring)
        let f100 = render_frame(&LedAnimation::VolumeArc { level: 100 }, 0, 100);
        assert_eq!(lit_ring_count(&f100), 12);
    }

    #[test]
    fn render_frame_volume_arc_uses_volume_color_for_lit_leds() {
        // At full volume + full brightness, the first ring LED carries the red color.
        let frame = render_frame(&LedAnimation::VolumeArc { level: 100 }, 0, 100);
        assert_eq!((frame[0], frame[1], frame[2]), volume_color(100));
    }

    #[test]
    fn scale_bin_frame_caps_persistent_micoff_brightness() {
        // Stock L_301_d_micoff uses (0xB5, 0x03, 0x03) across all 13 LEDs.
        let mut frame = [0u8; LED_FRAME_SIZE];
        for i in 0..LED_COUNT {
            frame[i * 3] = 0xB5;
            frame[i * 3 + 1] = 0x03;
            frame[i * 3 + 2] = 0x03;
        }
        let scaled = scale_bin_frame(&frame, PERSISTENT_BIN_THERMAL_SCALE);
        assert!(scaled[0] > 0 && scaled[0] <= 64);
        assert_eq!(scaled[0], scale_byte(0xB5, PERSISTENT_BIN_THERMAL_SCALE));
        assert_eq!(scaled[1], scale_byte(0x03, PERSISTENT_BIN_THERMAL_SCALE));
    }

    #[test]
    fn render_volume_arc_smooth_fades_leading_edge_and_fade_out() {
        // 50% -> 6.0 LEDs: LEDs 0..6 full, LED 6 dark.
        let f50 = render_volume_arc_smooth(50.0, 100, 1.0);
        assert!(f50[5 * 3] > 0);
        assert_eq!((f50[6 * 3], f50[6 * 3 + 1], f50[6 * 3 + 2]), (0, 0, 0));

        // 54.16% -> ~6.5 LEDs: LED 6 is partially lit (~50% of LED 5).
        let f54 = render_volume_arc_smooth(54.16, 100, 1.0);
        assert!(f54[6 * 3] > 0 && f54[6 * 3] < f54[5 * 3]);

        // fade = 0.0 -> completely dark.
        let f_off = render_volume_arc_smooth(50.0, 100, 0.0);
        assert_eq!(f_off, [0u8; LED_FRAME_SIZE]);
    }
}
