//! Software audio mixer with lock-free SPSC ring buffers.
//!
//! Each audio source (Spotify, Bluetooth, Wyoming, System) gets a MixerSlot.
//! The mixer thread reads from all active slots, sums the samples, and writes
//! to the ALSA PCM device.

use super::{MIXER_RATE, PERIODS, PERIOD_FRAMES};
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

/// Size of each ring buffer in samples (not frames), which is 2.7 seconds of sound.
/// Large enough for a source to work ahead and ride out busy moments.
///
/// It has to be a power of two. On 32 bit, positions begin anew after half a day of sound, and
/// with any other size, the place in the buffer would jump then.
const RING_SIZE: usize = 1 << 18;
const _: () = assert!(RING_SIZE.is_power_of_two());

/// Per-slot gain is a Q16 fixed-point multiplier applied in `read_add`.
pub const GAIN_SHIFT: u32 = 16;
/// Unity gain (1.0) — the default, applied exactly with no attenuation.
pub const GAIN_UNITY: u32 = 1 << GAIN_SHIFT;
/// Gain change per period while ducking: about 0.25 s for the whole way, so it is click-free.
const DUCK_STEP: u32 = GAIN_UNITY / 48;
/// Gain change per period while a source is being silenced or comes back: about 40 ms.
const HOLD_STEP: u32 = GAIN_UNITY / 8;

/// How long one period is heard.
pub const PERIOD_TIME: Duration = time_of(PERIOD_FRAMES);
/// How long sound takes from the mixer to the ear. The sound card holds that much, because the
/// mixer keeps it full.
pub const TO_THE_EAR: Duration = time_of(PERIOD_FRAMES * PERIODS);

const fn time_of(frames: u32) -> Duration {
    Duration::from_nanos(frames as u64 * 1_000_000_000 / MIXER_RATE as u64)
}

/// The part of a mark that holds a position in the ring. The rest is a time in microseconds.
const PLACE_BITS: u32 = RING_SIZE.trailing_zeros();
const PLACE: u64 = RING_SIZE as u64 - 1;

/// A time as marks hold it. It begins anew every two years, so only differences count.
fn time_in_mark(at: Instant) -> u64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    (at.saturating_duration_since(*START).as_micros() as u64) << PLACE_BITS
}

/// Lock-free single-producer single-consumer ring buffer for i32 audio samples.
///
/// Safety: exactly one producer thread calls `push`, one consumer thread calls
/// `read_add`/`read_copy`. The atomic positions ensure non-overlapping access.
pub struct MixerSlot {
    buf: UnsafeCell<Vec<i32>>,
    read_pos: AtomicUsize,
    write_pos: AtomicUsize,
    /// Everything before this position is skipped. Only ever set to a write position.
    discard_to: AtomicUsize,
    active: AtomicBool,
    /// Q16 gain applied in `read_add` (GAIN_UNITY = passthrough). Used for ducking.
    gain: AtomicU32,
    /// Marks the voice/TTS slot: it is never ducked, and its activity ducks others.
    is_voice: AtomicBool,
    /// Explicit duck request (e.g. while listening after wake word / PTT, before TTS starts).
    duck_requested: AtomicBool,
    /// Paused by its own source: fades out, then keeps what is queued.
    paused: AtomicBool,
    /// Never heard together with another source: fades out and waits while one plays.
    exclusive: AtomicBool,
    /// Whether it is waiting for another source right now.
    waiting: AtomicBool,
    /// When the mixer came last, and how far it had read by then. Both in one number, so that
    /// they always belong together. 0 if nobody knows.
    mark: AtomicU64,
}

// Safety: SPSC discipline — producer and consumer access disjoint regions,
// coordinated by atomic read_pos/write_pos.
unsafe impl Send for MixerSlot {}
unsafe impl Sync for MixerSlot {}

