//! An answer or an announcement on its way to the ear.
//!
//! Home Assistant may send it much faster than it can be heard. It waits here just as it has come,
//! which takes far less room than what the mixer needs, and is only converted while it plays.

use super::speech::pcm_i32_speech_level;
use crate::audio::mixer::MixerSlot;
use crate::audio::resample::AdaptiveResampler;
use crate::audio::{MIXER_RATE, PERIOD_FRAMES};
use anyhow::{ensure, Result};
use std::collections::VecDeque;
use std::time::Duration;

/// How the samples come: 16 bits each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    rate: u32,
    channels: u16,
}

impl Format {
    pub fn new(rate: u64, bytes_per_sample: u64, channels: u64) -> Result<Format> {
        ensure!(
            bytes_per_sample == 2,
            "only samples of 16 bits can be played"
        );
        ensure!(
            (1..=2).contains(&channels),
            "that many channels can't be played"
        );
        ensure!(
            (8_000..=48_000).contains(&rate),
            "at {rate} Hz, it can't be played"
        );
        Ok(Format {
            rate: rate as u32,
            channels: channels as u16,
        })
    }

    fn bytes_per_frame(self) -> usize {
        2 * usize::from(self.channels)
    }

    /// How long this many bytes take.
    pub fn duration(self, bytes: u64) -> Duration {
        let per_second = u64::from(self.rate) * self.bytes_per_frame() as u64;
        Duration::from_millis(bytes * 1000 / per_second)
    }

    fn bytes_in(self, ms: usize) -> usize {
        self.rate as usize * ms / 1000 * self.bytes_per_frame()
    }
}

/// Nobody listens to more than that. It takes up to 23 MB, but 5 MB the way Home Assistant sends it.
const LONGEST_MS: usize = 120_000;
/// How much is converted at a time.
const PIECE_MS: usize = 20;
/// How much the mixer gets ahead, in samples: 150 ms.
const AHEAD: usize = MIXER_RATE as usize * 2 * 150 / 1000;
const PERIOD: usize = PERIOD_FRAMES as usize * 2;

pub struct Reply {
    format: Format,
    waiting: VecDeque<u8>,
    complete: bool,
    had_sound: bool,
    /// The end has been filled up, because the mixer only takes whole periods.
    padded: bool,
    resampler: AdaptiveResampler,
}

impl Reply {
    pub fn new(format: Format) -> Reply {
        Reply {
            format,
            waiting: VecDeque::new(),
            complete: false,
            had_sound: false,
            padded: false,
            resampler: AdaptiveResampler::new(format.rate, MIXER_RATE),
        }
    }

    /// The next piece has arrived. What would be too much is left out.
    pub fn add(&mut self, bytes: &[u8]) {
        let room = self.format.bytes_in(LONGEST_MS) - self.waiting.len();
        self.waiting.extend(&bytes[..bytes.len().min(room)]);
        self.had_sound |= !bytes.is_empty();
    }

    /// There is no more to come.
    pub fn complete(&mut self) {
        self.complete = true;
    }

    pub fn had_sound(&self) -> bool {
        self.had_sound
    }

    /// Whether all of it has arrived and been played.
    pub fn is_over(&self, sound: &MixerSlot) -> bool {
        self.padded && sound.available() < PERIOD
    }

    /// Gives the mixer what it needs next. Returns how loud that is, from 0 to 100.
    pub fn play(&mut self, sound: &MixerSlot) -> Option<u8> {
        let mut level = None;
        while sound.available() < AHEAD {
            let frame = self.format.bytes_per_frame();
            let take = self.format.bytes_in(PIECE_MS).min(self.waiting.len());
            let take = take - take % frame;
            if take == 0 {
                break;
            }
            let bytes: Vec<u8> = self.waiting.drain(..take).collect();
            let mut stereo = Vec::with_capacity(take);
            for frame in bytes.chunks_exact(frame) {
                let sample =
                    |i: usize| i32::from(i16::from_le_bytes([frame[i], frame[i + 1]])) << 16;
                stereo.extend([sample(0), sample(frame.len() - 2)]);
            }
            let mut ready = Vec::new();
            self.resampler.process(&stereo, &mut ready);
            level = Some(pcm_i32_speech_level(&ready));
            sound.push(&ready);
        }
        if self.complete && !self.padded && self.waiting.len() < self.format.bytes_per_frame() {
            self.padded = true;
            let rest = sound.available() % PERIOD;
            sound.push(&vec![0; (PERIOD - rest) % PERIOD]);
        }
        level
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plays all of it, and returns what was heard.
    fn hear(reply: &mut Reply) -> Vec<i32> {
        let (sound, mut all) = (MixerSlot::new(), Vec::new());
        sound.set_active(true);
        while !reply.is_over(&sound) {
            reply.play(&sound);
            assert!(sound.available() <= AHEAD * 2, "the rest has to wait");
            let mut period = vec![0; PERIOD];
            sound.read_add(&mut period);
            all.extend(period);
        }
        all
    }

    #[test]
    fn all_of_it_is_heard_at_the_right_speed() {
        for (rate, channels) in [(22_050, 1), (48_000, 1), (16_000, 2), (48_000, 2)] {
            let mut reply = Reply::new(Format::new(rate, 2, channels).unwrap());
            // Two seconds, and in pieces that don't fit samples.
            let samples = (rate * channels * 2) as usize;
            let bytes: Vec<u8> = (0..samples).flat_map(|_| 8_000i16.to_le_bytes()).collect();
            bytes.chunks(777).for_each(|piece| reply.add(piece));
            reply.complete();
            let heard = hear(&mut reply);
            let loud = heard.iter().filter(|s| **s == 8_000 << 16).count();
            let expected = MIXER_RATE as usize * 2 * 2;
            assert!(loud.abs_diff(expected) < 20, "{rate}, {channels}: {loud}");
            assert!(heard.len() - loud < PERIOD + 20);
        }
    }

    #[test]
    fn left_and_right_stay_apart() {
        let mut reply = Reply::new(Format::new(48_000, 2, 2).unwrap());
        let frame = [1_000i16, -2_000].map(i16::to_le_bytes).concat();
        reply.add(&frame.repeat(1_000));
        reply.complete();
        assert_eq!(hear(&mut reply)[..2], [1_000 << 16, -2_000 << 16]);
    }

    #[test]
    fn nobody_can_fill_the_memory() {
        let mut reply = Reply::new(Format::new(48_000, 2, 2).unwrap());
        for _ in 0..40 {
            reply.add(&vec![0; 1 << 20]);
        }
        assert_eq!(reply.waiting.len(), 23_040_000);
        for (rate, bytes, channels) in [(0, 2, 1), (1, 2, 1), (96_000, 2, 1), (48_000, 4, 1)] {
            assert!(Format::new(rate, bytes, channels).is_err());
        }
        assert!(Format::new(48_000, 2, 0).is_err() && Format::new(48_000, 2, 9).is_err());
    }

    #[test]
    fn an_empty_one_is_over_at_once() {
        let mut reply = Reply::new(Format::new(22_050, 2, 1).unwrap());
        reply.complete();
        assert_eq!(hear(&mut reply), [0; PERIOD]);
    }
}
