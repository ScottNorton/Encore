//! Sendspin PCM decoder and timestamp-synchronized playout engine.
//!
//! Decodes little-endian signed 16-bit and 24-bit PCM chunks (mono or stereo)
//! into 32-bit stereo interleaved samples and schedules them into Encore's
//! lock-free 48 kHz [`MixerSlot`] using the Sendspin [`TimeFilter`]:
//! - Bit-exact zero-resampling passthrough at 48 kHz when within ±250 µs of target.
//! - Smooth, inaudible ASRC drift trim via [`AdaptiveResampler`] (capped at ±4000 ppm,
//!   within spec §14.1's ±0.5% bound) for clock drift or 44.1 kHz sources.
//! - One-shot snap on startup or large discontinuities (> 25 ms).
//! - Independent `muted` state that advances the schedule silently so unmuting
//!   stays phase-locked to the group.

use super::clock::TimeFilter;
use super::protocol::{AudioChunk, AudioFormatSpec, PlayerStreamConfig};
use crate::audio::mixer::MixerSlot;
use crate::audio::resample::AdaptiveResampler;
use std::collections::VecDeque;
use tracing::{debug, warn};

/// Encore's native ALSA mixer output rate (Hz).
pub const MIXER_RATE: u32 = 48_000;

/// Stereo interleaved i32 samples per millisecond at 48 kHz.
const SAMPLES_PER_MS: usize = (MIXER_RATE as usize * 2) / 1000; // 96

/// Approximate hardware + ALSA ring latency after `MixerSlot` (4096 frames @ 48 kHz ≈ 85.3 ms).
pub const HW_LATENCY_US: i64 = 85_000;

/// Target pre-fill kept inside `MixerSlot` so the 5.33 ms ALSA mixer thread never underruns.
const PREFILL_US: i64 = 35_000;

/// Upper bound on `MixerSlot` pre-fill during pacing to keep `stream/clear` responsive.
const MAX_SLOT_FILL_US: i64 = 60_000;

/// Deadband around target playout time (µs): zero correction, bit-exact at 48 kHz.
const SOFT_DEADBAND_US: i64 = 250;

/// Error threshold (µs) above which we snap in one shot instead of soft-correcting.
const HARD_SNAP_US: i64 = 25_000;

/// Maximum continuous ASRC speed correction (ppm). Spec §14.1 caps at ±5000 ppm (±0.5%).
const MAX_CORRECTION_PPM: f64 = 4_000.0;

/// Advertised player `buffer_capacity` in bytes (512 KiB ≈ 1.8 s @ 48 kHz/24-bit stereo).
pub const BUFFER_CAPACITY_BYTES: u32 = 524_288;

/// Advertised startup lead time hint (ms): covers AudioSubsystem wake + ALSA fill.
pub const REQUIRED_LEAD_TIME_MS: u32 = 150;

/// Advertised minimum steady-state buffer duration (ms) for Wi-Fi jitter absorption.
pub const MIN_BUFFER_MS: u32 = 100;

/// Hard safety cap on queued decoded samples in memory (~4 seconds of stereo i32).
const MAX_QUEUED_FRAMES: usize = (MIXER_RATE as usize) * 4;

/// Supported V1 PCM formats in priority order (first = preferred).
///
/// Native 48 kHz stereo PCM is listed first so Music Assistant sends audio at
/// Encore's native mixer rate with zero resampling and zero codec CPU load.
/// 44.1 kHz and mono 16-bit formats are included for full spec §12.1 compliance.
pub fn supported_pcm_formats() -> Vec<AudioFormatSpec> {
    vec![
        AudioFormatSpec {
            codec: "pcm".into(),
            channels: 2,
            sample_rate: 48_000,
            bit_depth: 24,
        },
        AudioFormatSpec {
            codec: "pcm".into(),
            channels: 2,
            sample_rate: 48_000,
            bit_depth: 16,
        },
        AudioFormatSpec {
            codec: "pcm".into(),
            channels: 2,
            sample_rate: 44_100,
            bit_depth: 24,
        },
        AudioFormatSpec {
            codec: "pcm".into(),
            channels: 2,
            sample_rate: 44_100,
            bit_depth: 16,
        },
        AudioFormatSpec {
            codec: "pcm".into(),
            channels: 1,
            sample_rate: 48_000,
            bit_depth: 16,
        },
        AudioFormatSpec {
            codec: "pcm".into(),
            channels: 1,
            sample_rate: 44_100,
            bit_depth: 16,
        },
    ]
}