impl MixerSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            buf: UnsafeCell::new(vec![0i32; RING_SIZE]),
            read_pos: AtomicUsize::new(0),
            write_pos: AtomicUsize::new(0),
            discard_to: AtomicUsize::new(0),
            active: AtomicBool::new(false),
            gain: AtomicU32::new(GAIN_UNITY),
            is_voice: AtomicBool::new(false),
            duck_requested: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            exclusive: AtomicBool::new(false),
            waiting: AtomicBool::new(false),
            mark: AtomicU64::new(0),
        })
    }

    /// Where reading goes on: at `r`, or past whatever was discarded.
    fn next_read(&self, r: usize, w: usize) -> usize {
        let d = self.discard_to.load(Ordering::Acquire);
        // An older discard lies behind `r`, which wraps around to a huge distance.
        if d.wrapping_sub(r) <= w.wrapping_sub(r) {
            d
        } else {
            r
        }
    }

    /// Number of samples available to read.
    ///
    /// Positions are monotonically increasing — wrapping_sub gives the
    /// correct distance regardless of overflow.
    pub fn available(&self) -> usize {
        // The read position first: it can only move towards the write position, so the
        // distance can't come out negative.
        let r = self.read_pos.load(Ordering::Acquire);
        let w = self.write_pos.load(Ordering::Acquire);
        w.wrapping_sub(self.next_read(r, w))
    }

    /// Push samples into the ring buffer (producer side).
    /// Returns number of samples actually written.
    ///
    /// Positions increase monotonically; only the buffer *access* is modded.
    pub fn push(&self, samples: &[i32]) -> usize {
        let w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        let free = RING_SIZE - 1 - w.wrapping_sub(r);
        let to_write = samples.len().min(free);

        // An old discard has to stay close behind the reader. On 32 bit, positions start over
        // after half a day of sound, and one that was left behind would then lie ahead again.
        let d = self.discard_to.load(Ordering::Relaxed);
        if (r.wrapping_sub(d) as isize) > 0 {
            // Unless someone else has just discarded what is queued.
            let (done, failed) = (Ordering::Release, Ordering::Relaxed);
            let _ = self.discard_to.compare_exchange(d, r, done, failed);
        }

        let buf = unsafe { &mut *self.buf.get() };

        for i in 0..to_write {
            buf[w.wrapping_add(i) % RING_SIZE] = samples[i];
        }

        self.write_pos
            .store(w.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// Read samples from the ring buffer (consumer side).
    /// Adds samples to `out` (for mixing/summing).
    /// Returns number of samples read.
    pub fn read_add(&self, out: &mut [i32]) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.next_read(self.read_pos.load(Ordering::Relaxed), w);
        let avail = w.wrapping_sub(r);
        let to_read = out.len().min(avail);

        let buf = unsafe { &*self.buf.get() };
        let gain = self.gain.load(Ordering::Relaxed);

        if gain == GAIN_UNITY {
            // Exact passthrough — the common case, no multiply.
            for i in 0..to_read {
                out[i] = out[i].saturating_add(buf[r.wrapping_add(i) % RING_SIZE]);
            }
        } else {
            for i in 0..to_read {
                // Q16 multiply in i64 to avoid overflow, then back to i32.
                let sample = buf[r.wrapping_add(i) % RING_SIZE] as i64;
                let scaled = ((sample * gain as i64) >> GAIN_SHIFT) as i32;
                out[i] = out[i].saturating_add(scaled);
            }
        }

        self.read_pos
            .store(r.wrapping_add(to_read), Ordering::Release);
        to_read
    }

    /// Read samples from the ring buffer (consumer side).
    /// Writes samples directly to `out` (no mixing).
    pub fn read_copy(&self, out: &mut [i32]) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.next_read(self.read_pos.load(Ordering::Relaxed), w);
        let avail = w.wrapping_sub(r);
        let to_read = out.len().min(avail);

        let buf = unsafe { &*self.buf.get() };

        for i in 0..to_read {
            out[i] = buf[r.wrapping_add(i) % RING_SIZE];
        }

        self.read_pos
            .store(r.wrapping_add(to_read), Ordering::Release);
        to_read
    }

    /// Set whether this slot is actively producing audio.
    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }

    /// Check if this slot is actively producing audio.
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Set the Q16 playback gain (GAIN_UNITY = passthrough).
    pub fn set_gain(&self, gain_q16: u32) {
        self.gain.store(gain_q16, Ordering::Relaxed);
    }

    /// Current Q16 playback gain.
    pub fn gain(&self) -> u32 {
        self.gain.load(Ordering::Relaxed)
    }

    /// Mark this slot as the voice/TTS source (never ducked; ducks others when active).
    pub fn set_voice(&self, voice: bool) {
        self.is_voice.store(voice, Ordering::Relaxed);
    }

    /// Whether this slot is the voice/TTS source.
    pub fn is_voice(&self) -> bool {
        self.is_voice.load(Ordering::Relaxed)
    }

    /// Request ducking of non-voice slots (e.g. while listening for a voice command).
    pub fn set_duck_requested(&self, duck: bool) {
        self.duck_requested.store(duck, Ordering::Release);
    }

    /// Whether this slot is currently requesting ducking of other sources.
    pub fn is_duck_requested(&self) -> bool {
        self.duck_requested.load(Ordering::Acquire)
    }

    /// Forget everything queued so far. Safe while the mixer is reading: it skips ahead by
    /// itself, and the read position stays its own.
    pub fn clear(&self) {
        let w = self.write_pos.load(Ordering::Acquire);
        self.discard_to.store(w, Ordering::Release);
    }

    /// Give discarded room back to the producer (consumer side). Reading does this too, but a
    /// silent slot isn't read.
    pub fn settle(&self) {
        let r = self.read_pos.load(Ordering::Relaxed);
        let next = self.next_read(r, self.write_pos.load(Ordering::Acquire));
        if next != r {
            self.read_pos.store(next, Ordering::Release);
        }
    }

    /// Remember when the mixer has come (consumer side). See [`Rhythm`].
    pub fn mark(&self, due: Option<Instant>) {
        let read = self.read_pos.load(Ordering::Relaxed) as u64;
        let mark = due.map_or(0, |due| time_in_mark(due) | read & PLACE);
        self.mark.store(mark, Ordering::Release);
    }

    /// How long it takes from `now` until a sample is heard that is pushed next (producer side).
    /// `None` while nobody knows, because the mixer sleeps or the sound card isn't full yet.
    ///
    /// What is queued says less than that, because the mixer takes a whole period at a time.
    pub fn latency(&self, now: Instant) -> Option<Duration> {
        let mark = self.mark.load(Ordering::Acquire);
        let since = time_in_mark(now).wrapping_sub(mark & !PLACE) as i64 >> PLACE_BITS;
        let dry = TO_THE_EAR.as_micros() as i64;
        // The mixer may have come after someone has looked at the clock.
        if mark == 0 || !(-dry..=dry).contains(&since) {
            return None;
        }
        let w = self.write_pos.load(Ordering::Relaxed);
        let left = (w as u64).wrapping_sub(mark) & PLACE;
        let queued = w.wrapping_sub(self.next_read(w.wrapping_sub(left as usize), w));
        let from_then = PERIOD_TIME + time_of(queued as u32 / 2) + TO_THE_EAR;
        Some(Duration::from_micros(
            (from_then.as_micros() as i64 - since) as u64,
        ))
    }

    /// Pause or resume without losing what is queued. The mixer fades out and in.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    /// Mark this slot as one that is never heard together with another.
    pub fn set_exclusive(&self, exclusive: bool) {
        self.exclusive.store(exclusive, Ordering::Relaxed);
    }

    /// Whether this slot has sound but has to wait for another source.
    pub fn is_waiting(&self) -> bool {
        self.waiting.load(Ordering::Relaxed)
    }

    /// Whether this slot is paused and has faded out. It may still have sound for later.
    fn is_silenced(&self) -> bool {
        self.paused.load(Ordering::Acquire) && self.gain() == 0
    }

    /// Moves the gain for the next period (consumer side) and says whether to read at all.
    /// `duck` is the gain allowed beside the voice, `company` whether another source is playing.
    fn plan(&self, duck: u32, company: bool) -> bool {
        let exclusive = self.exclusive.load(Ordering::Relaxed);
        let waits = exclusive && company;
        self.waiting.store(waits, Ordering::Relaxed);
        let quiet = waits || self.paused.load(Ordering::Acquire);
        let step = if exclusive { HOLD_STEP } else { DUCK_STEP };
        let gain = ramp_gain(self.gain(), if quiet { 0 } else { duck }, step);
        self.set_gain(gain);
        !(quiet && gain == 0)
    }
}

