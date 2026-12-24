//! The bell of a timer.

use crate::audio::MIXER_RATE;

/// Synthesize one 1.5-second stereo 48 kHz S32_LE timer chime cycle:
/// three warm ascending notes (C5 → E5 → G5, 120 ms each with smooth attack,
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

#[cfg(test)]
mod tests {
    use super::*;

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
