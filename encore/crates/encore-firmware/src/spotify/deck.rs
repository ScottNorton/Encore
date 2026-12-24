//! Soloist's sound on its way to the mixer, and how much of it has been heard.
//!
//! A [`Deck`] is one stream Soloist has open. It converts what comes in to the mixer's format,
//! keeps the mixer supplied a quarter of a second ahead, and works out from what the mixer has
//! taken how much has reached the ear. Soloist steers by that number, so it has to be right to
//! the last frame (see `encore_audio_link::clock`).
//!
//! Usually there is one. When the next track has another sample rate, a second may open before
//! the first has finished, and [`Decks`] lets them take turns.
//!
//! There are no system calls in here. The caller passes in the time.

use crate::audio::mixer::MixerSlot;
use crate::audio::polyphase::Polyphase;
use crate::audio::{MIXER_RATE, PERIODS, PERIOD_FRAMES};
use encore_audio_link::wire::{Format, ToEncore, ToLibrary, SAMPLE};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

/// Time from the mixer to the ear.
const OUTPUT: Duration =
    Duration::from_millis(PERIODS as u64 * PERIOD_FRAMES as u64 * 1000 / MIXER_RATE as u64);

const fn samples(ms: usize) -> usize {
    MIXER_RATE as usize / 1000 * ms * 2
}

/// Sound given to the mixer ahead of time. What waits behind it can still be dropped at once.
const AHEAD: usize = samples(250);
/// Sound to collect before starting, so that the start isn't followed by a gap.
const PRIME: usize = samples(100);
/// Start with less than that after this long. A short sound may be all there is.
const PRIME_WAIT: Duration = Duration::from_millis(80);
/// Without new sound for this long, what is left is all there is.
const DRY: Duration = Duration::from_millis(25);
/// After this long without sound, the speaker may go to sleep.
const ASLEEP: Duration = Duration::from_secs(2);
/// Time for the mixer to fade out before the source counts as silent.
const FADE: Duration = Duration::from_millis(100);
/// The library never sends this far ahead. Whoever does isn't the library.
const MOST: usize = samples(20_000);
const PERIOD: usize = PERIOD_FRAMES as usize * 2;
/// How often to report while playing.
const REPORT: Duration = Duration::from_millis(20);
/// While another source has its turn there is nothing new, but the library has to know that, or
/// Soloist would think that its sound goes on.
const REPEAT: Duration = Duration::from_millis(100);

/// Two frame counts that belong together: one of the mixer's, one of Soloist's.
#[derive(Clone, Copy)]
struct Mark {
    mixed: u64,
    received: u64,
}

const START: Mark = Mark {
    mixed: 0,
    received: 0,
};

struct Deck {
    slot: Arc<MixerSlot>,
    /// Whether the slot is this deck's to use. Only one at a time.
    on_air: bool,
    format: Format,
    convert: Polyphase,
    corked: bool,
    epoch: u32,
    /// Converted sound the mixer hasn't been given yet.
    waiting: VecDeque<i32>,
    /// Frames from Soloist since the last flush.
    received: u64,
    /// Frames given to the mixer since the last flush, silence included.
    given: u64,
    /// Where silence was added. In between, both sides advance at their own rate.
    marks: VecDeque<Mark>,
    /// When the mixer had taken how much, for as long as it is on its way to the ear.
    taken: VecDeque<(Duration, u64)>,
    heard: u64,
    /// What came in has been completed with silence.
    rounded_off: bool,
    playing: bool,
    /// When sound last came in, and when the current wait for more began.
    last_sound: Duration,
    waiting_since: Option<Duration>,
    corked_at: Option<Duration>,
    reported: Option<(Duration, ToLibrary)>,
    answer_now: bool,
}