/// One step of a gain ramp from `cur` toward `target`.
fn ramp_gain(cur: u32, target: u32, step: u32) -> u32 {
    if cur < target {
        cur.saturating_add(step).min(target)
    } else {
        cur.saturating_sub(step).max(target)
    }
}

/// Adds one period of every source that has one to `out`. While the voice plays, the others are
/// turned down to `duck`. Returns whether there was anything to play.
pub fn mix(sources: &[Arc<MixerSlot>], duck: u32, out: &mut [i32]) -> bool {
    let period = out.len();
    let has_sound = |s: &MixerSlot| s.is_active() && s.available() >= period;
    // Decided once for all of them, as one bit each, because more sound may arrive at any moment.
    let (mut heard, mut voice) = (0u32, false);
    for (i, slot) in sources.iter().enumerate() {
        voice |= slot.is_voice() && slot.is_duck_requested();
        if has_sound(slot) && !slot.is_silenced() {
            heard |= 1 << i;
            voice |= slot.is_voice();
        }
    }
    let mut any = false;
    for (i, slot) in sources.iter().enumerate() {
        slot.settle();
        let has_sound = has_sound(slot);
        let duck = if slot.is_voice() || !voice {
            GAIN_UNITY
        } else {
            duck
        };
        let others = heard & !(1 << i) != 0;
        let read = slot.plan(duck, others);
        if has_sound && read {
            slot.read_add(out);
            any = true;
        }
    }
    any
}

