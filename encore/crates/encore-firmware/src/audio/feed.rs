//! Feeds a live stream, such as a phone's, into the mixer at a steady distance.
//!
//! The sound arrives in bursts and with holes, and by the sender's clock. So there is always a bit of
//! it waiting, the target. That rides out what the radio does, and it is also how far the sound is
//! behind the picture of a video.
//!
//! - **Small differences** are evened out by playing a little faster or slower
//!   ([`LatencyServo`]).
//! - **Far too much** is dropped until the target is reached.
//! - **Nothing left**, as at the start and after a long hole in the radio, takes a pause: what arrives
//!   is held back until the target is there again. Without that, there would be nothing to ride out
//!   the next small delay with, and each of them would be heard.
//!
//! After a hole, the sender often makes up for lost time. Then the pause is over almost at once, and
//! more than the target is waiting. That isn't thrown away, but goes down slowly: trouble rarely
//! comes alone, and this carries the sound over the next hole. Going back to the target each time
//! sounds much worse on a disturbed radio, which the tests with random trouble are about.

use super::mixer::MixerSlot;
use super::resample::{AdaptiveResampler, LatencyServo, ServoVerdict};
use super::{MIXER_RATE, PERIOD_FRAMES};
use std::time::{Duration, Instant};

/// The mixer takes nothing from a source that has less than this.
const EMPTY: usize = PERIOD_FRAMES as usize * 2;
/// Interleaved stereo samples per millisecond.
const SAMPLES_PER_MS: usize = MIXER_RATE as usize * 2 / 1000;
/// What was held back this long ago belongs to a sound that is over.
const OVER: Duration = Duration::from_millis(500);
/// If nothing has come for longer than this, the sender has paused, and nothing is wrong.
const PAUSED: Duration = Duration::from_secs(2);
/// The sound comes back within this time, so that it doesn't click.
const FADE_FRAMES: usize = MIXER_RATE as usize / 200;

/// What has become of a piece of sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fed {
    Queued,
    /// Held back until there is enough. The number says how often it has run out so far, if it just
    /// has, in the middle of the sound.
    Held(Option<u64>),
    /// Dropped, because too much is waiting.
    Skipped,
}

pub struct Feed {
    target: usize,
    /// The sender's sample rate.
    rate: u32,
    resampler: AdaptiveResampler,
    servo: LatencyServo,
    /// Not enough is waiting yet, so what arrives goes to `held`.
    is_holding: bool,
    held: Vec<i32>,
    /// When the last piece came.
    last: Option<Instant>,
    scratch: Vec<i32>,
    /// How often it has run out in the middle of the sound.
    gaps: u64,
}

impl Feed {
    pub fn new(target_ms: u32) -> Feed {
        Feed {
            target: target_ms as usize * SAMPLES_PER_MS,
            rate: 0,
            resampler: AdaptiveResampler::new(MIXER_RATE, MIXER_RATE),
            servo: LatencyServo::new(target_ms),
            is_holding: false,
            held: Vec::new(),
            last: None,
            scratch: Vec::new(),
            gaps: 0,
        }
    }

