//! Feeds a live stream, such as a phone's, into the mixer at a steady distance.
//!
//! The sound arrives in bursts and with gaps, and by the sender's clock. So there is always a bit of
//! it waiting, the target. That rides out what the radio does, and it is also how far the sound is
//! behind the picture of a video, so it must neither run out nor grow:
//!
//! - **Small differences** are evened out by playing a little faster or slower
//!   ([`LatencyServo`]).
//! - **Far too much** is dropped until the target is reached.
//! - **Nothing left**, as at the start and after a hole in the radio, takes a pause. What arrives is
//!   held back for as long as the target, and then all goes on from there. Without that, there would
//!   be nothing to ride out the next small delay with, and each of them would be heard.
//!
//! After a hole, the sender often makes up for lost time. All of that arrives during the pause, and
//! only the latest of it is played. So there is one gap, and not another jump after it.

use super::mixer::MixerSlot;
use super::resample::{AdaptiveResampler, LatencyServo, ServoVerdict};
use super::{MIXER_RATE, PERIOD_FRAMES};
use std::time::{Duration, Instant};

/// The mixer takes nothing from a source that has less than this.
const EMPTY: usize = PERIOD_FRAMES as usize * 2;
/// Interleaved stereo samples per millisecond.
const SAMPLES_PER_MS: usize = MIXER_RATE as usize * 2 / 1000;
/// A pause never lasts longer, however much the sender has to catch up on.
const LONGEST_PAUSE: Duration = Duration::from_millis(500);
/// This much more than the target may be left after a pause. It is played a little faster then.
const SPARE: usize = 30 * SAMPLES_PER_MS;
/// The sound comes back within this time, so that it doesn't click.
const FADE_FRAMES: usize = MIXER_RATE as usize / 200;

/// What has become of a piece of sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fed {
    Queued,
    /// Held back during a pause. The number counts the pauses after the one at the start, if this
    /// has just begun one.
    Held(Option<u64>),
    /// Dropped, because too much is waiting.
    Skipped,
}

struct Pause {
    began: Instant,
    /// What has `arrived` since then tells whether the sender is still catching up.
    counting_since: Instant,
    arrived: usize,
    last: Instant,
}

pub struct Feed {
    target: usize,
    /// The sender's sample rate.
    rate: u32,
    resampler: AdaptiveResampler,
    servo: LatencyServo,
    pause: Option<Pause>,
    held: Vec<i32>,
    scratch: Vec<i32>,
    /// How often it has run out, not counting the start.
    gaps: u64,
    has_started: bool,
}

impl Feed {
    pub fn new(target_ms: u32) -> Feed {
        Feed {
            target: target_ms as usize * SAMPLES_PER_MS,
            rate: 0,
            resampler: AdaptiveResampler::new(MIXER_RATE, MIXER_RATE),
            servo: LatencyServo::new(target_ms),
            pause: None,
            held: Vec::new(),
            scratch: Vec::new(),
            gaps: 0,
            has_started: false,
        }
    }

    /// Takes the next piece, stereo at `rate`, which may change at any time.
    pub fn feed(&mut self, slot: &MixerSlot, rate: u32, pcm: &[i32], now: Instant) -> Fed {
        if rate != self.rate {
            self.rate = rate;
            self.resampler = AdaptiveResampler::new(rate, MIXER_RATE);
        }
        // What was held back before a long silence belongs to a sound that is over.
        let is_over = |p: &Pause| now.saturating_duration_since(p.last) > LONGEST_PAUSE;
        self.pause.take_if(|pause| is_over(pause));
        let begins = self.pause.is_none() && slot.available() < EMPTY;
        if begins {
            self.gaps += u64::from(self.has_started);
            self.has_started = true;
            self.held.clear();
            self.servo.reset();
            self.resampler.set_correction_ppm(0.0);
            self.pause = Some(Pause {
                began: now,
                counting_since: now,
                arrived: 0,
                last: now,
            });
        }
        if self.pause.is_some() {
            self.hold(slot, pcm, now);
            return Fed::Held(begins.then_some(self.gaps));
        }
        match self.servo.update(slot.available()) {
            ServoVerdict::Skip => Fed::Skipped,
            ServoVerdict::Correct(ppm) => {
                self.resampler.set_correction_ppm(ppm);
                self.scratch.clear();
                self.resampler.process(pcm, &mut self.scratch);
                slot.push(&self.scratch);
                Fed::Queued
            }
        }
    }

