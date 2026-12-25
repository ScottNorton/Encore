//! LED ring controller subsystem.
//!
//! Receives LedAnimation commands, runs animation state machine at ~30fps,
//! and writes 39-byte frames to the MCU via I2C.

use crate::audio::subsystem::AudioCmd;
use crate::lights::{Bluetooth, Front, Lights};
use crate::mcu::{Mcu, McuEvent, LED_COUNT, LED_FRAME_SIZE};
use crate::subsystem::{Subsystem, SubsystemContext};
use crate::voice::ring::{Light, Look, Ring};
use anyhow::Result;
use encore_common::protocol::{LedAnimation, ServerMsg, SubsystemState};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, watch};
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
    /// Signal that all subsystems are ready (triggers boot-complete surge).
    BootComplete,
    /// Signal boot complete in safe mode (amber/blue surge then SafeMode animation).
    SafeBootComplete,
    /// Update the volume ring step size (1-5% per detent click).
    SetVolStep(u8),
    /// The connection has changed, for the light in front.
    Front(Front),
    /// Bluetooth has changed, for the light at its button.
    Bluetooth(Bluetooth),
}

/// Physical button actions routed from MCU events to main.rs.
pub enum ButtonAction {
    PlayPause,
    VoiceTrigger,
    /// The mute button. See [`Press::is_certain`](crate::press::Press::is_certain).
    Microphones {
        is_certain: bool,
    },
    WifiSetup,
    BluetoothToggle,
}

/// Target frame rate for animations.
const FPS: u64 = 30;
const FRAME_INTERVAL: Duration = Duration::from_millis(1000 / FPS);

/// How many frames to show the volume arc after a volume change.
const VOL_ARC_FRAMES: u32 = FPS as u32 * 2; // 2 seconds

/// How much of the remaining way the volume light covers in each frame when the volume
/// jumps, for example from the dashboard: it glides there.
const GLIDE: f32 = 0.35;

/// The same while a hand turns the ring. The ring only reports every 100 ms, which already
/// puts the light behind the hand, so it must not add much of its own.
const FOLLOW_HAND: f32 = 0.7;

/// Default volume at startup (percent).
pub const DEFAULT_VOLUME: u8 = 30;

/// Cache of stock .bin animation files (loaded once at startup).
struct AnimationCache {
    files: HashMap<String, Vec<[u8; LED_FRAME_SIZE]>>,
}

/// The light while the microphone is off.
const MIC_OFF: &str = "L_301_d_micoff";
/// What Harman's file shows for it, on all LEDs.
const MIC_OFF_COLOR: [u8; 3] = [0xB5, 0x03, 0x03];

/// Brightness of the microphone light, the only one that people leave on for hours. After a
/// long time at Harman's brightness (71 % PWM), a speaker reported touches that nobody made,
/// probably because the LEDs warm up the touch sensor. That stopped at 35 %.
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

        // keep: a muted microphone must be visible, and Harman's last firmware, which Encore's
        // images are built from, doesn't have this file. So Encore draws the light itself.
        let mic_off = files.entry(MIC_OFF.to_string()).or_insert_with(|| {
            let mut frame = [0u8; LED_FRAME_SIZE];
            for led in frame.chunks_exact_mut(3) {
                led.copy_from_slice(&MIC_OFF_COLOR);
            }
            vec![frame]
        });
        for frame in mic_off {
            *frame = scale_bin_frame(frame, PERSISTENT_BIN_THERMAL_SCALE);
        }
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

/// What happened in one frame of a .bin animation.
#[derive(PartialEq)]
enum Played {
    Nothing,
    Some,
    /// It is over.
    All,
}

impl BinPlayer {
    fn new(frames: &[[u8; LED_FRAME_SIZE]], repeat: bool) -> Self {
        Self {
            frames: frames.to_vec(),
            position: 0,
            repeat,
            is_first_batch: true,
        }
    }

    /// Hands the next few frames to the MCU, which plays them by itself. Call it in every frame: it
    /// only acts every 8 of them (264 ms, stock takes ~280 ms).
    fn play(&mut self, mcu: &mut Mcu, frame_num: u32, light: Light) -> Result<Played> {
        if !frame_num.is_multiple_of(8) {
            return Ok(Played::Nothing);
        }
        if self.position >= self.frames.len() {
            if !self.repeat {
                return Ok(Played::All);
            }
            self.position = 0;
            self.is_first_batch = true;
            return Ok(Played::Nothing);
        }
        let end = self.frames.len().min(self.position + 10);
        let mut next = self.frames[self.position..end].to_vec();
        next.iter_mut().for_each(|frame| keep_light(frame, light));
        mcu.set_led_frames(&next, self.is_first_batch)?;
        self.is_first_batch = false;
        self.position = end;
        Ok(Played::Some)
    }
}