    /// Takes the next piece, stereo at `rate`, which may change at any time.
    pub fn feed(&mut self, slot: &MixerSlot, rate: u32, pcm: &[i32], now: Instant) -> Fed {
        if rate != self.rate {
            self.rate = rate;
            self.resampler = AdaptiveResampler::new(rate, MIXER_RATE);
        }
        let silence = (self.last.replace(now)).map(|last| now.saturating_duration_since(last));
        let mut gap = None;
        if !self.is_holding && slot.available() < EMPTY {
            self.is_holding = true;
            self.held.clear();
            self.resampler.set_correction_ppm(0.0);
            if silence.is_some_and(|silence| silence < PAUSED) {
                self.gaps += 1;
                gap = Some(self.gaps);
            }
        }
        if self.is_holding {
            if silence.is_some_and(|silence| silence > OVER) {
                self.held.clear();
            }
            self.resampler.process(pcm, &mut self.held);
            if self.held.len() >= self.target {
                self.go_on(slot);
            }
            return Fed::Held(gap);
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

    /// Plays all that was held back.
    fn go_on(&mut self, slot: &MixerSlot) {
        for (i, frame) in self.held.chunks_mut(2).take(FADE_FRAMES).enumerate() {
            for sample in frame {
                *sample = (*sample as i64 * i as i64 / FADE_FRAMES as i64) as i32;
            }
        }
        // The rest of the last piece is too short to be played, and would come too late now.
        slot.clear();
        slot.push(&self.held);
        self.held.clear();
        self.servo.reset();
        self.is_holding = false;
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
        for burst in [5, 20, 40, 80] {
            let mut room = Room::new(44_100);
            room.stream(10_000, burst);
            assert_eq!(room.silences(), [], "{burst}");
            assert_eq!(room.feed.gaps(), 0, "{burst}");
            assert_eq!(room.feed.skipped(), 0, "{burst}");
            let begins = room.heard.iter().position(|s| *s != 0).unwrap() / 48;
            assert!(
                (95 - burst as usize..=110).contains(&begins),
                "{burst}: after {begins} ms"
            );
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
                // 100 ms were waiting. The pause only lasts until as much is there again.
                let (_, length) = silences[0];
                let pause = if made_up > 0 {
                    10
                } else {
                    TARGET_MS + 2 * burst as usize
                };
                assert!(
                    (290..=310 + pause + burst as usize).contains(&length),
                    "{case}: {length} ms"
                );
                assert_eq!(room.feed.gaps(), 1, "{case}");
                let (least, most) = room.waiting(hole + 1_000, hole + 2_000);
                assert!(
                    least >= TARGET_MS - 15 - burst as usize,
                    "{case}: {least} ms"
                );
                assert!(
                    most <= TARGET_MS + 250 + 2 * burst as usize,
                    "{case}: {most} ms"
                );
            }
        }
    }

    #[test]
    fn whoever_catches_up_slowly_causes_no_second_gap() {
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
        let (least, most) = room.waiting(caught_up + 200, caught_up + 2_000);
        assert!(least >= TARGET_MS - 20, "{least} ms");
        assert!(most <= TARGET_MS + 290, "{most} ms");
    }

    #[test]
    fn what_comes_on_top_carries_the_sound_over_the_next_hole() {
        let mut room = Room::new(48_000);
        room.stream(3_000, 20);
        for hole in [260, 200, 200, 200] {
            // Each one alone would be too long for the target.
            room.play(room.now + hole * 1000);
            room.send(hole);
            room.stream(2_000, 20);
        }
        assert_eq!(
            (room.silences().len(), room.feed.gaps()),
            (1, 1),
            "only the first"
        );
        // It goes back to the target in the end.
        room.stream(60_000, 20);
        let now = room.now / 1000;
        assert!(room.waiting(now - 1_000, now).1 <= TARGET_MS + 40);
    }

    #[test]
    fn a_pause_is_no_gap() {
        let mut room = Room::new(44_100);
        for pause in [3_000, 60_000] {
            room.stream(2_000, 20);
            room.play(room.now + pause * 1000);
        }
        room.stream(2_000, 20);
        assert_eq!((room.silences().len(), room.feed.gaps()), (2, 0));
    }

    /// Random numbers, the same ones each time.
    struct Dice(u64);

    impl Dice {
        /// Around `mean`: often less, and sometimes a lot more.
        fn throw(&mut self, mean: f64) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            let even = (self.0 >> 11) as f64 / (1u64 << 53) as f64;
            -mean * (1.0 - even).ln()
        }
    }

    /// Four minutes with a radio that is `busy` for some milliseconds, now and then. The sender
    /// keeps what it can't send for up to `patience` ms, and then sends it five times as fast.
    /// Returns the gaps and the milliseconds of silence, per minute.
    fn trouble(every: f64, busy: f64, longest: f64, patience: f64) -> (f64, f64) {
        const MINUTES: u64 = 4;
        const PACKET: u64 = 16;
        let (mut room, mut dice) = (Room::new(48_000), Dice(0x9E37_79B9_7F4A_7C15));
        let mut begins = dice.throw(every);
        let (mut ends, mut free_at) = (begins + dice.throw(busy).min(longest), 0f64);
        for i in 0..MINUTES * 60_000 / PACKET {
            let made = (i * PACKET) as f64;
            let mut at = made.max(free_at);
            while ends <= at {
                begins = ends + dice.throw(every);
                ends = begins + dice.throw(busy).min(longest);
            }
            if at - made > patience {
                room.sent += PACKET * 48; // it is lost
                continue;
            }
            if begins <= at {
                at = ends;
            }
            free_at = at + PACKET as f64 / 5.0;
            room.play((free_at * 1000.0) as u64);
            room.send(PACKET);
        }
        let silences = room.silences();
        let silent: usize = silences.iter().map(|(_, ms)| ms).sum();
        let per_minute = |n: usize| n as f64 / MINUTES as f64;
        (per_minute(silences.len()), per_minute(silent))
    }

    #[test]
    fn a_disturbed_radio_stays_bearable() {
        // Wi-Fi next to it. The sender makes up for everything.
        let (gaps, silent) = trouble(2_000.0, 60.0, 400.0, 400.0);
        assert!(gaps <= 3.5 && silent <= 350.0, "{gaps} gaps, {silent} ms");
        // Far away, and it gives up early.
        let (gaps, silent) = trouble(3_000.0, 150.0, 800.0, 60.0);
        assert!(
            gaps <= 12.0 && silent <= 2_300.0,
            "{gaps} gaps, {silent} ms"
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
        assert!(first >= 5_075, "after {first} ms");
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