/// When the mixer comes for sound: whenever the sound card has room for one more period.
///
/// The system may let it come later, but never earlier. That doesn't change when the sound is
/// heard, as long as the card doesn't run dry. So what counts is when it should have come.
#[derive(Default)]
pub struct Rhythm {
    /// What the card has got since it was empty. It only begins to play once it is full, and until
    /// then it takes everything at once.
    periods: u32,
    last: Option<Instant>,
}

impl Rhythm {
    /// The mixer comes at `now`. Returns when it should have come, or `None` while the card is
    /// filling up.
    pub fn come(&mut self, now: Instant) -> Option<Instant> {
        // The card's clock may be a little slower than the computer's. So this allows for a bit
        // more time than it should take, but never more than it has taken.
        let every = PERIOD_TIME + PERIOD_TIME / 1024;
        let due = self.last.map_or(now, |last| now.min(last + every));
        if now > due + TO_THE_EAR {
            *self = Rhythm::default(); // The card must have run dry.
        }
        if self.periods < PERIODS {
            self.periods += 1;
            return None;
        }
        self.last = Some(due);
        self.last
    }

    /// The card had run dry before it got the last period.
    pub fn ran_dry(&mut self) {
        *self = Rhythm::default();
        self.periods = 1;
    }
}

/// Delays the leader's local PCM output while it streams to group followers.
///
/// Followers deliberately play a leader chunk `lead + backlog-target` after the
/// leader's mixer produced it (the play-at lead plus the regulated network_slot
/// backlog). Without a matching local delay the leader's own DAC runs that far
/// ahead of every follower — a constant audible offset between speakers in the
/// same room. This ring holds exactly that much audio on the leader's write
/// path (tap and VU stay live), so all group members play a sample at the same
/// wall-clock time (Snapcast model).
///
/// Single-threaded (mixer thread only). While inactive it is a no-op; on
/// deactivation the tail is dropped (the stream is over — followers drop their
/// buffered tail the same way).
pub struct LeaderDelay {
    q: std::collections::VecDeque<i32>,
    delay_samples: usize,
}

impl LeaderDelay {
    pub fn new(delay_samples: usize) -> Self {
        Self {
            q: std::collections::VecDeque::with_capacity(delay_samples + 1024),
            delay_samples,
        }
    }

