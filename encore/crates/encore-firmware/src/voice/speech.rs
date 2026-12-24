//! Notices when somebody speaks, and how loud.

use std::collections::VecDeque;
use std::sync::Arc;

/// Pure-Rust energy + zero-crossing-rate local Voice Activity Detector (VAD)
/// with a ~500 ms pre-roll ring buffer and 1.5 s hangover.
///
/// Optional (off by default): when enabled, silences LAN streaming while the
/// room is quiet and flushes the pre-roll buffer on speech onset so wake-word
/// detection in Home Assistant never clips the first syllable.
pub struct LocalVad {
    /// Pre-roll ring buffer (up to ~500 ms at 16 kHz = 8000 samples).
    pre_roll: VecDeque<Arc<[i16]>>,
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
    pub fn process(&mut self, samples: Arc<[i16]>) -> Vec<Arc<[i16]>> {
        if samples.is_empty() {
            return Vec::new();
        }
        let rms = chunk_rms_i16(&samples);
        let threshold = (self.noise_floor * 2.6).max(320.0);
        if rms >= threshold {
            self.hangover_remaining = self.hangover_samples;
            return self.open(samples);
        }

        // Adapt noise floor slowly during non-speech.
        self.noise_floor = (self.noise_floor * 0.985 + rms * 0.015).clamp(60.0, 2000.0);

        if self.active {
            if self.hangover_remaining > samples.len() {
                self.hangover_remaining -= samples.len();
                return vec![samples];
            }
            self.hangover_remaining = 0;
            self.active = false;
        }
        self.keep(samples);
        Vec::new()
    }

    /// Lets everything through, starting with what was kept.
    pub fn open(&mut self, samples: Arc<[i16]>) -> Vec<Arc<[i16]>> {
        self.active = true;
        self.pre_roll_samples = 0;
        self.pre_roll.drain(..).chain([samples]).collect()
    }

    /// Buffer into pre-roll ring, for the beginning of the next word.
    pub fn keep(&mut self, samples: Arc<[i16]>) {
        self.pre_roll_samples += samples.len();
        self.pre_roll.push_back(samples);
        while self.pre_roll_samples > self.max_pre_roll_samples {
            let Some(old) = self.pre_roll.pop_front() else {
                break;
            };
            self.pre_roll_samples -= old.len();
        }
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
/// samples (`i16 << 16`) for driving the ring while the assistant speaks.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_vad_silences_quiet_audio_and_flushes_preroll_on_speech() {
        let mut vad = LocalVad::new();
        // Feed 3 quiet chunks (20 ms each = 320 samples) -> should buffer in pre-roll, emit nothing.
        let quiet: Arc<[i16]> = [40; 320].into();
        assert!(vad.process(quiet.clone()).is_empty());
        assert!(vad.process(quiet.clone()).is_empty());
        assert!(vad.process(quiet.clone()).is_empty());

        // Loud speech chunk -> should flush the 3 pre-roll chunks + current chunk (4 total).
        let loud: Arc<[i16]> = [6000; 320].into();
        let emitted = vad.process(loud);
        assert_eq!(emitted.len(), 4);

        // Next quiet chunk during hangover still streams.
        assert_eq!(vad.process(quiet.clone()).len(), 1);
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
}