    fn hold(&mut self, slot: &MixerSlot, pcm: &[i32], now: Instant) {
        let Some(pause) = &mut self.pause else {
            return;
        };
        let before = self.held.len();
        self.resampler.process(pcm, &mut self.held);
        pause.arrived += self.held.len() - before;
        pause.last = now;

        let counted = now.saturating_duration_since(pause.counting_since);
        let counted = counted.as_micros() as usize * SAMPLES_PER_MS / 1000;
        if counted < self.target {
            return;
        }
        let is_catching_up = pause.arrived > counted * 3 / 2;
        if is_catching_up && now.saturating_duration_since(pause.began) < LONGEST_PAUSE {
            (pause.counting_since, pause.arrived) = (now, 0);
            return;
        }
        self.pause = None;

        // Go on with what is the latest by now, or wait a little longer if it isn't enough.
        let waiting = self.held.len();
        if waiting > self.target + SPARE {
            self.held.drain(..waiting - self.target);
        }
        for (i, frame) in self.held.chunks_mut(2).take(FADE_FRAMES).enumerate() {
            for sample in frame {
                *sample = (*sample as i64 * i as i64 / FADE_FRAMES as i64) as i32;
            }
        }
        // The rest of the last piece is too short to be played, and would come too late now.
        slot.clear();
        self.scratch.clear();
        self.scratch.resize(self.target.saturating_sub(waiting), 0);
        slot.push(&self.scratch);
        slot.push(&self.held);
        self.held.clear();
    }

    /// Smoothed distance in milliseconds.
    pub fn latency_ms(&self) -> u32 {
        self.servo.latency_ms()
    }

    /// How many pieces were dropped so far.
    pub fn skipped(&self) -> u64 {
        self.servo.skipped_chunks
    }

    pub fn gaps(&self) -> u64 {
        self.gaps
    }
}

#[cfg(test)]
mod tests {
    use super::super::mixer::mix;
    use super::*;
    use std::sync::Arc;

    const TARGET_MS: usize = 100;

    /// A sender, the speaker, and the time.
    struct Room {
        slot: Arc<MixerSlot>,
        feed: Feed,
        start: Instant,
        rate: u32,
        /// Microseconds since the start.
        now: u64,
        next_period: u64,
        /// Frames sent so far.
        sent: u64,
        heard: Vec<i32>,
        /// The least and the most that was waiting after each piece.
        fill: Vec<(u64, usize)>,
    }

    impl Room {
        fn new(rate: u32) -> Room {
            let slot = MixerSlot::new();
            slot.set_active(true);
            Room {
                slot,
                feed: Feed::new(TARGET_MS as u32),
                start: Instant::now(),
                rate,
                now: 0,
                next_period: 0,
                sent: 0,
                heard: Vec::new(),
                fill: Vec::new(),
            }
        }

        /// The speaker plays on until `until`, in microseconds.
        fn play(&mut self, until: u64) {
            while self.next_period < until {
                let mut out = vec![0; EMPTY];
                mix(std::slice::from_ref(&self.slot), 1 << 16, &mut out);
                self.heard.extend(out.iter().step_by(2));
                self.next_period += PERIOD_FRAMES as u64 * 1_000_000 / u64::from(MIXER_RATE);
            }
            self.now = until;
        }