    /// Run one mixer period through the delay. When `active`, `buf` is pushed
    /// into the ring and replaced with audio from `delay_samples` ago (silence
    /// until the ring has filled — the leader's deliberate startup hold-back).
    /// When inactive, `buf` passes through untouched and any tail is dropped.
    pub fn process(&mut self, buf: &mut [i32], active: bool) {
        if !active {
            if !self.q.is_empty() {
                self.q.clear();
            }
            return;
        }
        self.q.extend(buf.iter().copied());
        if self.q.len() >= self.delay_samples + buf.len() {
            for s in buf.iter_mut() {
                // Ring length checked above; pop cannot fail.
                *s = self.q.pop_front().unwrap_or(0);
            }
        } else {
            buf.fill(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_slot_is_empty_and_inactive() {
        let slot = MixerSlot::new();
        assert_eq!(slot.available(), 0);
        assert!(!slot.is_active());
    }

    #[test]
    fn push_and_read_copy() {
        let slot = MixerSlot::new();
        let input = [100i32, 200, 300, 400, 500];
        assert_eq!(slot.push(&input), 5);
        assert_eq!(slot.available(), 5);

        let mut out = [0i32; 5];
        assert_eq!(slot.read_copy(&mut out), 5);
        assert_eq!(out, [100, 200, 300, 400, 500]);
        assert_eq!(slot.available(), 0);
    }

    #[test]
    fn push_and_read_add_sums_into_output() {
        let slot = MixerSlot::new();
        slot.push(&[100i32, 200, 300]);

        // Pre-fill output buffer with existing values
        let mut out = [1000i32, 2000, 3000];
        assert_eq!(slot.read_add(&mut out), 3);
        assert_eq!(out, [1100, 2200, 3300]);
    }

    #[test]
    fn read_add_applies_q16_gain() {
        let slot = MixerSlot::new();
        slot.push(&[1000i32, -2000, 400]);
        // Half gain (0.5 in Q16).
        slot.set_gain(GAIN_UNITY / 2);
        let mut out = [0i32; 3];
        assert_eq!(slot.read_add(&mut out), 3);
        assert_eq!(out, [500, -1000, 200]);
    }

    #[test]
    fn unity_gain_is_exact_passthrough() {
        let slot = MixerSlot::new();
        slot.push(&[i32::MAX, i32::MIN, 12345, -6789]);
        assert_eq!(slot.gain(), GAIN_UNITY);
        let mut out = [0i32; 4];
        slot.read_add(&mut out);
        assert_eq!(out, [i32::MAX, i32::MIN, 12345, -6789]);
    }

    #[test]
    fn read_add_saturates_on_overflow() {
        let slot = MixerSlot::new();
        slot.push(&[i32::MAX, i32::MIN]);

        let mut out = [1000i32, -1000];
        slot.read_add(&mut out);
        // i32::MAX + 1000 should saturate to i32::MAX
        assert_eq!(out[0], i32::MAX);
        // i32::MIN + (-1000) should saturate to i32::MIN
        assert_eq!(out[1], i32::MIN);
    }

    #[test]
    fn underflow_returns_zero_samples() {
        let slot = MixerSlot::new();
        let mut out = [0i32; 10];
        assert_eq!(slot.read_copy(&mut out), 0);
        assert_eq!(slot.read_add(&mut out), 0);
    }

    #[test]
    fn partial_read_leaves_remainder() {
        let slot = MixerSlot::new();
        slot.push(&[10i32, 20, 30, 40, 50]);

        // Read only 3 of 5
        let mut out = [0i32; 3];
        assert_eq!(slot.read_copy(&mut out), 3);
        assert_eq!(out, [10, 20, 30]);
        assert_eq!(slot.available(), 2);

        // Read remaining 2
        let mut out2 = [0i32; 5];
        assert_eq!(slot.read_copy(&mut out2), 2);
        assert_eq!(out2[..2], [40, 50]);
    }

    #[test]
    fn overflow_drops_excess_samples() {
        let slot = MixerSlot::new();
        // Fill to capacity (RING_SIZE - 1 usable slots)
        let big = vec![42i32; RING_SIZE];
        let written = slot.push(&big);
        assert_eq!(written, RING_SIZE - 1); // one slot reserved

        // Try to push more — should write 0
        assert_eq!(slot.push(&[99i32]), 0);
        assert_eq!(slot.available(), RING_SIZE - 1);
    }

    #[test]
    fn clear_resets_buffer() {
        let slot = MixerSlot::new();
        slot.push(&[1i32, 2, 3]);
        assert_eq!(slot.available(), 3);

        slot.clear();
        assert_eq!(slot.available(), 0);

        // Should be able to push fresh data after clear
        slot.push(&[10i32, 20]);
        let mut out = [0i32; 2];
        slot.read_copy(&mut out);
        assert_eq!(out, [10, 20]);
    }

    #[test]
    fn clearing_never_disturbs_the_reader() {
        let slot = MixerSlot::new();
        slot.push(&[1i32; 100]);
        slot.read_copy(&mut [0i32; 30]);
        slot.clear();
        assert_eq!(slot.available(), 0);
        assert_eq!(slot.read_copy(&mut [0i32; 10]), 0);
        // An old discard doesn't come back.
        slot.push(&[2i32; 50]);
        assert_eq!(slot.available(), 50);
        let mut out = [0i32; 50];
        assert_eq!(slot.read_copy(&mut out), 50);
        assert!(out.iter().all(|s| *s == 2));
        slot.push(&[3i32; 10]);
        assert_eq!(slot.available(), 10);

        // The discarded room is free again once the mixer has noticed, also for a silent slot.
        slot.push(&vec![4i32; RING_SIZE]);
        slot.clear();
        assert_eq!(
            slot.push(&[5i32]),
            0,
            "the mixer may still be reading there"
        );
        slot.settle();
        assert_eq!(slot.push(&[5i32; 7]), 7);
        assert_eq!(slot.available(), 7);
    }

    #[test]
    fn clearing_while_playing_loses_nothing_that_comes_after() {
        // A producer that keeps clearing, against a consumer that keeps reading. Whatever is
        // read must only ever go up, and the last value must arrive.
        let slot = MixerSlot::new();
        let producer = {
            let slot = slot.clone();
            std::thread::spawn(move || {
                for i in 1..=20_000i32 {
                    if i % 7 == 0 {
                        slot.clear();
                    }
                    while slot.push(&[i]) == 0 {
                        std::thread::yield_now();
                    }
                }
            })
        };
        let (mut last, mut out) = (0, [0i32; 16]);
        while last < 20_000 {
            let n = slot.read_copy(&mut out);
            for v in &out[..n] {
                assert!(*v > last, "{v} after {last}");
                last = *v;
            }
        }
        producer.join().unwrap();
    }

    // ── when it is heard ──

    fn is_close(a: Duration, b: Duration) -> bool {
        a.abs_diff(b) < Duration::from_micros(5)
    }

    #[test]
    fn a_slot_knows_when_its_next_sample_is_heard() {
        const SAMPLES: usize = PERIOD_FRAMES as usize * 2;
        const TWO_YEARS: Duration = Duration::from_micros(u64::MAX >> PLACE_BITS);
        // Also when the positions and the time in the marks begin anew.
        for start in [PERIOD_TIME, TWO_YEARS - PERIOD_TIME * 4_000] {
            let slot = MixerSlot::new();
            begin_at(&slot, usize::MAX - SAMPLES * 2_500);
            slot.set_active(true);
            assert_eq!(slot.latency(Instant::now()), None, "nobody has come yet");
            let start = Instant::now() + start;
            // Counted like the card does it: which frame is heard how long after the first one.
            let (mut written, mut taken) = (0, 0);
            for i in 0..5_000u32 {
                let now = start + PERIOD_TIME * i;
                mix(std::slice::from_ref(&slot), 0, &mut [0; SAMPLES]);
                slot.mark(Some(now));
                taken += 1;
                // At any time until it comes again, whatever has been queued or discarded.
                if i % 7 == 0 {
                    slot.clear();
                    written = taken * SAMPLES;
                }
                if written < (taken + 3) * SAMPLES {
                    written += slot.push(&[1; SAMPLES * 5 / 2]);
                }
                let heard = start + TO_THE_EAR + time_of(written as u32 / 2);
                for tenth in 0..=10 {
                    let at = now + PERIOD_TIME * tenth / 10 - PERIOD_TIME / 20;
                    let latency = slot.latency(at).unwrap();
                    assert!(is_close(latency, heard - at), "{latency:?} in round {i}");
                }
            }
            let last = start + PERIOD_TIME * 4_999;
            assert!(slot.latency(last + TO_THE_EAR - PERIOD_TIME).is_some());
            let asleep = [TO_THE_EAR + PERIOD_TIME, TWO_YEARS / 2, TWO_YEARS * 3 / 4];
            for later in asleep {
                assert_eq!(slot.latency(last + later), None, "after {later:?}");
            }
            slot.mark(None);
            assert_eq!(slot.latency(last), None, "nobody knows");
        }
    }

    #[test]
    fn the_rhythm_counts_and_not_the_system() {
        let (start, mut rhythm) = (Instant::now(), Rhythm::default());
        // At first, the card takes everything at once.
        assert!((0..PERIODS).all(|_| rhythm.come(start).is_none()));
        let mut now = start;
        // The card is a little slower than it should be.
        let period = PERIOD_TIME.mul_f64(1.0001);
        for i in 0..20_000 {
            let late = match i % 1_000 {
                999 => Duration::from_millis(80), // busy with something else
                n => Duration::from_micros(u64::from(n * 7_919 % 400)),
            };
            let should = start + period * i;
            now = now.max(should + late); // it can't be before the last time
            let off = rhythm.come(now).unwrap().duration_since(should);
            assert!(off < Duration::from_micros(200), "{off:?} in round {i}");
        }
        // The card must have run dry, or it says so itself.
        now += TO_THE_EAR * 2;
        assert!((0..PERIODS).all(|_| rhythm.come(now).is_none()));
        assert_eq!(rhythm.come(now), Some(now));
        rhythm.ran_dry();
        assert!((1..PERIODS).all(|_| rhythm.come(now).is_none()));
        assert_eq!(rhythm.come(now), Some(now));
    }

    // ── playing together ──

    const PERIOD: usize = 4;

    fn playing(value: i32, periods: usize) -> Arc<MixerSlot> {
        let slot = MixerSlot::new();
        slot.push(&vec![value; PERIOD * periods]);
        slot.set_active(true);
        slot
    }

    fn period(sources: &[Arc<MixerSlot>]) -> (bool, i32) {
        let mut out = [0i32; PERIOD];
        let any = mix(sources, GAIN_UNITY / 5, &mut out);
        assert!(out.iter().all(|s| *s == out[0]));
        (any, out[0])
    }

    #[test]
    fn ordinary_sources_play_together_and_duck_under_the_voice() {
        let (music, more) = (playing(1000, 200), playing(10, 200));
        let all = [music.clone(), more];
        assert_eq!(period(&all), (true, 1010));
        let voice = playing(1, 60);
        voice.set_voice(true);
        let all = [music.clone(), voice];
        let first = period(&all).1;
        assert!(first < 1001 && first > 900, "eases down: {first}");
        (0..58).for_each(|_| _ = period(&all));
        assert_eq!(period(&all), (true, 1 + 199), "a fifth, rounded down");
        assert!(
            !period(&all).0 || music.gain() > GAIN_UNITY / 5,
            "and back up"
        );
    }

    #[test]
    fn an_exclusive_source_waits_until_it_is_alone() {
        let (spotify, other) = (playing(8000, 100), playing(1, 30));
        spotify.set_exclusive(true);
        let all = [spotify.clone(), other];
        assert_eq!(period(&all).1, 7001, "fades");
        (0..6).for_each(|_| _ = period(&all));
        assert_eq!(period(&all), (true, 1), "silent within 8 periods");
        assert!(spotify.is_waiting());
        let left = spotify.available();
        (0..22).for_each(|_| _ = period(&all));
        assert_eq!(spotify.available(), left, "nothing is lost meanwhile");
        assert_eq!(
            period(&all),
            (true, 1000),
            "comes back as soon as it is alone"
        );
        assert!(!spotify.is_waiting());
        (0..7).for_each(|_| _ = period(&all));
        assert_eq!(period(&all), (true, 8000));
    }

    #[test]
    fn an_old_discard_never_comes_back() {
        let slot = MixerSlot::new();
        slot.push(&[1; 8]);
        slot.clear();
        slot.push(&[2; 8]);
        let mut out = [0; 8];
        assert_eq!((slot.read_copy(&mut out), out), (8, [2; 8]));
        // As far on as it takes for the old mark to look as if it were ahead.
        for far in [usize::MAX / 4, usize::MAX / 2, usize::MAX / 4 * 3] {
            for position in [&slot.read_pos, &slot.write_pos] {
                position.store(far, Ordering::Relaxed);
            }
            slot.push(&[3; 8]);
            assert_eq!(slot.available(), 8);
            assert_eq!((slot.read_copy(&mut out), out), (8, [3; 8]));
        }
    }

    #[test]
    fn a_silenced_source_holds_nobody_up() {
        let (spotify, phone) = (playing(8000, 100), playing(1, 100));
        spotify.set_exclusive(true);
        let all = [phone.clone(), spotify.clone()];
        (0..8).for_each(|_| _ = period(&all));
        assert!(spotify.is_waiting());
        phone.set_paused(true);
        while phone.gain() > 0 {
            assert!(spotify.is_waiting(), "not before the other has faded out");
            period(&all);
        }
        (0..8).for_each(|_| _ = period(&all));
        assert_eq!(period(&all), (true, 8000));
        assert!(!spotify.is_waiting());
        assert!(phone.available() > 0, "it still has sound for later");
    }

    #[test]
    fn a_paused_source_fades_out_and_keeps_its_queue() {
        let spotify = playing(8000, 50);
        spotify.set_exclusive(true);
        let all = [spotify.clone()];
        assert_eq!(period(&all), (true, 8000));
        spotify.set_paused(true);
        (0..7).for_each(|_| assert!(period(&all).0));
        assert_eq!(period(&all), (false, 0));
        let left = spotify.available();
        (0..10).for_each(|_| assert_eq!(period(&all), (false, 0)));
        assert_eq!(spotify.available(), left);
        assert!(!spotify.is_waiting(), "waiting is something else");
        spotify.set_paused(false);
        assert_eq!(period(&all), (true, 1000));
    }

    #[test]
    fn less_than_a_period_is_not_played() {
        let slot = playing(5, 1);
        slot.read_copy(&mut [0i32; 1]);
        assert_eq!(period(&[slot]), (false, 0));
    }

    #[test]
    fn active_flag_toggles() {
        let slot = MixerSlot::new();
        assert!(!slot.is_active());

        slot.set_active(true);
        assert!(slot.is_active());

        slot.set_active(false);
        assert!(!slot.is_active());
    }

    /// As if that much had gone through it already.
    fn begin_at(slot: &MixerSlot, position: usize) {
        for p in [&slot.read_pos, &slot.write_pos, &slot.discard_to] {
            p.store(position, Ordering::Relaxed);
        }
    }

    #[test]
    fn nothing_jumps_when_the_positions_begin_anew() {
        let slot = MixerSlot::new();
        begin_at(&slot, usize::MAX - RING_SIZE * 3 / 2);
        let sound: Vec<i32> = (0..RING_SIZE as i32 * 4).collect();
        let (mut sent, mut heard) = (0, Vec::<i32>::new());
        while heard.len() < sound.len() {
            // It is full the whole time, so nothing in it goes unused.
            sent += slot.push(&sound[sent..]);
            let mut out = [0; 1_000];
            let n = if heard.len() % 3 == 0 {
                slot.read_add(&mut out)
            } else {
                slot.read_copy(&mut out)
            };
            heard.extend(&out[..n]);
        }
        assert!(heard == sound);
    }

    #[test]
    fn multiple_small_pushes_and_single_read() {
        let slot = MixerSlot::new();
        slot.push(&[1i32, 2]);
        slot.push(&[3i32, 4]);
        slot.push(&[5i32]);

        assert_eq!(slot.available(), 5);

        let mut out = [0i32; 5];
        assert_eq!(slot.read_copy(&mut out), 5);
        assert_eq!(out, [1, 2, 3, 4, 5]);
    }

    #[test]
    fn read_add_with_empty_slot_does_not_modify_output() {
        let slot = MixerSlot::new();
        let mut out = [100i32, 200, 300];
        assert_eq!(slot.read_add(&mut out), 0);
        assert_eq!(out, [100, 200, 300]); // unchanged
    }

    // ── leader delay ──

    #[test]
    fn leader_delay_outputs_silence_then_exactly_delayed_audio() {
        // Delay of 8 samples, periods of 4.
        let mut d = LeaderDelay::new(8);
        let mut p1 = [1i32, 2, 3, 4];
        d.process(&mut p1, true);
        assert_eq!(p1, [0, 0, 0, 0], "first period: ring still filling");
        let mut p2 = [5i32, 6, 7, 8];
        d.process(&mut p2, true);
        assert_eq!(
            p2,
            [0, 0, 0, 0],
            "second period: ring at delay, not delay+period"
        );
        let mut p3 = [9i32, 10, 11, 12];
        d.process(&mut p3, true);
        assert_eq!(
            p3,
            [1, 2, 3, 4],
            "third period: audio from exactly 8 samples ago"
        );
        let mut p4 = [13i32, 14, 15, 16];
        d.process(&mut p4, true);
        assert_eq!(p4, [5, 6, 7, 8]);
    }

    #[test]
    fn leader_delay_inactive_is_passthrough_and_drops_tail() {
        let mut d = LeaderDelay::new(8);
        let mut p = [1i32, 2, 3, 4];
        d.process(&mut p, true);
        // Stream ends: tail dropped, live audio passes through untouched.
        let mut live = [7i32, 7, 7, 7];
        d.process(&mut live, false);
        assert_eq!(live, [7, 7, 7, 7]);
        // Re-activation starts a fresh fill (silence again).
        let mut p2 = [9i32, 9, 9, 9];
        d.process(&mut p2, true);
        assert_eq!(p2, [0, 0, 0, 0]);
    }

    #[test]
    fn leader_delay_zero_is_passthrough_when_active() {
        let mut d = LeaderDelay::new(0);
        let mut p = [1i32, 2, 3, 4];
        d.process(&mut p, true);
        assert_eq!(p, [1, 2, 3, 4]);
    }

    #[test]
    fn concurrent_push_and_read() {
        // One thread fills the ring while another empties it. It goes around several times, so
        // both also meet a full and an empty ring.
        const ALL: i32 = RING_SIZE as i32 * 5;
        let slot = MixerSlot::new();
        let from = slot.clone();
        let producer = std::thread::spawn(move || {
            let mut next = 0;
            while next < ALL {
                let samples: Vec<i32> = (next..ALL.min(next + 480)).collect();
                next += slot.push(&samples) as i32;
                std::thread::yield_now();
            }
        });
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut next = 0;
        let mut buf = [0i32; 512];
        while next < ALL {
            let n = from.read_copy(&mut buf);
            for sample in &buf[..n] {
                assert_eq!(*sample, next, "every sample arrives once and in order");
                next += 1;
            }
            assert!(std::time::Instant::now() < limit, "stuck at {next}");
        }
        producer.join().unwrap();
        assert_eq!(from.available(), 0);
    }
}
