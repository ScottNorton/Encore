//! Sound for the mixer: replies, and the bell of a timer.

use crate::audio::resample::resample_linear;
use crate::audio::MIXER_RATE;

/// Convert raw S16_LE PCM bytes (mono or stereo) at `src_rate` into 48 kHz
/// stereo `i32` (`i16 << 16`) samples suitable for `MixerSlot`.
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

/// Synthesize one 1.5-second stereo 48 kHz S32_LE timer chime cycle:
/// three warm ascending notes (C5 → E5 → G5, 120 ms each with smooth attack,
/// exponential decay, and a soft second harmonic) followed by 1.14 s of silence.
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