        /// `ms` of a tone of 1 kHz arrive at once, in pieces of 128 frames like SBC.
        fn send(&mut self, ms: u64) {
            let frames = u64::from(self.rate) * ms / 1000;
            let pcm: Vec<i32> = (self.sent..self.sent + frames)
                .flat_map(|i| {
                    let t = i as f64 / f64::from(self.rate);
                    let s = (t * 1000.0 * std::f64::consts::TAU).sin() * 1e9;
                    [s as i32; 2]
                })
                .collect();
            self.sent += frames;
            for piece in pcm.chunks(256) {
                let now = self.start + Duration::from_micros(self.now);
                self.feed.feed(&self.slot, self.rate, piece, now);
                self.fill
                    .push((self.now, self.slot.available() / SAMPLES_PER_MS));
            }
        }

        /// The sender works as usual: `burst` ms of sound every `burst` ms.
        fn stream(&mut self, ms: u64, burst: u64) {
            for _ in 0..ms / burst {
                self.send(burst);
                self.play(self.now + burst * 1000);
            }
        }

        /// Silences of more than 2 ms after the sound has first been heard: where, and how long,
        /// in milliseconds.
        fn silences(&self) -> Vec<(usize, usize)> {
            let first = self.heard.iter().position(|s| *s != 0).unwrap();
            let (mut found, mut since) = (vec![], None);
            for (i, sample) in self.heard.iter().enumerate().skip(first) {
                if *sample == 0 {
                    since = since.or(Some(i));
                } else if let Some(start) = since.take() {
                    if i - start > 96 {
                        found.push((start / 48, (i - start) / 48));
                    }
                }
            }
            found
        }

        /// The least and the most that was waiting between two times in ms.
        fn waiting(&self, from: u64, to: u64) -> (usize, usize) {
            let time = from * 1000..to * 1000;
            let fill = self.fill.iter().filter(|(at, _)| time.contains(at));
            let fill: Vec<usize> = fill.map(|(_, fill)| *fill).collect();
            (*fill.iter().min().unwrap(), *fill.iter().max().unwrap())
        }
    }

    #[test]
    fn any_rate_keeps_its_pitch_and_its_length() {
        for rate in [16_000, 32_000, 44_100, 48_000] {
            let mut room = Room::new(rate);
            room.stream(10_000, 20);
            room.play(room.now + 1_000_000);
            assert_eq!(room.silences(), [], "{rate}");
            let first = room.heard.iter().position(|s| *s != 0).unwrap();
            let last = room.heard.iter().rposition(|s| *s != 0).unwrap();
            let tone = &room.heard[first..=last];
            let seconds = tone.len() as f64 / 48_000.0;
            assert!((9.9..=10.05).contains(&seconds), "{rate}: {seconds} s");
            let waves = tone.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
            let pitch = waves as f64 / seconds;
            assert!((995.0..=1005.0).contains(&pitch), "{rate}: {pitch} Hz");
        }
    }

    #[test]
    fn the_target_is_there_from_the_start() {
        for burst in [5, 20, 40, 80, 100] {
            let mut room = Room::new(44_100);
            room.stream(10_000, burst);
            assert_eq!(room.silences(), [], "{burst}");
            assert_eq!(room.feed.gaps(), 0, "{burst}");
            assert_eq!(room.feed.skipped(), 0, "{burst}");
            let begins = room.heard.iter().position(|s| *s != 0).unwrap() / 48;
            assert!((95..=210).contains(&begins), "{burst}: after {begins} ms");
        }
    }