/// Return true only when `cfg` matches an entry in [`supported_pcm_formats()`].
pub fn is_supported_pcm_format(cfg: &PlayerStreamConfig) -> bool {
    supported_pcm_formats().iter().any(|spec| {
        spec.codec == cfg.codec
            && spec.sample_rate == cfg.sample_rate
            && spec.channels == cfg.channels
            && spec.bit_depth == cfg.bit_depth
    })
}

/// Decode little-endian signed 16-bit or 24-bit PCM (mono or stereo) into
/// stereo interleaved `i32` samples scaled to full 32-bit range.
pub fn decode_pcm_to_stereo_i32(payload: &[u8], channels: u8, bit_depth: u8) -> Option<Vec<i32>> {
    let bytes_per_sample: usize = match bit_depth {
        16 => 2,
        24 => 3,
        _ => return None,
    };
    if channels != 1 && channels != 2 {
        return None;
    }
    let frame_bytes = bytes_per_sample * (channels as usize);
    let frames = payload.len() / frame_bytes;
    if frames == 0 {
        return Some(Vec::new());
    }

    let mut out = Vec::with_capacity(frames * 2);
    match (bit_depth, channels) {
        (16, 2) => {
            for chunk in payload.chunks_exact(4) {
                let l = (i16::from_le_bytes([chunk[0], chunk[1]]) as i32) << 16;
                let r = (i16::from_le_bytes([chunk[2], chunk[3]]) as i32) << 16;
                out.push(l);
                out.push(r);
            }
        }
        (16, 1) => {
            for chunk in payload.chunks_exact(2) {
                let s = (i16::from_le_bytes([chunk[0], chunk[1]]) as i32) << 16;
                out.push(s);
                out.push(s);
            }
        }
        (24, 2) => {
            for chunk in payload.chunks_exact(6) {
                // 3-byte LE signed 24-bit left-aligned into i32 (exact sign extension).
                let l = i32::from_le_bytes([0, chunk[0], chunk[1], chunk[2]]);
                let r = i32::from_le_bytes([0, chunk[3], chunk[4], chunk[5]]);
                out.push(l);
                out.push(r);
            }
        }
        (24, 1) => {
            for chunk in payload.chunks_exact(3) {
                let s = i32::from_le_bytes([0, chunk[0], chunk[1], chunk[2]]);
                out.push(s);
                out.push(s);
            }
        }
        _ => return None,
    }
    Some(out)
}

#[derive(Debug, Clone)]
struct QueuedChunk {
    server_ts_us: i64,
    sample_rate: u32,
    samples: Vec<i32>,
    frame_offset: usize,
}

impl QueuedChunk {
    fn total_frames(&self) -> usize {
        self.samples.len() / 2
    }

    fn remaining_frames(&self) -> usize {
        self.total_frames().saturating_sub(self.frame_offset)
    }

    fn current_server_ts_us(&self) -> i64 {
        let offset_us = (self.frame_offset as i64 * 1_000_000) / self.sample_rate as i64;
        self.server_ts_us + offset_us
    }

    fn remaining_duration_us(&self) -> i64 {
        (self.remaining_frames() as i64 * 1_000_000) / self.sample_rate as i64
    }
}

