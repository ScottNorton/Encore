//! Sendspin PCM decoder and timestamp-synchronized playout engine.
//!
//! Decodes little-endian signed 16-bit and 24-bit PCM chunks (mono or stereo)
//! into 32-bit stereo interleaved samples and schedules them into Encore's
//! lock-free 48 kHz [`MixerSlot`] using the Sendspin [`TimeFilter`]:
//! - The slot knows when a sample is heard, so the first one is heard exactly in time.
//! - At 48 kHz, sound is passed on as it is, until it is off by more than half a millisecond.
//! - Smooth, inaudible ASRC trim via [`AdaptiveResampler`] (capped at ±4000 ppm, within spec
//!   §14.1's ±0.5% bound) brings it back into place. 44.1 kHz sources always go through it.
//! - One-shot snap to the right moment on startup, wherever the timestamps leave a gap, after
//!   the slot has run dry, or if it is off by more than 25 ms.
//! - Independent `muted` state that advances the schedule silently so unmuting
//!   stays phase-locked to the group.

use super::clock::{MonotonicClock, TimeFilter};
use super::protocol::{AudioChunk, AudioFormat};
use crate::audio::mixer::{MixerSlot, PERIOD_TIME, TO_THE_EAR};
use crate::audio::resample::AdaptiveResampler;
use crate::audio::{MIXER_RATE, PERIOD_FRAMES};
use anyhow::{ensure, Result};
use encore_common::config::SendspinConfig;
use std::collections::VecDeque;
use std::time::Instant;

/// How much is kept inside `MixerSlot`. The next tick may come late, and so may the mixer, which
/// then takes what it has missed all at once.
const PREFILL_US: i64 = 100_000;

/// The most that goes into the slot at once. Every piece may be trimmed by a different amount.
const PIECE_US: i64 = 20_000;

/// How far the sound may get off before it is trimmed (µs). The spec allows twice as much.
const TOLERANCE_US: i64 = 500;

/// Error threshold (µs) above which we snap in one shot instead of soft-correcting.
const HARD_SNAP_US: i64 = 25_000;

/// About one frame. Whatever begins anew gets this close to its place.
const IN_PLACE_US: i64 = 25;

/// Chunks with less than that between them belong together (µs). A server may round its
/// timestamps.
const SEAMLESS_US: i64 = 1_000;

/// Slowest and fastest ASRC speed correction (ppm). Spec §14.1 caps at ±5000 ppm (±0.5%).
const CORRECTION_PPM: (f64, f64) = (1_000.0, 4_000.0);

/// Advertised player `buffer_capacity` in bytes (512 KiB ≈ 1.8 s @ 48 kHz/24-bit stereo).
pub const BUFFER_CAPACITY_BYTES: u32 = 524_288;

/// Advertised startup lead time hint (ms). It has to cover everything that is still heard after
/// a `stream/clear` from a certain moment on.
pub const REQUIRED_LEAD_TIME_MS: u32 = 220;
const _: () =
    assert!(REQUIRED_LEAD_TIME_MS as i64 * 1_000 > SLOT_TO_EAR_US + PREFILL_US + PIECE_US);

/// Advertised minimum steady-state buffer duration (ms): the way through the sound card, and
/// about as long as the Wi-Fi sometimes keeps everything back.
pub const MIN_BUFFER_MS: u32 = 250;
/// From the slot to the ear, if the mixer has just been there.
const SLOT_TO_EAR_US: i64 = (TO_THE_EAR.as_micros() + PERIOD_TIME.as_micros()) as i64;

/// Hard safety cap on queued frames in memory, 8 bytes each. A frame takes at least two bytes
/// on its way here, so only a server that sends more than it may gets there.
const MAX_QUEUED_FRAMES: usize = BUFFER_CAPACITY_BYTES as usize / 2;
/// The same for chunks. A full buffer has about 70 of them, and some of the work is for each one.
const MAX_QUEUED_CHUNKS: usize = 4_096;

/// Supported V1 PCM formats in priority order (first = preferred).
///
/// Native 48 kHz stereo PCM is listed first so Music Assistant sends audio at
/// Encore's native mixer rate with zero resampling and zero codec CPU load.
/// 44.1 kHz and mono 16-bit formats are for servers that have nothing else.
pub fn supported_formats() -> Vec<AudioFormat> {
    let pcm = |(sample_rate, channels, bit_depth)| AudioFormat {
        codec: "pcm".into(),
        sample_rate,
        channels,
        bit_depth,
    };
    [
        (48_000, 2, 24),
        (48_000, 2, 16),
        (44_100, 2, 24),
        (44_100, 2, 16),
        (48_000, 1, 16),
        (44_100, 1, 16),
    ]
    .map(pcm)
    .into()
}

/// Decode little-endian signed PCM in one of the [`supported_formats()`] into stereo
/// interleaved `i32` samples scaled to full 32-bit range.
pub fn decode_pcm_to_stereo_i32(payload: &[u8], format: &AudioFormat) -> Vec<i32> {
    let of_16_bit = |b: &[u8]| (i16::from_le_bytes([b[0], b[1]]) as i32) << 16;
    match (format.bit_depth, format.channels) {
        // 3-byte LE signed 24-bit left-aligned into i32 (exact sign extension).
        (24, _) => payload
            .chunks_exact(6)
            .flat_map(|f| {
                [
                    i32::from_le_bytes([0, f[0], f[1], f[2]]),
                    i32::from_le_bytes([0, f[3], f[4], f[5]]),
                ]
            })
            .collect(),
        (_, 1) => payload
            .chunks_exact(2)
            .flat_map(|f| [of_16_bit(f); 2])
            .collect(),
        _ => payload
            .chunks_exact(4)
            .flat_map(|f| [of_16_bit(&f[..2]), of_16_bit(&f[2..])])
            .collect(),
    }
}