/// What the ring shows about the voice assistant, on top of what it shows otherwise.
#[derive(Default)]
struct VoiceLayer {
    look: Look,
    /// Harman's animation, if it is wanted and there is one.
    stock: Option<BinPlayer>,
    frame_num: u32,
}

impl VoiceLayer {
    fn new(look: Look, cache: &AnimationCache) -> Self {
        let file = look.light.stock().filter(|_| !look.classic);
        let frames = file.and_then(|name| cache.get(name));
        Self {
            look,
            stock: frames.map(|frames| BinPlayer::new(frames, true)),
            frame_num: 0,
        }
    }

    /// Returns whether anything was drawn.
    fn draw(&mut self, mcu: &mut Mcu, level: u8, brightness: u8, is_first: bool) -> Result<bool> {
        let frame_num = self.frame_num;
        self.frame_num = frame_num.wrapping_add(1);
        if let Some(stock) = &mut self.stock {
            // It says by itself that somebody listens.
            return Ok(stock.play(mcu, frame_num, Light::Dark)? == Played::Some);
        }
        let Some(animation) = self.look.light.classic(level) else {
            return Ok(false);
        };
        let frame = render_frame(&animation, frame_num, brightness);
        mcu.set_led_frames(&[frame], is_first)?;
        Ok(true)
    }
}