/// Synchronized PCM playout engine feeding a [`MixerSlot`].
pub struct PlayoutEngine {
    queue: VecDeque<QueuedChunk>,
    queued_frames: usize,
    active_format: Option<PlayerStreamConfig>,
    stream_active: bool,
    ending: bool,
    started: bool,
    muted: bool,
    output_delay_ms: u32,
    resampler: AdaptiveResampler,
    resampler_rate: u32,
    scratch: Vec<i32>,
}

impl PlayoutEngine {
    pub fn new(output_delay_ms: u32) -> Self {
        Self {
            queue: VecDeque::new(),
            queued_frames: 0,
            active_format: None,
            stream_active: false,
            ending: false,
            started: false,
            muted: false,
            output_delay_ms: output_delay_ms.min(5000),
            resampler: AdaptiveResampler::new(MIXER_RATE, MIXER_RATE),
            resampler_rate: MIXER_RATE,
            scratch: Vec::with_capacity(4096),
        }
    }

    pub fn is_active(&self) -> bool {
        self.stream_active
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

    pub fn set_output_delay_ms(&mut self, delay_ms: u32) {
        self.output_delay_ms = delay_ms.min(5000);
    }

    /// Handle `stream/start` player configuration (spec §12.4).
    ///
    /// Rejects any format not in [`supported_pcm_formats()`], clearing active stream state.
    /// If a stream is already active, keeps queued chunks in their previous format
    /// and applies the new format to subsequent chunks (seamless mid-stream switch).
    pub fn on_stream_start(&mut self, cfg: PlayerStreamConfig) {
        if !is_supported_pcm_format(&cfg) {
            warn!(
                "Sendspin: rejecting unsupported stream format codec={} rate={} ch={} bit={}",
                cfg.codec, cfg.sample_rate, cfg.channels, cfg.bit_depth
            );
            self.active_format = None;
            self.stream_active = false;
            self.ending = false;
            self.started = false;
            self.queue.clear();
            self.queued_frames = 0;
            return;
        }
        let was_active = self.stream_active && !self.ending;
        self.active_format = Some(cfg);
        self.stream_active = true;
        self.ending = false;
        if !was_active {
            self.started = false;
        }
    }

    /// Decode and enqueue a binary audio chunk (message type 4).
    pub fn on_audio_chunk(&mut self, chunk: AudioChunk<'_>) {
        if !self.stream_active || self.ending {
            return;
        }
        let Some(ref cfg) = self.active_format else {
            return;
        };
        if !is_supported_pcm_format(cfg) {
            warn!(
                "Sendspin: unsupported stream format codec={} rate={} ch={} bit={}",
                cfg.codec, cfg.sample_rate, cfg.channels, cfg.bit_depth
            );
            return;
        }
        let Some(samples) = decode_pcm_to_stereo_i32(chunk.payload, cfg.channels, cfg.bit_depth)
        else {
            warn!(
                "Sendspin: unsupported PCM layout {}ch/{}bit",
                cfg.channels, cfg.bit_depth
            );
            return;
        };
        let frames = samples.len() / 2;
        if frames == 0 {
            return;
        }

        // Enforce memory cap by evicting oldest frames if a misbehaving server over-sends.
        while self.queued_frames + frames > MAX_QUEUED_FRAMES {
            if let Some(old) = self.queue.pop_front() {
                self.queued_frames = self.queued_frames.saturating_sub(old.remaining_frames());
            } else {
                break;
            }
        }

        self.queued_frames += frames;
        self.queue.push_back(QueuedChunk {
            server_ts_us: chunk.timestamp_us,
            sample_rate: cfg.sample_rate,
            samples,
            frame_offset: 0,
        });
    }

    /// Handle `stream/clear` (spec §12.5).
    ///
    /// Without `from_timestamp`, discards all buffered audio and resets startup state.
    /// With `from_timestamp`, keeps buffered audio strictly before `from_timestamp`
    /// and discards everything at or after it.
    pub fn on_stream_clear(&mut self, from_timestamp_us: Option<i64>, slot: &MixerSlot) {
        match from_timestamp_us {
            None => {
                self.queue.clear();
                self.queued_frames = 0;
                self.started = false;
                self.resampler = AdaptiveResampler::new(self.resampler_rate, MIXER_RATE);
                slot.clear();
            }
            Some(cutoff_ts) => {
                let mut kept = VecDeque::new();
                let mut kept_frames = 0usize;
                for mut chunk in self.queue.drain(..) {
                    let start_ts = chunk.current_server_ts_us();
                    if start_ts >= cutoff_ts {
                        continue;
                    }
                    let end_ts = start_ts + chunk.remaining_duration_us();
                    if end_ts > cutoff_ts {
                        let keep_us = cutoff_ts - start_ts;
                        let keep_frames =
                            ((keep_us * chunk.sample_rate as i64) / 1_000_000) as usize;
                        let new_total =
                            (chunk.frame_offset + keep_frames).min(chunk.total_frames());
                        chunk.samples.truncate(new_total * 2);
                    }
                    let rem = chunk.remaining_frames();
                    if rem > 0 {
                        kept_frames += rem;
                        kept.push_back(chunk);
                    }
                }
                self.queue = kept;
                self.queued_frames = kept_frames;
            }
        }
    }

    /// Handle `stream/end`: allow remaining queued audio to finish playing, then deactivate.
    pub fn on_stream_end(&mut self) {
        if self.stream_active {
            self.ending = true;
        }
    }

    /// Stop output immediately and clear all buffers (role removal, disconnect, suspend).
    pub fn stop_immediately(&mut self, slot: &MixerSlot) {
        self.queue.clear();
        self.queued_frames = 0;
        self.stream_active = false;
        self.ending = false;
        self.started = false;
        self.active_format = None;
        slot.clear();
        slot.set_active(false);
    }

    /// Periodic playout tick (~5 ms): pushes synchronized audio frames into `slot`.
    pub fn tick(&mut self, now_us: i64, filter: &TimeFilter, slot: &MixerSlot) {
        if !self.stream_active {
            return;
        }

        let mut slot_frames = slot.available() / 2;
        let mut slot_us = (slot_frames as i64 * 1_000_000) / MIXER_RATE as i64;
        if slot_us >= MAX_SLOT_FILL_US {
            return;
        }

        let delay_us = (self.output_delay_ms as i64) * 1_000;

        while slot_us < PREFILL_US {
            let Some(front) = self.queue.front_mut() else {
                break;
            };
            if front.remaining_frames() == 0 {
                self.queue.pop_front();
                continue;
            }

            let Some(local_target_raw) = filter.compute_client_time(front.current_server_ts_us())
            else {
                // Clock not synchronized yet — wait.
                break;
            };
            let target_local_us = local_target_raw - delay_us;
            let playout_cursor_us = now_us + HW_LATENCY_US + slot_us;

            if !self.started {
                // Drop chunks that are completely in the past.
                let chunk_end_us = target_local_us + front.remaining_duration_us();
                if chunk_end_us <= now_us + HW_LATENCY_US {
                    let dropped = front.remaining_frames();
                    self.queued_frames = self.queued_frames.saturating_sub(dropped);
                    self.queue.pop_front();
                    continue;
                }

                // Wait until startup falls within our pre-fill horizon so we don't stuff
                // seconds of leading silence into the MixerSlot.
                if target_local_us > now_us + HW_LATENCY_US + PREFILL_US {
                    break;
                }

                if target_local_us > playout_cursor_us {
                    let lead_us = target_local_us - playout_cursor_us;
                    let silence_frames = ((lead_us * MIXER_RATE as i64) / 1_000_000) as usize;
                    if silence_frames > 0 {
                        let pushed_frames = push_silence(slot, silence_frames);
                        slot_frames += pushed_frames;
                        slot_us = (slot_frames as i64 * 1_000_000) / MIXER_RATE as i64;
                    }
                } else if target_local_us < playout_cursor_us {
                    let late_us = playout_cursor_us - target_local_us;
                    let skip_frames = ((late_us * front.sample_rate as i64) / 1_000_000) as usize;
                    let actual_skip = skip_frames.min(front.remaining_frames());
                    front.frame_offset += actual_skip;
                    self.queued_frames = self.queued_frames.saturating_sub(actual_skip);
                    if front.remaining_frames() == 0 {
                        self.queue.pop_front();
                        continue;
                    }
                }

                slot.set_active(true);
                self.started = true;
                debug!(
                    "Sendspin: playout started (target={}us, cursor={}us)",
                    target_local_us, playout_cursor_us
                );
                continue;
            }

            // Steady-state synchronization error: positive = playing late, negative = playing early.
            let err_us = playout_cursor_us - target_local_us;

            if err_us > HARD_SNAP_US {
                // Behind schedule by > 25 ms: drop leading frames in one shot to catch up.
                let skip_frames = ((err_us * front.sample_rate as i64) / 1_000_000) as usize;
                let actual_skip = skip_frames.max(1).min(front.remaining_frames());
                front.frame_offset += actual_skip;
                self.queued_frames = self.queued_frames.saturating_sub(actual_skip);
                if front.remaining_frames() == 0 {
                    self.queue.pop_front();
                }
                continue;
            }

            if err_us < -HARD_SNAP_US {
                // Ahead of schedule by > 25 ms (gap in timestamps): bridge with silence.
                let gap_us = (-err_us).min(PREFILL_US - slot_us);
                let silence_frames = ((gap_us * MIXER_RATE as i64) / 1_000_000) as usize;
                if silence_frames == 0 {
                    break;
                }
                let pushed_frames = push_silence(slot, silence_frames);
                slot_frames += pushed_frames;
                slot_us = (slot_frames as i64 * 1_000_000) / MIXER_RATE as i64;
                if pushed_frames == 0 {
                    break;
                }
                continue;
            }

            // Compute smooth proportional ASRC correction (spec §14.1 <= ±0.5%).
            let corr_ppm = if err_us.abs() <= SOFT_DEADBAND_US {
                0.0
            } else {
                (err_us as f64 / 5.0).clamp(-MAX_CORRECTION_PPM, MAX_CORRECTION_PPM)
            };

            // Cap per-iteration write to ~20 ms so we never overshoot MAX_SLOT_FILL_US.
            let max_frames_this_step = (SAMPLES_PER_MS / 2) * 20;
            let take_frames = front.remaining_frames().min(max_frames_this_step);
            let sample_start = front.frame_offset * 2;
            let sample_end = (front.frame_offset + take_frames) * 2;
            let chunk_rate = front.sample_rate;

            let written_samples = if chunk_rate == MIXER_RATE && corr_ppm == 0.0 {
                // Bit-exact zero-resample fast path.
                if self.muted {
                    push_silence(slot, take_frames) * 2
                } else {
                    slot.push(&front.samples[sample_start..sample_end])
                }
            } else {
                if self.resampler_rate != chunk_rate {
                    self.resampler = AdaptiveResampler::new(chunk_rate, MIXER_RATE);
                    self.resampler_rate = chunk_rate;
                }
                self.resampler.set_correction_ppm(corr_ppm);
                self.scratch.clear();
                self.resampler
                    .process(&front.samples[sample_start..sample_end], &mut self.scratch);
                if self.muted {
                    self.scratch.fill(0);
                }
                slot.push(&self.scratch)
            };

            front.frame_offset += take_frames;
            self.queued_frames = self.queued_frames.saturating_sub(take_frames);
            if front.remaining_frames() == 0 {
                self.queue.pop_front();
            }

            slot_frames += written_samples / 2;
            slot_us = (slot_frames as i64 * 1_000_000) / MIXER_RATE as i64;
            if written_samples == 0 {
                break;
            }
        }

        // Complete stream/end drain once both our queue and MixerSlot are empty.
        if self.ending && self.queue.is_empty() && slot.available() == 0 {
            self.stream_active = false;
            self.ending = false;
            self.started = false;
            slot.set_active(false);
        }
    }
}

/// Push `frames` stereo silence frames into `slot`, returning frames actually written.
fn push_silence(slot: &MixerSlot, frames: usize) -> usize {
    const CHUNK_SAMPLES: usize = 512;
    let zeros = [0i32; CHUNK_SAMPLES];
    let mut remaining = frames * 2;
    let mut total_written = 0usize;
    while remaining > 0 {
        let n = remaining.min(CHUNK_SAMPLES);
        let w = slot.push(&zeros[..n]);
        total_written += w;
        if w < n {
            break;
        }
        remaining -= n;
    }
    total_written / 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_pcm_16bit_stereo_and_mono() {
        let stereo_bytes: Vec<u8> = [1000i16, -2000i16]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let out = decode_pcm_to_stereo_i32(&stereo_bytes, 2, 16).unwrap();
        assert_eq!(out, vec![1000i32 << 16, (-2000i32) << 16]);

        let mono_bytes: Vec<u8> = [32767i16].iter().flat_map(|s| s.to_le_bytes()).collect();
        let out = decode_pcm_to_stereo_i32(&mono_bytes, 1, 16).unwrap();
        assert_eq!(out, vec![32767i32 << 16, 32767i32 << 16]);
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
        let out = decode_pcm_to_stereo_i32(&raw, 2, 24).unwrap();
        assert_eq!(out, vec![0x7FFF_FF00, -256, i32::MIN, 0]);
    }

    fn synced_filter(offset: i64) -> TimeFilter {
        let mut f = TimeFilter::new();
        assert!(f.update(offset, 500, 1_000_000));
        assert!(f.update(offset, 500, 2_000_000));
        f
    }

    #[test]
    fn playout_engine_schedules_bit_exact_and_respects_mute() {
        let slot = MixerSlot::new();
        let mut engine = PlayoutEngine::new(0);
        let filter = synced_filter(0); // server_time == client_time

        engine.on_stream_start(PlayerStreamConfig {
            codec: "pcm".into(),
            sample_rate: 48_000,
            channels: 2,
            bit_depth: 16,
            codec_header: None,
        });

        // 480 frames = 10 ms at 48 kHz
        let pcm: Vec<u8> = (0..480)
            .flat_map(|_| [1234i16.to_le_bytes(), (-1234i16).to_le_bytes()].concat())
            .collect();
        let now_us = 3_000_000;
        let play_ts = now_us + HW_LATENCY_US; // ready immediately
        engine.on_audio_chunk(AudioChunk {
            timestamp_us: play_ts,
            send_ahead_us: 100_000,
            payload: &pcm,
        });

        engine.tick(now_us, &filter, &slot);
        assert!(slot.is_active());
        assert_eq!(slot.available(), 480 * 2);

        let mut out = vec![0i32; 480 * 2];
        slot.read_copy(&mut out);
        assert_eq!(out[0], 1234i32 << 16);
        assert_eq!(out[1], (-1234i32) << 16);

        // Now mute and feed another 10 ms chunk — output should be silence while staying active.
        engine.set_muted(true);
        engine.on_audio_chunk(AudioChunk {
            timestamp_us: play_ts + 10_000,
            send_ahead_us: 100_000,
            payload: &pcm,
        });
        engine.tick(now_us + 10_000, &filter, &slot);
        let mut muted_out = vec![1i32; 480 * 2];
        let n = slot.read_copy(&mut muted_out);
        assert_eq!(n, 480 * 2);
        assert!(muted_out.iter().all(|&s| s == 0));
    }

    #[test]
    fn stream_clear_with_from_timestamp_preserves_earlier_audio() {
        let slot = MixerSlot::new();
        let mut engine = PlayoutEngine::new(0);
        engine.on_stream_start(PlayerStreamConfig {
            codec: "pcm".into(),
            sample_rate: 48_000,
            channels: 2,
            bit_depth: 16,
            codec_header: None,
        });

        // Two 10 ms chunks at t=1_000_000 and t=1_010_000
        let pcm = vec![0u8; 480 * 4];
        engine.on_audio_chunk(AudioChunk {
            timestamp_us: 1_000_000,
            send_ahead_us: 100_000,
            payload: &pcm,
        });
        engine.on_audio_chunk(AudioChunk {
            timestamp_us: 1_010_000,
            send_ahead_us: 100_000,
            payload: &pcm,
        });
        assert_eq!(engine.queued_frames, 960);

        // Clear from halfway through first chunk (t=1_005_000): should keep 240 frames
        engine.on_stream_clear(Some(1_005_000), &slot);
        assert_eq!(engine.queued_frames, 240);
        assert_eq!(engine.queue.len(), 1);
    }

    #[test]
    fn rejects_unsupported_formats_and_resets_state() {
        let mut engine = PlayoutEngine::new(0);
        engine.on_stream_start(PlayerStreamConfig {
            codec: "pcm".into(),
            sample_rate: 48_000,
            channels: 2,
            bit_depth: 16,
            codec_header: None,
        });
        assert!(engine.is_active());

        let bad_formats = [
            PlayerStreamConfig {
                codec: "pcm".into(),
                sample_rate: 0,
                channels: 2,
                bit_depth: 16,
                codec_header: None,
            },
            PlayerStreamConfig {
                codec: "pcm".into(),
                sample_rate: 1,
                channels: 2,
                bit_depth: 16,
                codec_header: None,
            },
            PlayerStreamConfig {
                codec: "pcm".into(),
                sample_rate: 8_000,
                channels: 2,
                bit_depth: 16,
                codec_header: None,
            },
            PlayerStreamConfig {
                codec: "pcm".into(),
                sample_rate: 96_000,
                channels: 2,
                bit_depth: 16,
                codec_header: None,
            },
            PlayerStreamConfig {
                codec: "opus".into(),
                sample_rate: 48_000,
                channels: 2,
                bit_depth: 16,
                codec_header: None,
            },
            PlayerStreamConfig {
                codec: "pcm".into(),
                sample_rate: 48_000,
                channels: 3,
                bit_depth: 16,
                codec_header: None,
            },
            PlayerStreamConfig {
                codec: "pcm".into(),
                sample_rate: 48_000,
                channels: 2,
                bit_depth: 8,
                codec_header: None,
            },
            PlayerStreamConfig {
                codec: "pcm".into(),
                sample_rate: 48_000,
                channels: 2,
                bit_depth: 32,
                codec_header: None,
            },
        ];

        for bad in bad_formats {
            assert!(!is_supported_pcm_format(&bad), "should reject {bad:?}");
            engine.on_stream_start(bad);
            assert!(!engine.is_active());
            assert_eq!(engine.queued_frames, 0);
            engine.on_audio_chunk(AudioChunk {
                timestamp_us: 1_000_000,
                send_ahead_us: 100_000,
                payload: &[0u8; 64],
            });
            assert_eq!(engine.queued_frames, 0);
        }
    }

    #[test]
    fn behind_schedule_tick_always_advances_and_terminates() {
        let slot = MixerSlot::new();
        let mut engine = PlayoutEngine::new(0);
        let filter = synced_filter(0);

        engine.stream_active = true;
        engine.started = true;
        // Inject a synthetic chunk with sample_rate = 1 (which would have given
        // skip_frames = 0 without the .max(1) defense-in-depth guard).
        engine.queue.push_back(QueuedChunk {
            server_ts_us: 0,
            sample_rate: 1,
            samples: vec![0i32; 8],
            frame_offset: 0,
        });
        engine.queued_frames = 4;

        // err_us = ~50 ms (> HARD_SNAP_US) => (50_000 * 1) / 1_000_000 == 0.
        // Guard skips 1 frame (leaving 3), which shifts the next frame to +1 s so tick exits cleanly.
        engine.tick(50_000, &filter, &slot);
        assert_eq!(engine.queued_frames, 3);
        assert_eq!(engine.queue.len(), 1);
    }
}