struct QueuedChunk {
    server_ts_us: i64,
    sample_rate: u32,
    /// Stereo interleaved.
    samples: Vec<i32>,
    /// How many frames of it are through.
    frame_offset: usize,
}

impl QueuedChunk {
    fn remaining_frames(&self) -> usize {
        self.samples.len() / 2 - self.frame_offset
    }

    fn current_server_ts_us(&self) -> i64 {
        self.server_ts_us + duration_us(self.frame_offset, self.sample_rate)
    }
}

fn duration_us(frames: usize, rate: u32) -> i64 {
    frames as i64 * 1_000_000 / i64::from(rate)
}

/// The frames that fit into this time. Servers can send any timestamp, so it may be endless.
fn frames_in(us: i64, rate: u32) -> usize {
    let frames = us.saturating_mul(i64::from(rate)) / 1_000_000;
    usize::try_from(frames).unwrap_or(usize::MAX)
}

/// Synchronized PCM playout engine feeding a [`MixerSlot`].
pub struct PlayoutEngine {
    queue: VecDeque<QueuedChunk>,
    queued_frames: usize,
    /// While there is a stream.
    active_format: Option<AudioFormat>,
    /// The server's time at the end of what is in the slot. `None` if the next chunk has to be
    /// put in its place in any case.
    reached_us: Option<i64>,
    muted: bool,
    output_delay_ms: u32,
    /// For sound at this rate. `None` if the next frame doesn't follow on from one that went
    /// through it, so that it isn't blended with an old one.
    resampler: Option<(u32, AdaptiveResampler)>,
    /// What goes into the slot next.
    scratch: Vec<i32>,
}