/// A stream that breaks the rules is closed.
#[derive(Debug, PartialEq, Eq)]
pub struct Misbehaved(pub &'static str);

impl Deck {
    fn new(slot: Arc<MixerSlot>, format: Format, corked: bool, now: Duration) -> Deck {
        Deck {
            slot,
            on_air: false,
            format,
            convert: Polyphase::new(format.rate, MIXER_RATE),
            corked,
            epoch: 0,
            waiting: VecDeque::new(),
            received: 0,
            given: 0,
            marks: VecDeque::from([START]),
            taken: VecDeque::new(),
            heard: 0,
            rounded_off: true,
            playing: false,
            last_sound: now,
            waiting_since: None,
            corked_at: None,
            reported: None,
            answer_now: true,
        }
    }

    /// Whether anything can change without a new message.
    fn is_busy(&self) -> bool {
        self.playing || (!self.corked && self.heard < self.received)
    }

    fn wants_air(&self) -> bool {
        // The converter may still hold all there is of a very short sound.
        let nothing_left = self.waiting.is_empty() && self.rounded_off;
        !(self.corked || nothing_left)
    }

    /// Whether another deck may have the slot now.
    fn may_leave(&self) -> bool {
        !self.playing && !self.wants_air() || self.waiting.is_empty() && self.heard == self.received
    }

    fn go_on_air(&mut self) {
        self.slot.clear();
        self.slot.set_paused(self.corked);
        self.on_air = true;
    }

    /// What the mixer hasn't taken yet is lost, and counts as taken.
    fn leave_air(&mut self) {
        if self.on_air {
            self.set_playing(false);
            self.slot.clear();
            self.on_air = false;
        }
    }

    /// Samples of this deck that the mixer has yet to take.
    fn in_slot(&self) -> usize {
        if self.on_air {
            self.slot.available()
        } else {
            0
        }
    }

    fn take(&mut self, message: ToEncore<'_>, now: Duration) -> Result<(), Misbehaved> {
        match message {
            ToEncore::Open { .. } => return Err(Misbehaved("opened twice")),
            ToEncore::Audio(data) => self.sound(data, now)?,
            ToEncore::Cork(corked) => {
                self.corked = corked;
                self.corked_at = corked.then_some(now);
                self.waiting_since = None;
                if self.on_air {
                    self.slot.set_paused(corked);
                }
                self.answer_now = true;
            }
            ToEncore::Flush { epoch } => {
                if self.on_air {
                    self.slot.clear();
                }
                self.convert.reset();
                self.waiting = VecDeque::new(); // gives the memory back too
                self.received = 0;
                self.given = 0;
                self.marks = VecDeque::from([START]);
                self.taken.clear();
                self.heard = 0;
                self.rounded_off = true;
                self.waiting_since = None;
                self.epoch = epoch;
                self.answer_now = true;
            }
        }
        Ok(())
    }

    fn sound(&mut self, data: &[u8], now: Duration) -> Result<(), Misbehaved> {
        if !data.len().is_multiple_of(self.format.frame()) {
            return Err(Misbehaved("sent part of a frame"));
        }
        if self.waiting.len() > MOST {
            return Err(Misbehaved("sent far more than was asked for"));
        }
        let mono = self.format.channels == 1;
        let one = |b: &[u8]| f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let frames = data.chunks_exact(self.format.frame()).map(|f| {
            let left = one(f);
            (left, if mono { left } else { one(&f[SAMPLE..]) })
        });
        self.convert.process(frames, &mut self.waiting);
        self.received += (data.len() / self.format.frame()) as u64;
        self.last_sound = now;
        self.rounded_off = false;
        Ok(())
    }

    /// Moves everything along and returns a report for Soloist, if one is due.
    fn tick(&mut self, now: Duration) -> Option<ToLibrary> {
        if self.on_air {
            self.round_off(now);
            self.give(AHEAD.saturating_sub(self.in_slot()));
            self.start_or_stop(now);
        }
        self.listen(now);
        self.report(now)
    }

    /// The mixer only takes whole periods, and the converter holds on to the last few frames.
    /// Once nothing more is coming, silence pushes the rest through.
    fn round_off(&mut self, now: Duration) {
        if self.rounded_off || self.corked || now < self.last_sound + DRY {
            return;
        }
        if self.waiting.len() + self.in_slot() >= PERIOD {
            return;
        }
        let tail = self.convert.tail();
        self.convert
            .process((0..tail).map(|_| (0.0, 0.0)), &mut self.waiting);
        let in_slot = self.in_slot();
        let whole = (self.waiting.len() + in_slot).next_multiple_of(PERIOD);
        self.waiting.resize(whole - in_slot, 0);
        self.give(whole);
        self.marks.push_back(Mark {
            mixed: self.given,
            received: self.received,
        });
        self.rounded_off = true;
    }

    fn give(&mut self, most: usize) {
        let n = self.waiting.len().min(most) & !1;
        let mut given = 0;
        while given < n {
            let (first, _) = self.waiting.as_slices();
            let part = &first[..first.len().min(n - given)];
            // The two halves of the queue may split a frame. The mixer doesn't mind, but this
            // side counts frames, so the count waits for both.
            let pushed = self.slot.push(part);
            self.waiting.drain(..pushed);
            given += pushed;
            if pushed == 0 {
                break;
            }
        }
        self.given += (given / 2) as u64;
    }

    fn start_or_stop(&mut self, now: Duration) {
        let ready = self.waiting.len() + self.in_slot();
        if self.corked {
            let faded = self.corked_at.is_none_or(|t| now >= t + FADE);
            if self.playing && faded {
                self.set_playing(false);
            }
        } else if self.playing {
            if ready == 0 && now >= self.last_sound + ASLEEP {
                self.set_playing(false);
            }
        } else if ready > 0 {
            let since = *self.waiting_since.get_or_insert(now);
            if ready >= PRIME || now >= since + PRIME_WAIT {
                self.waiting_since = None;
                self.set_playing(true);
            }
        }
    }

    fn set_playing(&mut self, playing: bool) {
        self.playing = playing;
        self.slot.set_active(playing);
    }

    /// Works out what has reached the ear by now.
    fn listen(&mut self, now: Duration) {
        let taken = self.given.saturating_sub((self.in_slot() / 2) as u64);
        if self.taken.back().is_none_or(|(_, t)| *t != taken) {
            self.taken.push_back((now, taken));
        }
        let arrived = |(at, _): &(Duration, u64)| *at + OUTPUT <= now;
        while self.taken.len() > 1 && arrived(&self.taken[1]) {
            self.taken.pop_front();
        }
        let Some((_, mixed)) = self.taken.front().copied().filter(|t| arrived(t)) else {
            return;
        };
        while self.marks.len() > 1 && self.marks[1].mixed <= mixed {
            self.marks.pop_front();
        }
        let from = self.marks[0];
        let end = self.marks.get(1).map_or(self.received, |m| m.received);
        let frames = (mixed.saturating_sub(from.mixed)) as u128 * self.format.rate as u128
            / MIXER_RATE as u128;
        let heard = (from.received + frames as u64).min(end);
        self.heard = self.heard.max(heard);
    }

    fn report(&mut self, now: Duration) -> Option<ToLibrary> {
        let news = ToLibrary::Played {
            epoch: self.epoch,
            frames: self.heard,
        };
        let waits = !self.corked && self.heard < self.received;
        let due = match self.reported {
            _ if self.answer_now => true,
            Some((at, last)) if news != last => now >= at + REPORT,
            Some((at, _)) => waits && now >= at + REPEAT,
            None => true,
        };
        if !due {
            return None;
        }
        self.answer_now = false;
        self.reported = Some((now, news));
        Some(news)
    }
}

/// All streams Soloist has open, by a key of the caller's choice.
pub struct Decks<K> {
    slot: Arc<MixerSlot>,
    all: Vec<(K, Deck)>,
}

impl<K: Copy + PartialEq> Decks<K> {
    pub fn new(slot: Arc<MixerSlot>) -> Decks<K> {
        slot.set_active(false);
        slot.clear();
        Decks {
            slot,
            all: Vec::new(),
        }
    }

    pub fn open(&mut self, key: K, format: Format, corked: bool, now: Duration) {
        let deck = Deck::new(self.slot.clone(), format, corked, now);
        self.all.push((key, deck));
    }

    pub fn close(&mut self, key: K) {
        self.all.retain_mut(|(k, deck)| {
            if *k == key {
                deck.leave_air();
            }
            *k != key
        });
    }

    pub fn take(&mut self, key: K, message: ToEncore<'_>, now: Duration) -> Result<(), Misbehaved> {
        match self.all.iter_mut().find(|(k, _)| *k == key) {
            Some((_, deck)) => deck.take(message, now),
            None => Err(Misbehaved("not open")),
        }
    }

    /// Moves everything along. Returns the reports that are due.
    pub fn tick(&mut self, now: Duration) -> Vec<(K, ToLibrary)> {
        let taken = self.all.iter().any(|(_, d)| d.on_air && !d.may_leave());
        let next = self
            .all
            .iter()
            .position(|(_, d)| !d.on_air && d.wants_air());
        if let Some(next) = next.filter(|_| !taken) {
            self.all.iter_mut().for_each(|(_, d)| d.leave_air());
            self.all[next].1.go_on_air();
        }
        self.all
            .iter_mut()
            .filter_map(|(k, d)| Some((*k, d.tick(now)?)))
            .collect()
    }

    /// Whether anything can change without a new message.
    pub fn is_busy(&self) -> bool {
        self.all.iter().any(|(_, d)| d.is_busy())
    }

    /// Whether there is sound that should be heard.
    pub fn is_playing(&self) -> bool {
        self.all.iter().any(|(_, d)| d.playing)
    }
}

impl<K> Drop for Decks<K> {
    fn drop(&mut self) {
        self.slot.set_active(false);
        self.slot.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::mixer::mix;

    const CD: Format = Format {
        rate: 44_100,
        channels: 2,
    };
    const TICK: Duration = Duration::from_millis(10);

    /// A speaker in slow motion: decks, a mixer that takes sound at the right pace, and a clock.
    struct Room {
        decks: Decks<u8>,
        slot: Arc<MixerSlot>,
        now: Duration,
        /// Frames the mixer owes for the time that has passed.
        owed: f64,
        out: Vec<i32>,
        epoch: u32,
        heard: u64,
        /// Heard of the second stream, if there is one.
        second: u64,
    }

    impl Room {
        fn new(format: Format, corked: bool) -> Room {
            let slot = MixerSlot::new();
            let mut decks = Decks::new(slot.clone());
            decks.open(1, format, corked, Duration::ZERO);
            Room {
                decks,
                slot,
                now: Duration::ZERO,
                owed: 0.0,
                out: Vec::new(),
                epoch: 0,
                heard: 0,
                second: 0,
            }
        }

        fn deck(&self) -> &Deck {
            &self.decks.all[0].1
        }

        fn play(&mut self, frames: usize) {
            self.play_on(1, frames);
        }

        fn play_on(&mut self, key: u8, frames: usize) {
            let deck = self.decks.all.iter().find(|(k, _)| *k == key).unwrap();
            let one = 0.5f32.to_le_bytes();
            let data = one.repeat(frames * deck.1.format.channels as usize);
            for part in data.chunks(32 * 1024) {
                let m = ToEncore::Audio(part);
                self.decks.take(key, m, self.now).unwrap();
            }
        }

        fn say(&mut self, m: ToEncore<'static>) {
            self.decks.take(1, m, self.now).unwrap();
        }

        /// Lets time pass and checks every report on the way.
        fn wait(&mut self, ms: u64) {
            let end = self.now + Duration::from_millis(ms);
            while self.now < end {
                self.now += TICK;
                self.owed += TICK.as_secs_f64() * MIXER_RATE as f64;
                while self.owed >= PERIOD_FRAMES as f64 {
                    self.owed -= PERIOD_FRAMES as f64;
                    let mut period = [0; PERIOD];
                    mix(std::slice::from_ref(&self.slot), 0, &mut period);
                    self.out.extend(period);
                }
                for (key, ToLibrary::Played { epoch, frames }) in self.decks.tick(self.now) {
                    if key != 1 {
                        self.second = frames;
                        continue;
                    }
                    if epoch == self.epoch {
                        assert!(frames >= self.heard, "went back");
                    }
                    assert!(frames <= self.deck().received, "heard more than was sent");
                    (self.epoch, self.heard) = (epoch, frames);
                }
            }
        }

        /// Frames of sound that came out of the mixer.
        fn sounded(&self) -> usize {
            self.out.chunks(2).filter(|f| f[0] > 1 << 29).count()
        }
    }

    #[test]
    fn opening_is_answered_at_once() {
        let mut decks = Decks::new(MixerSlot::new());
        decks.open('a', CD, true, Duration::ZERO);
        let played = |epoch, frames| vec![('a', ToLibrary::Played { epoch, frames })];
        assert_eq!(decks.tick(Duration::ZERO), played(0, 0));
        assert_eq!(decks.tick(TICK), [], "nothing new");
        decks.take('a', ToEncore::Flush { epoch: 4 }, TICK).unwrap();
        assert_eq!(decks.tick(TICK), played(4, 0));
    }

    #[test]
    fn every_length_is_heard_to_the_last_frame() {
        for rate in [44_100, 48_000, 22_050, 96_000] {
            for frames in [1, 2, 100, 255, 256, 257, 4409, 4410, 44_099, 60_000] {
                let mut room = Room::new(Format { rate, channels: 2 }, false);
                room.play(frames);
                let long_enough = frames as u64 * 1000 / rate as u64 + 350;
                room.wait(long_enough);
                assert_eq!(room.heard, frames as u64, "{frames} frames at {rate}");
                let expected = frames * MIXER_RATE as usize / rate as usize;
                assert!(
                    room.sounded().abs_diff(expected) <= 60,
                    "{frames} at {rate}: {} came out instead of {expected}",
                    room.sounded()
                );
            }
        }
    }

    #[test]
    fn the_position_keeps_pace_with_the_ear() {
        let mut room = Room::new(CD, false);
        room.play(44_100);
        room.wait(600);
        // Started at once, minus the time to the ear.
        let expected = (600 - OUTPUT.as_millis() as u64) * 441 / 10;
        assert!(
            room.heard.abs_diff(expected) < 1500,
            "{} instead of about {expected}",
            room.heard
        );
    }

    #[test]
    fn pausing_keeps_everything_and_resuming_continues() {
        let mut room = Room::new(CD, true);
        room.play(22_050);
        room.wait(500);
        assert_eq!((room.heard, room.sounded()), (0, 0), "still paused");
        assert!(!room.slot.is_active(), "the speaker may sleep");
        room.say(ToEncore::Cork(false));
        room.wait(200);
        room.say(ToEncore::Cork(true));
        room.wait(300);
        let at = room.heard;
        assert!(at > 5_000 && at < 13_000, "{at}");
        assert!(!room.slot.is_active());
        room.wait(1000);
        assert_eq!(room.heard, at, "nothing moves while paused");
        room.say(ToEncore::Cork(false));
        room.wait(700);
        assert_eq!(room.heard, 22_050);
    }

    #[test]
    fn skipping_drops_the_queue_and_starts_from_zero() {
        let mut room = Room::new(CD, false);
        room.play(44_100);
        room.wait(300);
        room.say(ToEncore::Flush { epoch: 1 });
        let before = room.sounded();
        room.play(4_410);
        room.wait(600);
        assert_eq!((room.epoch, room.heard), (1, 4_410));
        let after = room.sounded() - before;
        assert!(after.abs_diff(4_800) <= 60, "only the new sound: {after}");
    }

    #[test]
    fn gaps_do_not_throw_the_position_off() {
        // Twenty times too late with more sound. Each time everything so far is heard exactly.
        let mut room = Room::new(CD, false);
        for i in 1..=20u64 {
            room.play(1_001);
            room.wait(250);
            assert_eq!(room.heard, i * 1_001);
        }
        room.play(44_100);
        room.wait(1500);
        assert_eq!(room.heard, 20 * 1_001 + 44_100);
    }

    #[test]
    fn mono_plays_on_both_sides() {
        let mut room = Room::new(
            Format {
                rate: 48_000,
                channels: 1,
            },
            false,
        );
        room.play(4_800);
        room.wait(500);
        assert_eq!(room.heard, 4_800);
        assert_eq!(room.sounded(), 4_800);
        assert!(room.out.chunks(2).all(|f| f[0] == f[1]));
    }

    #[test]
    fn the_speaker_may_sleep_when_nothing_comes() {
        let mut room = Room::new(CD, false);
        room.play(4_410);
        room.wait(400);
        assert!(room.slot.is_active(), "more may follow");
        room.wait(2_000);
        assert!(!room.slot.is_active());
        room.play(4_410);
        room.wait(400);
        assert_eq!(room.heard, 8_820, "and wakes up again");
    }

    #[test]
    fn another_sound_only_delays_it() {
        let mut room = Room::new(CD, false);
        room.slot.set_exclusive(true);
        room.play(44_100);
        room.wait(200);
        let voice = MixerSlot::new();
        voice.push(&vec![1; PERIOD * 100]);
        voice.set_active(true);
        let mut mixed = 0;
        for _ in 0..100 {
            let mut period = [0; PERIOD];
            mix(&[room.slot.clone(), voice.clone()], 0, &mut period);
            mixed += (period[0] > 1 << 20) as u32;
        }
        assert!(mixed <= 8, "both together for {mixed} periods");
        assert!(room.slot.is_waiting());
        room.wait(1_200);
        assert_eq!(room.heard, 44_100);
    }

    #[test]
    fn the_library_hears_that_nothing_moves_while_another_sound_plays() {
        let mut room = Room::new(CD, false);
        room.play(44_100);
        room.wait(300);
        // The mixer doesn't take anything from here on.
        let mut reports = Vec::new();
        for _ in 0..70 {
            room.now += Duration::from_millis(10);
            let news = room.decks.tick(room.now);
            reports.extend(news.into_iter().map(|(_, m)| (room.now, m)));
        }
        let half = room.now - Duration::from_millis(500);
        let late: Vec<_> = reports.iter().filter(|(at, _)| *at > half).collect();
        assert!((4..=6).contains(&late.len()), "{} reports", late.len());
        assert!(late.iter().all(|(_, m)| *m == late[0].1), "the same place");
    }

    #[test]
    fn streams_take_turns_and_the_first_is_heard_out() {
        let mut room = Room::new(CD, false);
        room.play(22_050);
        room.wait(200);
        let podcast = Format {
            rate: 48_000,
            channels: 2,
        };
        room.decks.open(2, podcast, true, room.now);
        room.play_on(2, 24_000);
        room.wait(100);
        room.decks.take(2, ToEncore::Cork(false), room.now).unwrap();
        room.wait(100);
        assert_eq!(room.second, 0, "waits its turn");
        room.wait(300);
        assert_eq!(room.heard, 22_050, "the first one to the end");
        room.wait(700);
        assert_eq!(room.second, 24_000, "then the second");
        assert!(room.sounded().abs_diff(48_000) <= 100);
        room.decks.close(1);
        assert!(!room.decks.is_busy() || room.decks.is_playing());
        room.decks.close(2);
        assert!(!room.slot.is_active());
    }

    #[test]
    fn a_paused_stream_makes_way() {
        let mut room = Room::new(CD, false);
        room.play(44_100);
        room.wait(300);
        room.say(ToEncore::Cork(true));
        room.decks.open(2, CD, false, room.now);
        room.play_on(2, 4_410);
        room.wait(500);
        assert_eq!(room.second, 4_410);
        room.say(ToEncore::Cork(false));
        room.wait(1_200);
        assert_eq!(room.heard, 44_100, "and still gets to its end");
    }

    #[test]
    fn breaking_the_rules_ends_the_stream() {
        let mut deck = Deck::new(MixerSlot::new(), CD, true, Duration::ZERO);
        let open = ToEncore::Open {
            format: CD,
            corked: true,
        };
        assert!(deck.take(open, TICK).is_err());
        assert!(deck.take(ToEncore::Audio(&[0; 7]), TICK).is_err());
        let sound = [0u8; 32 * 1024];
        let sent = (0..10_000)
            .take_while(|_| deck.take(ToEncore::Audio(&sound), TICK).is_ok())
            .count();
        assert!(sent > 128, "4 MB, which the library may send, is fine");
        assert!(sent < 300, "but memory can't be filled up: {sent}");
    }

    #[test]
    fn closing_leaves_silence() {
        let mut room = Room::new(CD, false);
        room.play(4_410);
        room.wait(20);
        room.wait(80);
        let slot = room.slot.clone();
        assert!(slot.is_active() && slot.available() > 0);
        drop(room);
        assert!(!slot.is_active() && slot.available() == 0);
    }
}
