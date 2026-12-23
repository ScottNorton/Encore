//! Shared audio, VAD, chime, MAC, and TCP keepalive helpers for voice satellites
//! (ESPHome Native API and Wyoming).

use crate::audio::resample::resample_linear;
use std::collections::VecDeque;

/// Mixer output sample rate (stereo S32_LE, matching `audio::subsystem`).
pub const MIXER_RATE: u32 = 48_000;

/// Microphone capture sample rate (mono S16_LE from the SHARC DSP beamformer).
pub const MIC_RATE: u32 = 16_000;

/// Maximum buffered TTS/announcement audio in the playback queue: 120 seconds at
/// 48 kHz stereo `i32` (48,000 * 2 * 120 = 11,520,000 samples ≈ 44 MiB worst case).
pub const MAX_TTS_QUEUE_SAMPLES: usize = 48_000 * 2 * 120;

/// Normalize persisted LED style to `"stock"` or `"classic"` (accepting legacy `"cortana"`).
pub fn normalize_led_style(style: &str) -> String {
    if style.eq_ignore_ascii_case("classic") || style.eq_ignore_ascii_case("cortana") {
        "classic".to_string()
    } else {
        "stock".to_string()
    }
}

/// Pure-Rust energy-based local Voice Activity Detector (VAD) with a ~500 ms
/// pre-roll ring buffer and 1.5 s hangover.
///
/// When enabled (default), silences LAN streaming while the room is quiet and
/// flushes the pre-roll buffer on speech onset so wake-word detection in Home
/// Assistant does not clip the first syllable.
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

        // Adapt noise floor slowly during non-speech.
        self.noise_floor = (self.noise_floor * 0.985 + rms * 0.015).clamp(60.0, 2000.0);

        if self.active {
            if self.hangover_remaining > samples.len() {
                self.hangover_remaining -= samples.len();
                return vec![samples.to_vec()];
            }
            self.hangover_remaining = 0;
            self.active = false;
        }

        // Buffer into pre-roll ring while silent.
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
/// samples (`i16 << 16`) for driving the voice-reactive speaking LED.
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
///
/// Uses a zero-resample fast path when `src_rate == MIXER_RATE` (48 kHz).
pub fn decode_tts_to_mixer_stereo(data: &[u8], src_rate: u32, channels: u16) -> Vec<i32> {
    if data.len() < 2 {
        return Vec::new();
    }
    let src_rate = src_rate.max(8_000);
    let raw: Vec<i16> = data
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();

    if channels >= 2 {
        if src_rate == MIXER_RATE {
            let n = raw.len() & !1;
            return raw[..n].iter().map(|&s| (s as i32) << 16).collect();
        }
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
    } else if src_rate == MIXER_RATE {
        let mut stereo = Vec::with_capacity(raw.len() * 2);
        for &s in &raw {
            let s32 = (s as i32) << 16;
            stereo.push(s32);
            stereo.push(s32);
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

/// Synthesize one 1.5-second stereo 48 kHz S32_LE timer chime cycle:
/// three warm ascending notes (C5 -> E5 -> G5, 120 ms each with smooth attack,
/// exponential decay, and a soft second harmonic) followed by 1.14 s of silence.
pub fn generate_timer_chime_cycle() -> Vec<i32> {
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

/// Synthesize a brief (~280 ms) warm two-note preannounce chime (G5 -> C6)
/// used as a fallback if the HA `media_player` entity is disabled and Home
/// Assistant sends a non-WAV `preannounce.mp3` URL.
pub fn generate_preannounce_chime() -> Vec<i32> {
    const RATE: usize = MIXER_RATE as usize;
    const NOTE_FRAMES: usize = RATE * 10 / 100; // 100 ms per note
    const TAIL_FRAMES: usize = RATE * 8 / 100; // 80 ms fade-out tail
    const TOTAL_FRAMES: usize = NOTE_FRAMES * 2 + TAIL_FRAMES;
    const ATTACK_FRAMES: usize = RATE * 5 / 1000; // 5 ms linear fade-in
    const NOTES_HZ: [f64; 2] = [783.99, 1046.50]; // G5, C6
    const AMP: f64 = 0.28 * 32767.0 * 65536.0;

    let mut out = vec![0i32; TOTAL_FRAMES * 2];
    for (idx, &freq) in NOTES_HZ.iter().enumerate() {
        let start = idx * NOTE_FRAMES;
        let len = if idx == 1 {
            NOTE_FRAMES + TAIL_FRAMES
        } else {
            NOTE_FRAMES
        };
        for i in 0..len {
            let t = i as f64 / RATE as f64;
            let attack = if i < ATTACK_FRAMES {
                i as f64 / ATTACK_FRAMES as f64
            } else {
                1.0
            };
            let decay = (-t * 16.0).exp();
            let wave = (2.0 * std::f64::consts::PI * freq * t).sin()
                + 0.15 * (2.0 * std::f64::consts::PI * freq * 2.0 * t).sin();
            let sample = (wave * (1.0 / 1.15) * attack * decay * AMP) as i32;
            let pos = (start + i) * 2;
            out[pos] = sample;
            out[pos + 1] = sample;
        }
    }
    out
}

/// Enable TCP keepalive on an accepted satellite connection so a silently dead
/// peer is detected by the kernel within ~35 s.
#[cfg(target_os = "linux")]
pub fn set_tcp_keepalive(stream: &tokio::net::TcpStream) {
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

/// Read the `wlan0` MAC address bytes, falling back to a deterministic
/// locally-administered address (`02:45:4E:43:4F:52` = `"ENCOR"`) in
/// non-hardware/test environments.
pub fn read_wlan_mac_bytes() -> [u8; 6] {
    if let Ok(text) = std::fs::read_to_string("/sys/class/net/wlan0/address") {
        if let Some(mac) = parse_mac_address(&text) {
            return mac;
        }
    }
    [0x02, 0x45, 0x4E, 0x43, 0x4F, 0x52]
}

fn parse_mac_address(s: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    if parts.len() != 6 {
        return None;
    }
    let mut mac = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        mac[i] = u8::from_str_radix(part, 16).ok()?;
    }
    if mac.iter().all(|&b| b == 0) {
        return None;
    }
    Some(mac)
}

/// Format MAC bytes as 12 lowercase hex chars with no separators (ESPHome mDNS & ServerHello).
pub fn format_mac_lower_no_sep(mac: &[u8; 6]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

/// Format MAC bytes as 17 uppercase colon-separated chars (ESPHome `DeviceInfoResponse.mac_address`).
pub fn format_mac_upper_colons(mac: &[u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_vad_silences_quiet_audio_and_flushes_preroll_on_speech() {
        let mut vad = LocalVad::new();
        let quiet = vec![40i16; 320];
        assert!(vad.process(&quiet).is_empty());
        assert!(vad.process(&quiet).is_empty());
        assert!(vad.process(&quiet).is_empty());

        let loud = vec![6000i16; 320];
        let emitted = vad.process(&loud);
        assert_eq!(emitted.len(), 4);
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

    #[test]
    fn decode_tts_handles_mono_stereo_and_48k_fast_path() {
        let mut mono_bytes = Vec::new();
        for s in [1000i16, 2000, 3000, 4000] {
            mono_bytes.extend_from_slice(&s.to_le_bytes());
        }
        let out_mono = decode_tts_to_mixer_stereo(&mono_bytes, 24_000, 1);
        assert!(!out_mono.is_empty());
        assert_eq!(out_mono.len() % 2, 0);
        assert_eq!(out_mono[0], out_mono[1]);

        let out_48k = decode_tts_to_mixer_stereo(&mono_bytes, 48_000, 1);
        assert_eq!(out_48k.len(), 8);
        assert_eq!(out_48k[0], 1000 << 16);
        assert_eq!(out_48k[1], 1000 << 16);

        let mut stereo_bytes = Vec::new();
        for (l, r) in [(1000i16, -1000i16), (2000, -2000)] {
            stereo_bytes.extend_from_slice(&l.to_le_bytes());
            stereo_bytes.extend_from_slice(&r.to_le_bytes());
        }
        let out_stereo = decode_tts_to_mixer_stereo(&stereo_bytes, 48_000, 2);
        assert_eq!(out_stereo.len(), 4);
        assert_eq!(out_stereo[0], 1000 << 16);
        assert_eq!(out_stereo[1], (-1000) << 16);
    }

    #[test]
    fn timer_and_preannounce_chimes_produce_expected_stereo_audio() {
        let cycle = generate_timer_chime_cycle();
        assert_eq!(cycle.len(), 48_000 * 3);
        let peak = cycle[..48_000 * 36 / 100 * 2]
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 100_000_000, "chime should be clearly audible");
        assert_eq!(cycle[200], cycle[201]);
        assert!(cycle[48_000 * 2..].iter().all(|&s| s == 0));

        let pre = generate_preannounce_chime();
        assert_eq!(pre.len(), 48_000 * 28 / 100 * 2);
        let pre_peak = pre.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(pre_peak > 50_000_000);
        assert_eq!(pre[100], pre[101]);
    }

    #[test]
    fn mac_formatting_and_led_style_normalization() {
        let mac = parse_mac_address("ac:bc:32:89:0e:a9\n").unwrap();
        assert_eq!(format_mac_lower_no_sep(&mac), "acbc32890ea9");
        assert_eq!(format_mac_upper_colons(&mac), "AC:BC:32:89:0E:A9");
        assert!(parse_mac_address("00:00:00:00:00:00").is_none());
        assert!(parse_mac_address("not-a-mac").is_none());

        assert_eq!(normalize_led_style("stock"), "stock");
        assert_eq!(normalize_led_style("classic"), "classic");
        assert_eq!(normalize_led_style("cortana"), "classic");
        assert_eq!(normalize_led_style("unknown"), "stock");
    }
}