impl PlayoutEngine {
    pub fn new(output_delay_ms: u32, muted: bool) -> Self {
        Self {
            queue: VecDeque::new(),
            queued_frames: 0,
            active_format: None,
            reached_us: None,
            muted,
            output_delay_ms: output_delay_ms.min(SendspinConfig::MOST_DELAY_MS),
            resampler: None,
            scratch: Vec::with_capacity(4096),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active_format.is_some()
    }

    /// How the sound comes, while there is any.
    pub fn format(&self) -> Option<&AudioFormat> {
        self.active_format.as_ref()
    }

    pub fn is_muted(&self) -> bool {
        self.muted
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    pub fn output_delay_ms(&self) -> u32 {
        self.output_delay_ms
    }

    /// Takes effect at once, so that people hear what they do.
    pub fn set_output_delay_ms(&mut self, delay_ms: u32) {
        let delay_ms = delay_ms.min(SendspinConfig::MOST_DELAY_MS);
        if self.output_delay_ms != delay_ms {
            self.output_delay_ms = delay_ms;
            self.reached_us = None;
        }
    }

    /// Handle `stream/start` player configuration (spec §12.4).
    ///
    /// A format not in [`supported_formats()`] is a protocol error. If a stream is already
    /// active, keeps queued chunks in their previous format and applies the new format to
    /// subsequent chunks (seamless mid-stream switch).
    pub fn on_stream_start(&mut self, format: AudioFormat) -> Result<()> {
        ensure!(
            supported_formats().contains(&format),
            "its sound comes in a format that it wasn't offered: {format:?}"
        );
        self.active_format = Some(format);
        Ok(())
    }

    /// Decode and enqueue a binary audio chunk (message type 4).
    pub fn on_audio_chunk(&mut self, chunk: AudioChunk<'_>) {
        let Some(format) = &self.active_format else {
            return; // there is no stream
        };
        let samples = decode_pcm_to_stereo_i32(chunk.payload, format);
        let frames = samples.len() / 2;
        if frames == 0 {
            return;
        }

        // Enforce memory cap by evicting oldest frames if a misbehaving server over-sends.
        while self.queued_frames + frames > MAX_QUEUED_FRAMES
            || self.queue.len() >= MAX_QUEUED_CHUNKS
        {
            if let Some(old) = self.queue.pop_front() {
                self.queued_frames = self.queued_frames.saturating_sub(old.remaining_frames());
            } else {
                break;
            }
        }

        self.queued_frames += frames;
        self.queue.push_back(QueuedChunk {
            server_ts_us: chunk.timestamp_us,
            sample_rate: format.sample_rate,
            samples,
            frame_offset: 0,
        });
    }

    /// Handle `stream/clear` (spec §12.5).
    ///
    /// Without `from_timestamp`, discards all buffered audio. With it, discards only the chunks
    /// from there on. What is in the slot already is still heard, and as much is left out of
    /// what comes instead.
    pub fn on_stream_clear(&mut self, from_timestamp_us: Option<i64>, slot: &MixerSlot) {
        match from_timestamp_us {
            Some(cutoff) => self.queue.retain(|chunk| chunk.server_ts_us < cutoff),
            None => {
                self.queue.clear();
                slot.clear();
            }
        }
        self.queued_frames = self.queue.iter().map(QueuedChunk::remaining_frames).sum();
    }

    /// Stop output immediately and clear all buffers (`stream/end`, role removal, disconnect).
    ///
    /// Servers end a stream when someone pauses, and only after everything has been heard if
    /// nobody does, so nothing in the buffers is worth playing.
    pub fn stop(&mut self, slot: &MixerSlot) {
        self.on_stream_clear(None, slot);
        self.active_format = None;
        slot.set_active(false);
    }

    /// Periodic playout tick (~5 ms): pushes synchronized audio frames into `slot`.
    pub fn tick(
        &mut self,
        now: Instant,
        clock: &MonotonicClock,
        filter: &TimeFilter,
        slot: &MixerSlot,
    ) {
        // The mixer only takes whole periods.
        const PERIOD: usize = PERIOD_FRAMES as usize * 2;
        let left = slot.available();
        if left < PERIOD {
            self.reached_us = None; // It has come in vain, or is about to.
        }
        if self.queue.is_empty() {
            if (1..PERIOD).contains(&left) {
                slot.push(&[0; PERIOD][left..]);
            }
            return;
        }
        slot.set_active(true); // which also wakes the mixer up
        let Some(latency) = slot.latency(now) else {
            self.reached_us = None; // It isn't awake yet, or the sound card has run dry.
            return;
        };
        // When the next frame will be heard, including the delay that someone has set.
        let mut heard_us = clock.at(now + latency) + i64::from(self.output_delay_ms) * 1_000;
        let mut filled_us = duration_us(left / 2, MIXER_RATE);

        while filled_us < PREFILL_US {
            let Some(front) = self.queue.front_mut() else {
                break;
            };
            let (rate, ts_us) = (front.sample_rate, front.current_server_ts_us());
            let Some(due_us) = filter.compute_client_time(ts_us) else {
                break; // The clocks don't agree yet.
            };
            let late_us = heard_us - due_us;
            let reached_us = self.reached_us.take();
            let limit_us = match reached_us {
                Some(end_us) if (ts_us - end_us).abs() <= SEAMLESS_US => HARD_SNAP_US,
                _ => {
                    self.resampler = None;
                    IN_PLACE_US
                }
            };
            let mut taken = 0;
            self.scratch.clear();
            if late_us > limit_us {
                // Leave out what should have been heard already.
                taken = frames_in(late_us, rate).min(front.remaining_frames());
            } else if late_us < -limit_us {
                let gap_us = (-late_us).min(PREFILL_US - filled_us);
                let silence = frames_in(gap_us, MIXER_RATE);
                if silence == 0 {
                    break;
                }
                self.scratch.resize(silence * 2, 0);
            } else {
                taken = frames_in(PIECE_US, rate).min(front.remaining_frames());
                let piece = &front.samples[front.frame_offset * 2..][..taken * 2];
                let until_now = self
                    .resampler
                    .as_ref()
                    .map_or(0.0, |r| r.1.correction_ppm());
                let ppm = correction(until_now, late_us);
                if rate == MIXER_RATE && ppm == 0.0 {
                    self.resampler = None;
                    self.scratch.extend_from_slice(piece);
                } else {
                    let (_, resampler) = match &mut self.resampler {
                        Some(same) if same.0 == rate => same,
                        other => other.insert((rate, AdaptiveResampler::new(rate, MIXER_RATE))),
                    };
                    resampler.set_correction_ppm(ppm);
                    resampler.process(piece, &mut self.scratch);
                }
                if self.muted {
                    self.scratch.fill(0);
                }
                self.reached_us = Some(ts_us + duration_us(taken, rate));
            }

            slot.push(&self.scratch);
            let pushed_us = duration_us(self.scratch.len() / 2, MIXER_RATE);
            heard_us += pushed_us;
            filled_us += pushed_us;
            front.frame_offset += taken;
            self.queued_frames -= taken;
            if front.remaining_frames() == 0 {
                self.queue.pop_front();
            }
        }
    }
}

/// How much too fast (ppm) to play, to bring the sound back into place, given how much it was up
/// to now and how late the sound is.
///
/// Small errors are left alone, so that most of the sound stays as it is. Once one is corrected,
/// it is corrected all the way.
fn correction(ppm: f64, late_us: i64) -> f64 {
    let late = late_us as f64;
    if late_us.abs() > TOLERANCE_US {
        let (slowest, fastest) = CORRECTION_PPM;
        // Half of the error per second.
        (late.abs() / 2.0).clamp(slowest, fastest).copysign(late)
    } else if ppm * late > 0.0 {
        ppm
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::mixer::{mix, Rhythm};
    use crate::audio::PERIODS;
    use std::sync::Arc;
    use std::time::Duration;

    fn pcm(sample_rate: u32, channels: u8, bit_depth: u8) -> AudioFormat {
        AudioFormat {
            codec: "pcm".into(),
            sample_rate,
            channels,
            bit_depth,
        }
    }

    #[test]
    fn decode_pcm_16bit_stereo_and_mono() {
        let bytes: Vec<u8> = [1000i16, -2000].map(i16::to_le_bytes).concat();
        let (l, r) = (1000i32 << 16, (-2000i32) << 16);
        let out = decode_pcm_to_stereo_i32(&bytes, &pcm(48_000, 2, 16));
        assert_eq!(out, [l, r]);
        let out = decode_pcm_to_stereo_i32(&bytes, &pcm(48_000, 1, 16));
        assert_eq!(out, [l, l, r, r]);
        // Half a frame at the end is left out.
        assert!(decode_pcm_to_stereo_i32(&bytes[..3], &pcm(48_000, 2, 16)).is_empty());
    }

    #[test]
    fn decode_pcm_24bit_sign_extension_is_exact() {
        // Frame 0: L = +0x7FFFFF (max positive), R = -1 (0xFFFFFF)
        // Frame 1: L = -0x800000 (min negative), R = 0
        let raw = [
            0xFF, 0xFF, 0x7F, // +8388607
            0xFF, 0xFF, 0xFF, // -1
            0x00, 0x00, 0x80, // -8388608
            0x00, 0x00, 0x00, // 0
        ];
        let out = decode_pcm_to_stereo_i32(&raw, &pcm(48_000, 2, 24));
        assert_eq!(out, [0x7FFF_FF00, -256, i32::MIN, 0]);
    }

    /// The server's clock is ahead by this much.
    fn agreed(offset_us: i64) -> TimeFilter {
        let mut filter = TimeFilter::new();
        assert!(filter.update(offset_us, 500, 100_000));
        assert!(filter.update(offset_us, 500, 200_000));
        filter
    }

    /// The sound card. Its times are in µs since the start.
    struct Card {
        /// How much too fast it is.
        ppm: f64,
        /// When it began to play what it has got since then, unless it isn't full yet.
        began: Option<f64>,
        periods: u32,
        /// Everything on the left since it was empty, once for each time that it was.
        heard: Vec<(f64, Vec<i32>)>,
    }

    impl Card {
        fn time_of(&self, frames: u32) -> f64 {
            f64::from(frames) * 1e6 / 48_000.0 / (1.0 + self.ppm * 1e-6)
        }

        /// Takes one period as soon as it has room for it. Returns when that is, and whether it
        /// had run dry.
        fn write(&mut self, now: f64, period: &[i32]) -> (f64, bool) {
            let end = |c: &Card| c.began.map(|at| at + c.time_of(c.periods * PERIOD_FRAMES));
            let ran_dry = end(self).is_some_and(|end| end < now);
            if ran_dry || self.heard.is_empty() {
                (self.began, self.periods) = (None, 0);
                self.heard.push((f64::MAX, Vec::new()));
            }
            let room_at = end(self).map(|end| end - self.time_of((PERIODS - 1) * PERIOD_FRAMES));
            let at = room_at.map_or(now, |room_at| room_at.max(now));
            self.periods += 1;
            let (began, heard) = self.heard.last_mut().unwrap();
            heard.extend(period.iter().step_by(2));
            if self.periods == PERIODS {
                (*began, self.began) = (at, Some(at));
            }
            (at, ran_dry)
        }
    }

    /// A speaker in its own time, where nothing takes longer than it says here. The server's
    /// clock is the same as the speaker's.
    struct Speaker {
        engine: PlayoutEngine,
        slot: Arc<MixerSlot>,
        clock: MonotonicClock,
        filter: TimeFilter,
        rhythm: Rhythm,
        card: Card,
        start: Instant,
        /// When something happens next, in µs since the start: a tick, and the mixer.
        tick_at: f64,
        mix_at: f64,
        /// How much later than it should each of them comes, for each time in µs.
        late: fn(u32) -> (u32, u32),
        ticks: u32,
        mixes: u32,
    }

    impl Speaker {
        fn new() -> Speaker {
            let clock = MonotonicClock::new();
            // Later than any real moment, however busy this computer is.
            let start = Instant::now() + Duration::from_secs(60);
            let mut speaker = Speaker {
                engine: PlayoutEngine::new(0, false),
                slot: MixerSlot::new(),
                clock,
                filter: agreed(0),
                rhythm: Rhythm::default(),
                card: Card {
                    ppm: 0.0,
                    began: None,
                    periods: 0,
                    heard: Vec::new(),
                },
                start,
                tick_at: 0.0,
                mix_at: 0.0,
                late: |_| (0, 0),
                ticks: 0,
                mixes: 0,
            };
            speaker.start(pcm(48_000, 2, 16));
            speaker
        }

        fn start(&mut self, format: AudioFormat) {
            self.engine.on_stream_start(format).unwrap();
        }

        /// The server's time, this much after the start.
        fn ts(&self, ms: i64) -> i64 {
            self.clock.at(self.start) + ms * 1_000
        }

        fn send_as(&mut self, rate: u32, at_ms: i64, ms: u32, level: i16) {
            self.start(pcm(rate, 2, 16));
            let frames = rate as usize * ms as usize / 1_000;
            self.engine.on_audio_chunk(AudioChunk {
                timestamp_us: self.ts(at_ms),
                payload: &level.to_le_bytes().repeat(frames * 2),
            });
        }

        /// Sound of one level, to be heard at this moment.
        fn send(&mut self, at_ms: i64, ms: u32, level: i16) {
            self.send_as(48_000, at_ms, ms, level);
        }

        fn when(&self, us: f64) -> Instant {
            self.start + Duration::from_nanos((us * 1_000.0) as u64)
        }

        fn tick(&mut self) {
            let (clock, filter, slot) = (&self.clock, &self.filter, &self.slot);
            self.engine
                .tick(self.when(self.tick_at), clock, filter, slot);
            self.ticks += 1;
            let late = f64::from((self.late)(self.ticks).0);
            self.tick_at = self.tick_at.max(f64::from(self.ticks) * 5_000.0 + late);
        }

        fn mix(&mut self) {
            let mut out = [0; PERIOD_FRAMES as usize * 2];
            let due = self.rhythm.come(self.when(self.mix_at));
            mix(std::slice::from_ref(&self.slot), 0, &mut out);
            self.slot.mark(due);
            let (at, ran_dry) = self.card.write(self.mix_at + 300.0, &out);
            if ran_dry {
                self.rhythm.ran_dry();
            }
            self.mixes += 1;
            self.mix_at = at + f64::from((self.late)(self.mixes).1);
        }

        /// Lets time pass until this moment.
        fn run_until(&mut self, ms: u32) {
            let end = f64::from(ms) * 1_000.0;
            while self.tick_at.min(self.mix_at) < end {
                if self.tick_at <= self.mix_at {
                    self.tick();
                } else {
                    self.mix();
                }
            }
        }

        /// What is heard from one moment to another, as levels and how many frames long they are.
        fn levels(&mut self, from_ms: u32, to_ms: u32) -> Vec<(i32, usize)> {
            self.run_until(to_ms + 1);
            let mut sound = vec![0; to_ms as usize * 48];
            for (began, heard) in &self.card.heard {
                let first = (began * 0.048).round() as usize; // far too much if it hasn't begun
                for (place, sample) in sound.iter_mut().skip(first).zip(heard) {
                    *place = sample >> 16;
                }
            }
            let mut levels = Vec::<(i32, usize)>::new();
            for level in &sound[from_ms as usize * 48..] {
                match levels.last_mut() {
                    Some((last, n)) if last == level => *n += 1,
                    _ => levels.push((*level, 1)),
                }
            }
            levels
        }
    }

    /// The same levels, give or take the frame that a moment is rounded to.
    fn assert_levels(got: &[(i32, usize)], expected_ms: &[(i32, usize)]) {
        let is_same = |(got, expected): (&(i32, usize), &(i32, usize))| {
            got.0 == expected.0 && got.1.abs_diff(expected.1 * 48) <= 2
        };
        let all_same = got.len() == expected_ms.len() && got.iter().zip(expected_ms).all(is_same);
        assert!(all_same, "{got:?} instead of {expected_ms:?} ms");
    }

    #[test]
    fn it_is_heard_in_time_and_respects_mute() {
        let mut speaker = Speaker::new();
        speaker.send(300, 100, 1234);
        assert_levels(&speaker.levels(250, 450), &[(0, 50), (1234, 100), (0, 50)]);
        assert!(speaker.slot.is_active());

        // Muted, it goes on in time, only silently.
        speaker.engine.set_muted(true);
        speaker.send(1_000, 100, 1);
        speaker.run_until(1_080);
        speaker.engine.set_muted(false);
        speaker.send(1_300, 100, 2);
        let levels = speaker.levels(900, 1_450);
        assert_levels(&levels, &[(0, 400), (2, 100), (0, 50)]);
    }

    #[test]
    fn whatever_comes_too_late_is_left_out() {
        let mut speaker = Speaker::new();
        speaker.run_until(1_000);
        // From now on, something can be heard 91 ms later at the earliest.
        for i in 0..5 {
            speaker.send(960 + i * 50, 50, i as i16 + 1);
        }
        let levels = speaker.levels(950, 1_250);
        let [(0, _), (3, rest), (4, _), (5, _), (0, _)] = levels[..] else {
            panic!("{levels:?}");
        };
        // Most of the third one is gone, and what remains is in time.
        assert!(rest > 5 * 48 && rest < 30 * 48, "{levels:?}");
        assert_levels(&levels[2..], &[(4, 50), (5, 50), (0, 40)]);
    }

    #[test]
    fn a_gap_stays_a_gap() {
        for rate in [48_000, 44_100] {
            let mut speaker = Speaker::new();
            for (at, level) in [(300, 1_000), (330, 2_000), (500, 3_000)] {
                speaker.send_as(rate, at, 20, level);
            }
            let expected = [
                (0, 100),
                (1_000, 20),
                (0, 10),
                (2_000, 20),
                (0, 150),
                (3_000, 20),
                (0, 80),
            ];
            assert_levels(&speaker.levels(200, 600), &expected);
        }
    }

    #[test]
    fn rounded_timestamps_make_no_gaps() {
        let mut speaker = Speaker::new();
        for i in 0..200 {
            // 1024 frames are 21⅓ ms.
            let at_ms = 300 + i * 64 / 3;
            speaker.engine.on_audio_chunk(AudioChunk {
                timestamp_us: speaker.ts(at_ms),
                payload: &1i16.to_le_bytes().repeat(2_048),
            });
            speaker.run_until(at_ms as u32 - 200);
        }
        let levels = speaker.levels(200, 4_600);
        let [(0, before), (1, sound), (0, _)] = levels[..] else {
            panic!("{levels:?}");
        };
        assert!(before.abs_diff(100 * 48) <= 2 && sound.abs_diff(200 * 1_024) <= 48);
    }

    #[test]
    fn after_a_stall_it_is_in_time_again() {
        let mut speaker = Speaker::new();
        speaker.send(300, 100, 1);
        speaker.run_until(320);
        // This should have been here a little earlier.
        speaker.send(400, 100, 2);
        speaker.send(500, 100, 3);
        let levels = speaker.levels(290, 610);
        let [(0, _), (1, first), (0, gap), (2, second), (3, third), (0, _)] = levels[..] else {
            panic!("{levels:?}");
        };
        assert!(gap > 0 && gap < 20 * 48, "{levels:?}");
        assert!((gap + second).abs_diff(100 * 48) <= 2, "{levels:?}");
        assert!(first.abs_diff(100 * 48) <= 2 && third.abs_diff(100 * 48) <= 2);
    }

    #[test]
    fn a_clear_from_a_moment_on_keeps_what_comes_before() {
        let mut speaker = Speaker::new();
        for i in 0..10 {
            speaker.send(500 + i * 20, 20, i as i16 + 1);
        }
        let from = speaker.ts(600);
        speaker.engine.on_stream_clear(Some(from), &speaker.slot);
        assert_eq!(speaker.engine.queued_frames, 5 * 20 * 48);
        // The server goes on from there with something else.
        speaker.send(600, 50, 77);
        let expected = [1, 2, 3, 4, 5].map(|level| (level, 20));
        let expected = [&[(0, 10)], &expected[..], &[(77, 50), (0, 10)]].concat();
        assert_levels(&speaker.levels(490, 660), &expected);
    }

    #[test]
    fn nothing_is_heard_twice_after_a_clear() {
        let mut speaker = Speaker::new();
        for i in 0..3 {
            speaker.send(300 + i * 50, 50, i as i16 + 1);
        }
        // Part of the second one is on its way already, and can't be taken back any more.
        let from = speaker.ts(350);
        while speaker.engine.queue[0].current_server_ts_us() <= from {
            speaker.tick();
            speaker.mix();
        }
        speaker.engine.on_stream_clear(Some(from), &speaker.slot);
        assert!(speaker.engine.queue.is_empty());
        speaker.send(350, 100, 77);
        let levels = speaker.levels(290, 500);
        let [(0, _), (1, _), (2, already), (77, rest), (0, _)] = levels[..] else {
            panic!("{levels:?}");
        };
        assert!((already + rest).abs_diff(100 * 48) <= 2, "{levels:?}");
    }

    #[test]
    fn no_old_sound_comes_up_again() {
        // The sound card is far too fast, so everything has to be trimmed every other second. And
        // the format changes now and then.
        let mut speaker = Speaker::new();
        speaker.card.ppm = 500.0;
        for i in 0..300 {
            let rate = if i % 7 < 5 { 48_000 } else { 44_100 };
            speaker.send_as(rate, 300 + i * 100, 100, 100 * (i as i16 + 1));
            speaker.run_until(100 * i as u32);
        }
        let levels = speaker.levels(0, 31_000);
        let levels = &levels[1..levels.len() - 1];
        // Between two of them there may be a step on the way up, but only one.
        assert!(levels.is_sorted(), "{levels:?}");
        let (whole, steps): (Vec<_>, Vec<_>) = levels.iter().partition(|(_, n)| *n > 1);
        assert_eq!(whole.len(), 300, "{levels:?}");
        assert!(whole.iter().all(|(_, n)| n.abs_diff(4_800) < 20));
        assert!(steps.len() > 50, "nothing was trimmed");
    }

    /// A frame that was heard, the moment at which that was, and the one at which it should have
    /// been, both in µs since the start.
    struct Frame {
        which: f64,
        at: f64,
        due: f64,
    }

    /// Sound in which every frame says which one it is.
    struct Numbered {
        speaker: Speaker,
        rate: u32,
        pieces: usize,
    }

    impl Numbered {
        const BEGIN_MS: i64 = 500;

        fn new(rate: u32, card_ppm: f64, late: fn(u32) -> (u32, u32)) -> Numbered {
            let mut speaker = Speaker::new();
            (speaker.card.ppm, speaker.late) = (card_ppm, late);
            speaker.start(pcm(rate, 2, 24));
            Numbered {
                speaker,
                rate,
                pieces: 0,
            }
        }

        /// Plays for this long. Music Assistant sends pieces of 25 ms, more than a second ahead.
        fn play(&mut self, seconds: u32) {
            let first = self.speaker.ts(Self::BEGIN_MS);
            let frames = self.rate as usize / 40;
            for _ in 0..seconds * 40 {
                let from = self.pieces * frames;
                let numbers = from + 1..from + frames + 1;
                let payload = numbers.flat_map(|n| [&n.to_le_bytes()[..3]; 2].concat());
                self.speaker.engine.on_audio_chunk(AudioChunk {
                    timestamp_us: first + duration_us(from, self.rate),
                    payload: &payload.collect::<Vec<_>>(),
                });
                self.pieces += 1;
                let ahead = (self.pieces * 25).saturating_sub(1_200);
                self.speaker.run_until(ahead as u32);
            }
        }

        /// What was heard from one second to another. The clock was off by this much.
        fn heard(&self, from: u32, to: u32, off_us: i64) -> Vec<Frame> {
            let every = self.speaker.card.time_of(1);
            let mut frames = Vec::new();
            for (began, heard) in &self.speaker.card.heard {
                for (i, sample) in heard.iter().enumerate() {
                    let at = began + i as f64 * every;
                    if at >= f64::from(from) * 1e6 && at < f64::from(to) * 1e6 {
                        let which = f64::from(*sample) / 256.0 - 1.0;
                        let due = which * 1e6 / f64::from(self.rate) - off_us as f64;
                        let due = due + Self::BEGIN_MS as f64 * 1_000.0;
                        frames.push(Frame { which, at, due });
                    }
                }
            }
            assert!(frames.len() as u32 >= (to - from) * 47_900);
            frames
        }
    }

    /// Checks these for whether they are in time. Returns how many of them are what was sent.
    fn untouched(frames: &[Frame]) -> f64 {
        for Frame { which, at, due } in frames {
            let off = at - due;
            assert!(off.abs() < 1_000.0, "{which} is off by {off} µs at {at}");
        }
        let is_next = |pair: &&[Frame]| pair[1].which - pair[0].which == 1.0;
        frames.windows(2).filter(is_next).count() as f64 / frames.len() as f64
    }

    /// Nobody may hear that something is corrected.
    fn assert_smooth(frames: &[Frame]) {
        for (from, to) in frames.iter().zip(&frames[48 * 150..]) {
            let speed = (to.which - from.which) / 48.0 / ((to.at - from.at) / 1_000.0);
            assert!((speed - 1.0).abs() < 0.005, "speed {speed} at {}", from.at);
        }
    }

    /// The system is busy with other things now and then.
    fn busy(i: u32) -> (u32, u32) {
        match i % 997 {
            500 => (40_000, 50_000),
            n => (n * 7_907 % 1_500, n * 7_919 % 700),
        }
    }

    #[test]
    fn it_stays_in_time_and_leaves_the_sound_alone() {
        let mut easy = Numbered::new(48_000, 0.0, |_| (0, 0));
        easy.play(20);
        assert!(untouched(&easy.heard(1, 18, 0)) > 0.9999);
        // Two clocks differ by this much.
        for ppm in [60.0, -60.0] {
            let mut sound = Numbered::new(48_000, ppm, busy);
            sound.play(60);
            let heard = sound.heard(1, 58, 0);
            assert!(untouched(&heard) > 0.9);
            assert_smooth(&heard);
        }
        let mut sound = Numbered::new(44_100, 60.0, busy);
        sound.play(60);
        untouched(&sound.heard(1, 58, 0));
    }

    #[test]
    fn a_wrong_clock_is_put_right() {
        for off_us in [20_000, -20_000, 300_000, -300_000] {
            let mut sound = Numbered::new(48_000, 0.0, |_| (0, 0));
            sound.play(5);
            sound.speaker.filter = agreed(off_us);
            sound.play(20);
            untouched(&sound.heard(1, 3, 0));
            if off_us.abs() < HARD_SNAP_US {
                // Without anyone hearing it.
                assert_smooth(&sound.heard(1, 23, off_us));
                untouched(&sound.heard(15, 23, off_us));
            } else {
                untouched(&sound.heard(5, 23, off_us));
            }
        }
    }

    #[test]
    fn it_is_in_time_again_after_the_card_has_run_dry() {
        // The mixer is held up in the third second, for longer each time. The most difficult ones
        // are those that are hardly long enough.
        let stalls: [fn(u32) -> (u32, u32); 6] = [
            |i| (0, u32::from(i == 500) * 80_000),
            |i| (0, u32::from(i == 500) * 85_100),
            |i| (0, u32::from(i == 500) * 87_000),
            |i| (0, u32::from(i == 500) * 90_500),
            |i| (0, u32::from(i == 500) * 100_000),
            |i| (0, u32::from(i == 500) * 400_000),
        ];
        for (i, stall) in stalls.into_iter().enumerate() {
            let mut sound = Numbered::new(48_000, -100.0, stall);
            sound.play(20);
            assert_eq!(sound.speaker.card.heard.len(), if i == 0 { 1 } else { 2 });
            untouched(&sound.heard(1, 2, 0));
            untouched(&sound.heard(10, 18, 0));
        }
    }

    #[test]
    fn a_long_time_is_many_frames() {
        assert_eq!(frames_in(1_000_000, 48_000), 48_000);
        let as_many_as_fit_into_32_bits = (1i64 << 32) * 1_000_000 / 48_000 + 100;
        for us in [as_many_as_fit_into_32_bits, i64::MAX] {
            assert!(frames_in(us, 48_000) > MAX_QUEUED_FRAMES);
        }
    }

    #[test]
    fn odd_timestamps_do_no_harm() {
        const LATEST: i64 = 1 << 53;
        const DAY: i64 = 86_400_000_000;
        for offset in [0, 1_000_000_000_000_000] {
            let mut speaker = Speaker::new();
            speaker.filter = agreed(offset);
            let now = speaker.ts(0) + offset;
            for ts in [
                0,
                1,
                now - DAY,
                // As many frames as fit into 32 bits, and a bit.
                now - (1 << 32) * 1_000_000 / 48_000 - 10_000,
                now + DAY,
                LATEST,
                now + 100_000,
                now + 99_999,
            ] {
                for frames in [1, 7, 1_200, 7_200] {
                    speaker.engine.on_audio_chunk(AudioChunk {
                        timestamp_us: ts,
                        payload: &vec![0; frames * 4],
                    });
                }
                speaker.run_until(speaker.ticks * 5 + 50);
            }
            // It waits for the day to pass, until the server thinks better of it.
            assert!(!speaker.engine.queue.is_empty());
            speaker.engine.on_stream_clear(None, &speaker.slot);
            let at = speaker.ticks * 5 + 300;
            speaker.send(i64::from(at) + offset / 1_000, 100, 9);
            let levels = speaker.levels(at - 10, at + 110);
            assert_levels(&levels, &[(0, 10), (9, 100), (0, 10)]);
        }
    }

    #[test]
    fn another_delay_takes_effect_at_once() {
        let mut speaker = Speaker::new();
        for i in 0..30 {
            speaker.send(500 + i * 100, 100, i as i16 + 1);
        }
        // Everything is heard 20 ms earlier for a while.
        speaker.run_until(1_500);
        speaker.engine.set_output_delay_ms(20);
        speaker.run_until(2_500);
        speaker.engine.set_output_delay_ms(0);
        for (from, to, off) in [(450, 1_450, 50), (1_750, 2_450, 30), (2_750, 3_450, 50)] {
            let levels = speaker.levels(from, to);
            let (last, whole) = levels.split_last().unwrap();
            assert_levels(&whole[..1], &[(whole[0].0, off)]);
            assert!(whole[1..].iter().all(|l| l.1.abs_diff(100 * 48) <= 2));
            assert_levels(&[*last], &[(last.0, 100 - off)]);
        }
    }

    #[test]
    fn a_whole_buffer_fits_in_any_format() {
        for format in supported_formats() {
            let mut engine = PlayoutEngine::new(0, false);
            let (bytes, frame) = (4_096, usize::from(format.channels * format.bit_depth / 8));
            engine.on_stream_start(format.clone()).unwrap();
            let mut sent = 0;
            while sent + bytes <= BUFFER_CAPACITY_BYTES as usize {
                engine.on_audio_chunk(AudioChunk {
                    timestamp_us: sent as i64,
                    payload: &vec![0; bytes],
                });
                sent += bytes;
            }
            assert_eq!(engine.queue[0].server_ts_us, 0, "{format:?}");
            assert_eq!(engine.queued_frames, sent / bytes * (bytes / frame));
            // However small the pieces are, there is a limit.
            for i in 0..2 * MAX_QUEUED_CHUNKS {
                engine.on_audio_chunk(AudioChunk {
                    timestamp_us: i as i64,
                    payload: &vec![0; frame],
                });
            }
            assert_eq!(engine.queue.len(), MAX_QUEUED_CHUNKS);
            assert_eq!(engine.queued_frames, MAX_QUEUED_CHUNKS);
            // Whoever sends more than that loses the oldest.
            engine.on_audio_chunk(AudioChunk {
                timestamp_us: 1,
                payload: &vec![0; MAX_QUEUED_FRAMES * frame],
            });
            assert_eq!(engine.queue.len(), 1);
        }
    }

    #[test]
    fn a_format_that_was_not_offered_is_an_error() {
        let mut engine = PlayoutEngine::new(0, false);
        let good = pcm(48_000, 2, 16);
        engine.on_stream_start(good.clone()).unwrap();
        let opus = AudioFormat {
            codec: "opus".into(),
            ..good.clone()
        };
        let rates = [0, 1, 8_000, 96_000].map(|rate| pcm(rate, 2, 16));
        let others = [
            opus,
            pcm(48_000, 3, 16),
            pcm(48_000, 2, 8),
            pcm(48_000, 2, 32),
        ];
        for bad in rates.into_iter().chain(others) {
            assert!(engine.on_stream_start(bad.clone()).is_err(), "{bad:?}");
        }
        assert_eq!(engine.format(), Some(&good));
    }

    #[test]
    fn silence_comes_at_once() {
        let mut speaker = Speaker::new();
        for i in 0..5 {
            speaker.send(300 + i * 100, 100, 1);
        }
        speaker.run_until(400);
        assert!(speaker.slot.is_active() && speaker.slot.available() > 0);

        let Speaker { engine, slot, .. } = &mut speaker;
        engine.stop(slot);
        assert!(!slot.is_active() && slot.available() == 0);
        assert!(!engine.is_active() && engine.format().is_none());
        // This one was still on its way.
        speaker.engine.on_audio_chunk(AudioChunk {
            timestamp_us: speaker.ts(700),
            payload: &[1; 9_600],
        });
        let levels = speaker.levels(200, 1_000);
        let [(0, _), (1, sound), (0, _)] = levels[..] else {
            panic!("{levels:?}");
        };
        // Only what the sound card had already.
        assert!(sound.abs_diff(190 * 48) < 10 * 48, "{levels:?}");
        assert!(speaker.engine.queue.is_empty() && !speaker.slot.is_active());
    }

    #[test]
    fn a_mixer_that_sleeps_is_waited_for() {
        let mut speaker = Speaker::new();
        speaker.run_until(300);
        // Nobody comes for sound for ten seconds. Meanwhile, a tick only wakes the mixer up.
        speaker.mix_at += 10_000_000.0;
        speaker.run_until(400);
        speaker.send(10_000, 1_000, 1);
        speaker.run_until(10_250);
        assert!(speaker.slot.is_active() && speaker.slot.available() == 0);
        let levels = speaker.levels(10_250, 11_100);
        let [(0, late), (1, sound), (0, _)] = levels[..] else {
            panic!("{levels:?}");
        };
        // It plays as soon as it can, and then in time.
        assert!(late < 200 * 48, "{levels:?}");
        assert!((late + sound).abs_diff(750 * 48) <= 2, "{levels:?}");
    }
}