    #[test]
    fn a_hole_in_the_radio_is_one_gap() {
        // The sender makes up for all of it at once, for some of it, or for nothing.
        for made_up in [400, 200, 0] {
            for burst in [10, 20, 60] {
                let case = format!("{made_up} ms made up, bursts of {burst} ms");
                let mut room = Room::new(48_000);
                room.stream(6_000, burst);
                let hole = room.now / 1000;
                room.play(room.now + 400_000);
                if made_up > 0 {
                    room.send(made_up);
                }
                room.stream(6_000, burst);

                let silences = room.silences();
                assert_eq!(silences.len(), 1, "{case}: {silences:?}");
                let (_, length) = silences[0];
                assert!((300..=620).contains(&length), "{case}: {length} ms");
                assert_eq!(room.feed.gaps(), 1, "{case}");
                assert_eq!(room.feed.skipped(), 0, "{case}: no jump after it");
                let (least, most) = room.waiting(hole + 1_000, hole + 2_000);
                let most_expected = TARGET_MS + 40 + 2 * burst as usize;
                assert!(least >= TARGET_MS - burst as usize, "{case}: {least} ms");
                assert!(most <= most_expected, "{case}: {most} ms");
            }
        }
    }

    #[test]
    fn whoever_catches_up_slowly_does_not_stay_behind() {
        let mut room = Room::new(44_100);
        room.stream(6_000, 20);
        room.play(room.now + 400_000);
        // Twice as fast as usual, until all of it is there.
        for _ in 0..40 {
            room.send(20);
            room.play(room.now + 10_000);
        }
        let caught_up = room.now / 1000;
        room.stream(3_000, 20);
        assert_eq!(room.silences().len(), 1, "{:?}", room.silences());
        assert_eq!((room.feed.gaps(), room.feed.skipped()), (1, 0));
        let (least, most) = room.waiting(caught_up + 200, caught_up + 2_000);
        assert!(
            least >= TARGET_MS - 20 && most <= TARGET_MS + 80,
            "{least} to {most} ms"
        );
    }

    #[test]
    fn short_delays_are_not_heard() {
        let mut room = Room::new(44_100);
        room.stream(2_000, 20);
        for _ in 0..20 {
            // It is late, and then all of it comes.
            room.play(room.now + 60_000);
            room.send(60);
            room.stream(400, 20);
        }
        assert_eq!((room.silences(), room.feed.gaps()), (vec![], 0));
        assert_eq!(room.feed.skipped(), 0);
    }

    #[test]
    fn a_sender_far_ahead_does_not_empty_the_buffer() {
        // As in the report: 350 ms were waiting instead of 100, and then almost nothing.
        for burst in [10, 20, 60] {
            let mut room = Room::new(44_100);
            room.stream(6_000, burst);
            room.send(300);
            let jump = room.now / 1000;
            room.stream(10_000, burst);
            assert!(room.feed.skipped() > 0, "{burst}");
            assert_eq!((room.silences(), room.feed.gaps()), (vec![], 0), "{burst}");
            let (least, most) = room.waiting(jump + 1_000, jump + 10_000);
            assert!(least >= TARGET_MS - 25, "{burst}: {least} ms");
            assert!(
                most <= TARGET_MS + 40 + 2 * burst as usize,
                "{burst}: {most} ms"
            );
        }
    }

    #[test]
    fn a_sound_that_was_too_short_does_not_come_back_later() {
        let mut room = Room::new(48_000);
        room.send(40);
        room.play(5_000_000);
        room.stream(1_000, 20);
        assert!(room.waiting(5_100, 5_900).1 <= TARGET_MS + 40);
        let first = room.heard.iter().position(|s| *s != 0).unwrap() / 48;
        assert!(first >= 5_095, "after {first} ms");
    }

    #[test]
    fn a_new_rate_changes_neither_pitch_nor_distance() {
        let mut room = Room::new(44_100);
        room.stream(3_000, 20);
        let changed = room.heard.len();
        (room.rate, room.sent) = (48_000, 0);
        room.stream(3_000, 20);
        assert_eq!((room.silences(), room.feed.gaps()), (vec![], 0));
        let tone = &room.heard[changed + 48 * 200..];
        let waves = tone.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
        let pitch = waves as f64 * 48_000.0 / tone.len() as f64;
        assert!((990.0..=1010.0).contains(&pitch), "{pitch} Hz");
    }
}