/// The light in the middle, which stays on for as long as somebody listens. The volume and the Lights page
/// may use all the others, but they never cover this one. It is well below what warms up the touch sensor,
/// see [`PERSISTENT_BIN_THERMAL_SCALE`].
fn keep_light(frame: &mut [u8; LED_FRAME_SIZE], light: Light) {
    if matches!(light, Light::Armed | Light::Listening) {
        frame[12 * 3..].copy_from_slice(&[0, 40, 64]);
    }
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
    volume_tx: Option<watch::Sender<u8>>,
    /// What the voice assistant wants to show. It lies on top of everything else.
    voice: Ring,
    muted: Arc<AtomicBool>,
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
            volume_tx: None,
            voice: Ring::default(),
            muted: Arc::default(),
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

    /// Set where the current volume is published, for whoever shares it.
    pub fn set_volume_tx(&mut self, tx: watch::Sender<u8>) {
        self.volume_tx = Some(tx);
    }

    pub fn set_voice_ring(&mut self, ring: Ring) {
        self.voice = ring;
    }

    /// Whether the microphones are off. The ring is red then, whenever nothing else is to be seen.
    pub fn set_muted(&mut self, muted: Arc<AtomicBool>) {
        self.muted = muted;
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
        if let Some(tx) = &self.volume_tx {
            tx.send_replace(self.volume);
        }
        if let Some(ref tx) = self.ws_tx {
            let msg = ServerMsg::VolumeChanged { level: self.volume };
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
        let mut turned_by_hand = false;
        let mut is_first_frame: bool = true;
        let mut press_shown = false;
        let now = std::time::Instant::now;
        let mut bin_playback: Option<BinPlayer> = None;
        let mic_off = cache.get(MIC_OFF).map(Vec::as_slice).unwrap_or_default();
        let mut red: Option<BinPlayer> = None;
        let mut voice = VoiceLayer::default();
        let mut lights = Lights::default();
        let mut ticker = interval(FRAME_INTERVAL);

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    // Poll MCU events FIRST so volume changes affect this tick's frame.
                    if let Ok(mut mcu) = self.mcu.lock() {
                        match mcu.read_event() {
                            Ok(Some(McuEvent::VolumeUp(steps))) => {
                                let delta = (steps.max(1) as u16) * (self.vol_step as u16);
                                self.volume = (self.volume as u16 + delta).min(100) as u8;
                                let _ = self.audio_tx.try_send(AudioCmd::SetVolume(self.volume));
                                vol_arc_countdown = VOL_ARC_FRAMES;
                                turned_by_hand = true;
                                self.broadcast_volume();
                                self.broadcast_led(&LedAnimation::VolumeArc { level: self.volume });
                                if let Some(ref tx) = self.group_cmd_tx {
                                    let _ = tx.try_send(crate::group::GroupCmd::ShareVolume(self.volume));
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
                                turned_by_hand = true;
                                self.broadcast_volume();
                                self.broadcast_led(&LedAnimation::VolumeArc { level: self.volume });
                                if let Some(ref tx) = self.group_cmd_tx {
                                    let _ = tx.try_send(crate::group::GroupCmd::ShareVolume(self.volume));
                                }
                                info!("Volume: {} (-{})", self.volume, steps);
                            }
                            Ok(Some(McuEvent::TouchShortPress)) => {
                                let _ = self.button_tx.try_send(ButtonAction::PlayPause);
                            }
                            Ok(Some(McuEvent::TouchLongPress)) => {
                                let _ = self.button_tx.try_send(ButtonAction::VoiceTrigger);
                            }
                            // Too short for the request below, but not meant for pairing either.
                            Ok(Some(McuEvent::BluetoothShort))
                                if crate::press::PRESS.is_waiting(now()) => {}
                            Ok(Some(McuEvent::BluetoothShort)) => {
                                let _ = self.button_tx.try_send(ButtonAction::BluetoothToggle);
                            }
                            Ok(Some(McuEvent::BluetoothLong)) => {
                                // keep: the only place that may confirm a request. It has to be
                                // the real button, so nothing from the network may lead here.
                                if !crate::press::PRESS.pressed(now()) {
                                    debug!("MCU: bluetooth long press, nothing to confirm");
                                }
                            }
                            Ok(Some(McuEvent::MicShort)) => {
                                // keep: this may switch the microphones on, so nothing from the network may
                                // lead here either.
                                let is_certain = crate::press::PRESS.is_certain(now());
                                let press = ButtonAction::Microphones { is_certain };
                                let _ = self.button_tx.try_send(press);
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
                            Ok(None) => crate::press::PRESS.no_event(now()),
                            Err(e) => {
                                debug!("MCU read_event error: {}", e);
                            }
                        }

                        // While a request waits for the button, the ring shows that and nothing
                        // else. Animations and volume from the network wait until it is over.
                        let waiting = crate::press::PRESS.is_waiting(now());
                        if waiting != press_shown {
                            press_shown = waiting;
                            is_first_frame = true;
                            if let Some(player) = &mut bin_playback {
                                player.is_first_batch = true;
                            }
                        }
                        if waiting {
                            red = None;
                            let frame = render_waiting_for_press(frame_num);
                            let _ = mcu.set_led_frames(&[frame], is_first_frame);
                            is_first_frame = false;
                            frame_num = frame_num.wrapping_add(1);
                            continue;
                        }
                    }

                    let (look, level) = self.voice.look();
                    if voice.look != look {
                        voice = VoiceLayer::new(look, &cache);
                        is_first_frame = true;
                        if let Some(player) = &mut bin_playback {
                            player.is_first_batch = true;
                            player.position = 0;
                        }
                    }

                    let is_free = vol_arc_countdown == 0 && look.light == Light::Dark;
                    let is_red = is_free && self.muted.load(Ordering::Acquire);
                    if is_red != red.is_some() {
                        red = is_red.then(|| BinPlayer::new(mic_off, true));
                        if let Some(player) = &mut bin_playback {
                            player.is_first_batch = true;
                            player.position = 0;
                        }
                        is_first_frame = true;
                    }

                    // Volume arc overlay — smooth 30 fps glide, sub-LED fade, and 330 ms fade-out
                    if vol_arc_countdown > 0 {
                        vol_arc_countdown -= 1;
                        let target = self.volume as f32;
                        display_volume = next_volume_light(display_volume, target, turned_by_hand);
                        let fade = (vol_arc_countdown as f32 / 10.0).min(1.0);
                        let mut frame = render_volume_arc_smooth(display_volume, self.brightness, fade);
                        keep_light(&mut frame, look.light);
                        if let Ok(mut mcu) = self.mcu.lock() {
                            match mcu.set_led_frames(&[frame], is_first_frame) {
                                Ok(_) => self.voice.drawn(look.light),
                                Err(e) => debug!("LED: I2C write failed: {}", e),
                            }
                            is_first_frame = false;
                        }
                        if vol_arc_countdown == 0 {
                            display_volume = target;
                            self.broadcast_led(&animation);
                        }
                    } else if look.light.fills_ring() {
                        if let Ok(mut mcu) = self.mcu.lock() {
                            match voice.draw(&mut mcu, level, self.brightness, is_first_frame) {
                                Ok(true) => self.voice.drawn(look.light),
                                Ok(false) => {}
                                Err(e) => debug!("LED: I2C write failed: {}", e),
                            }
                            is_first_frame = false;
                        }
                    } else {
                        // .bin file playback takes priority over programmatic animations
                        let mut bin_done = false;
                        if let Some(player) = bin_playback.as_mut().filter(|_| red.is_none()) {
                            if let Ok(mut mcu) = self.mcu.lock() {
                                match player.play(&mut mcu, frame_num, look.light) {
                                    Ok(Played::Some) => self.voice.drawn(look.light),
                                    Ok(Played::All) => bin_done = true,
                                    Ok(Played::Nothing) => {}
                                    Err(e) => debug!("LED: I2C write failed: {}", e),
                                }
                            }
                        }
                        if bin_done {
                            bin_playback = None;
                        }

                        if let Some(red) = &mut red {
                            if let Ok(mut mcu) = self.mcu.lock() {
                                let _ = red.play(&mut mcu, frame_num, look.light);
                            }
                        } else if bin_playback.is_none() {
                            let mut frame = render_frame(&animation, frame_num, self.brightness);
                            keep_light(&mut frame, look.light);

                            if let Ok(mut mcu) = self.mcu.lock() {
                                match mcu.set_led_frames(&[frame], is_first_frame) {
                                    Ok(_) => self.voice.drawn(look.light),
                                    Err(e) => debug!("LED: I2C write failed: {}", e),
                                }
                                is_first_frame = false;
                            }
                        }
                    }

                    if let Some(new) = lights.change() {
                        info!("Lights: {:?}", new);
                        if let Ok(mut mcu) = self.mcu.lock() {
                            let _ = mcu.set_lights(new);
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
                            // The same value again is only an echo of the turn.
                            turned_by_hand &= level.min(100) == self.volume;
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
                                bin_playback = Some(BinPlayer::new(frames, repeat));
                            } else {
                                info!("LED: animation '{}' not found in cache", name);
                            }
                        }
                        Some(LedCmd::Front(front)) => lights.front = front,
                        Some(LedCmd::Bluetooth(bluetooth)) => lights.bluetooth = bluetooth,
                        Some(LedCmd::SetVolStep(step)) => {
                            self.vol_step = step.clamp(1, 5);
                            debug!("LED: vol_step -> {}", self.vol_step);
                        }
                        // Whoever has muted the speaker sees that it still is.
                        Some(boot @ (LedCmd::BootComplete | LedCmd::SafeBootComplete))
                            if self.muted.load(Ordering::Acquire) =>
                        {
                            info!("LED: boot complete, the microphones are muted");
                            bin_playback = None;
                            animation = match boot {
                                LedCmd::SafeBootComplete => LedAnimation::SafeMode,
                                _ => LedAnimation::Off,
                            };
                            let _ = self.audio_tx.try_send(AudioCmd::SetVolume(self.volume));
                            self.broadcast_volume();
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

/// The ring while the speaker waits for the Bluetooth button: two white lights that circle
/// opposite each other.
fn render_waiting_for_press(frame_num: u32) -> [u8; LED_FRAME_SIZE] {
    let mut frame = [0u8; LED_FRAME_SIZE];
    let step = (frame_num / 3 % 12) as usize;
    for led in [step, (step + 6) % 12] {
        frame[led * 3..led * 3 + 3].fill(255);
    }
    frame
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

        LedAnimation::ClassicListening => {
            // Electric cyan/azure breathing halo + bright pulsing center.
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

        LedAnimation::ClassicThinking => {
            // Dual-arc orbital spin in cyan/cobalt (45% PWM cap).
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

        LedAnimation::ClassicSpeaking { level } => {
            // Bloom that follows the voice: expands from azure to ice-white with speech level (45% PWM cap).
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

        LedAnimation::ClassicError => {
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

/// Where the volume light goes in the next frame, on its way from `shown` to `target`.
fn next_volume_light(shown: f32, target: f32, turned_by_hand: bool) -> f32 {
    let way = target - shown;
    if way.abs() < 0.15 {
        return target;
    }
    shown + way * if turned_by_hand { FOLLOW_HAND } else { GLIDE }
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
    use encore_common::protocol::LedFrame;

    #[test]
    fn a_volume_that_changes_all_the_time_never_hides_that_somebody_listens() {
        for light in [Light::Armed, Light::Listening] {
            let mut shown = 50.0;
            // Ten seconds in which somebody turns it from silent to loud and back, over and over.
            for tick in 0..300 {
                let target = if tick / 5 % 2 == 0 { 0.0 } else { 100.0 };
                shown = next_volume_light(shown, target, tick % 2 == 0);
                for (brightness, fade) in [(100, 1.0), (100, 0.0), (0, 1.0)] {
                    let mut frame = render_volume_arc_smooth(shown, brightness, fade);
                    keep_light(&mut frame, light);
                    assert_eq!(frame[36..], [0, 40, 64], "{light:?} at {shown}");
                }
            }
        }
        // Nothing else claims that somebody listens.
        let volume = render_volume_arc_smooth(50.0, 100, 1.0);
        for light in [Light::Dark, Light::Thinking, Light::Speaking] {
            let mut frame = volume;
            keep_light(&mut frame, light);
            assert_eq!(frame, volume);
        }
    }

    #[test]
    fn the_lights_page_works_while_somebody_listens_and_never_hides_it() {
        assert!(!Light::Armed.fills_ring());
        let blue = LedFrame {
            colors: [(0, 0, 255); 13],
            duration_ms: 50,
        };
        let (r, g, b) = (0, 0, 255);
        for animation in [
            LedAnimation::Off,
            LedAnimation::Solid { r, g, b },
            LedAnimation::Breathe {
                r,
                g,
                b,
                period_ms: 900,
            },
            LedAnimation::Spin { r, g, b, speed: 3 },
            LedAnimation::Pulse { r, g, b },
            LedAnimation::BootSurge,
            LedAnimation::SafeMode,
            LedAnimation::Custom { frames: vec![blue] },
        ] {
            for frame_num in 0..90 {
                let wanted = render_frame(&animation, frame_num, 100);
                let mut frame = wanted;
                keep_light(&mut frame, Light::Armed);
                assert_eq!(frame[..36], wanted[..36], "{animation:?}");
                assert_eq!(frame[36..], [0, 40, 64], "{animation:?}");
            }
        }
    }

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
    fn volume_light_keeps_up_with_a_hand_and_glides_for_a_jump() {
        const ONE_LED: f32 = 100.0 / 12.0;

        // A quick turn, as measured on a speaker: 10 % in every report, one report every
        // three frames. The light is there before the next report.
        let (mut shown, mut target) = (20.0, 20.0);
        for _ in 0..7 {
            target += 10.0;
            for _ in 0..3 {
                shown = next_volume_light(shown, target, true);
            }
            assert!(
                (target - shown).abs() < ONE_LED / 10.0,
                "{shown} of {target}"
            );
        }

        // A jump from the dashboard takes several small steps and never goes too far.
        let (mut shown, mut frames) = (10.0, 0);
        while shown < 90.0 {
            let next = next_volume_light(shown, 90.0, false);
            assert!(next > shown && next <= 90.0);
            assert!(next - shown <= 80.0 * GLIDE + 0.01);
            shown = next;
            frames += 1;
        }
        assert!((8..=20).contains(&frames), "{frames} frames");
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

    #[test]
    fn a_muted_microphone_shows_with_and_without_harmans_file() {
        let dir = std::env::temp_dir().join(format!("encore-lights-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bright = [0xB5, 0x03, 0x03].repeat(LED_COUNT);
        std::fs::write(dir.join("L_302_d_wifisetup.bin"), &bright).unwrap();

        // Harman's last firmware has no file for it. The light is there, and it is dim.
        let cache = AnimationCache::load(&dir);
        let drawn = cache.get(MIC_OFF).unwrap().clone();
        assert_eq!(drawn.len(), 1);
        for led in drawn[0].chunks_exact(3) {
            assert!((40..=64).contains(&led[0]) && led[1] < 5 && led[2] < 5);
        }

        // An older one has. The light is the same, and nothing else gets dimmer.
        std::fs::write(dir.join("L_301_d_micoff.bin"), &bright).unwrap();
        let cache = AnimationCache::load(&dir);
        assert_eq!(cache.get(MIC_OFF).unwrap(), &drawn);
        assert_eq!(cache.get("L_302_d_wifisetup").unwrap()[0].to_vec(), bright);
        std::fs::remove_dir_all(&dir).ok();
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
}
