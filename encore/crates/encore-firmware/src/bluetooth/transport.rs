//! A2DP transport reader — RTP packet parsing and multi-codec decode pipeline.
//!
//! When a phone connects via A2DP, the AVDTP state machine accepts a media
//! transport L2CAP socket. This module reads RTP packets from that socket,
//! strips headers, decodes audio (SBC, aptX, or aptX HD), and pushes PCM
//! into a MixerSlot.

use crate::audio::mixer::MixerSlot;
use crate::audio::resample::{AdaptiveResampler, LatencyServo, ServoVerdict};
use crate::bluetooth::aptx::{AptxDecoder, APTX_MAX_SAMPLES};
use crate::bluetooth::sbc::{SbcDecoder, SBC_MAX_SAMPLES};
use crate::bluetooth::A2dpCodec;
use anyhow::{Context, Result};
use std::io::Read;
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::{debug, info, warn};

/// Sets the reader's `running` flag false on drop, so the AVDTP state machine
/// always learns when a reader thread exits — even on early return or panic.
///
/// The media read is a plain blocking read (full L2CAP SDUs, one RTP packet
/// per read — do NOT add SO_RCVTIMEO, it fragments the SDU on this kernel and
/// shreds the decode). A paused stream just parks the reader here harmlessly;
/// CLOSE/disconnect close the channel, so the read returns EOF/error and the
/// reader exits, clearing this flag.
struct RunningGuard(Arc<AtomicBool>);
impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Mixer/PCM output sample rate.
const MIXER_RATE: u32 = 48000;

/// Default latency-servo target when the config leaves it unset (ms).
const DEFAULT_LATENCY_TARGET_MS: u16 = 100;
/// Config clamp: below this the buffer can't ride out normal A2DP burst
/// pacing; above it lip sync is unwatchable anyway.
const LATENCY_TARGET_RANGE_MS: std::ops::RangeInclusive<u16> = 40..=400;

/// Resolve the configured target (0/absent = default) into a safe value.
pub fn resolve_latency_target_ms(configured: u16) -> u32 {
    let t = if configured == 0 {
        DEFAULT_LATENCY_TARGET_MS
    } else {
        configured
    };
    t.clamp(
        *LATENCY_TARGET_RANGE_MS.start(),
        *LATENCY_TARGET_RANGE_MS.end(),
    ) as u32
}

/// Resample a decoded chunk and push it into the mixer slot, steered by the
/// latency servo: the servo watches the slot fill (the device's own measure of
/// how far behind the live stream it is), trims the resample ratio to hold the
/// fill at the target — clock drift between the source and our DAC never
/// accumulates — and, when the stream has fallen catastrophically behind,
/// drops whole chunks until we've caught back up.
fn resample_servo_push(
    resampler: &mut AdaptiveResampler,
    servo: &mut LatencyServo,
    slot: &MixerSlot,
    pcm: &[i32],
    scratch: &mut Vec<i32>,
    codec_name: &str,
) {
    match servo.update(slot.available()) {
        ServoVerdict::Skip => {
            // Chunk deliberately dropped: catch-up at real-time rate.
            if servo.skipped_chunks == 1 || servo.skipped_chunks.is_multiple_of(500) {
                warn!(
                    "BT A2DP {}: behind live stream (buffer {} ms), skipping to catch up (total skipped {})",
                    codec_name,
                    servo.latency_ms(),
                    servo.skipped_chunks
                );
            }
        }
        ServoVerdict::Correct(ppm) => {
            resampler.set_correction_ppm(ppm);
            scratch.clear();
            resampler.process(pcm, scratch);
            let written = slot.push(scratch);
            if written < scratch.len() {
                debug!(
                    "BT A2DP {}: ring full, dropped {} samples",
                    codec_name,
                    scratch.len() - written
                );
            }
        }
    }
}

/// Fixed RTP header size (12 bytes).
const RTP_HEADER_SIZE: usize = 12;
/// A2DP media payload header (1 byte) — only present for SBC.
const A2DP_MEDIA_HEADER_SIZE: usize = 1;

/// Parse an RFC 3550 RTP v2 header, accounting for CSRC list (CC),
/// header extension (X), and trailing padding (P).
///
/// Returns `Some((payload_start, payload_end))` or `None` if malformed.
fn parse_rtp_header(buf: &[u8]) -> Option<(usize, usize)> {
    if buf.len() < RTP_HEADER_SIZE {
        return None;
    }

    let version = (buf[0] >> 6) & 0x03;
    if version != 2 {
        return None;
    }

    let cc = (buf[0] & 0x0F) as usize;
    let has_ext = (buf[0] & 0x10) != 0;
    let has_pad = (buf[0] & 0x20) != 0;

    let mut offset = RTP_HEADER_SIZE + cc * 4;
    if offset > buf.len() {
        return None;
    }

    if has_ext {
        if offset + 4 > buf.len() {
            return None;
        }
        let ext_words = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]) as usize;
        offset = offset.checked_add(4 + ext_words * 4)?;
        if offset > buf.len() {
            return None;
        }
    }

    let mut end = buf.len();
    if has_pad {
        if end == offset {
            return None;
        }
        let pad_len = buf[end - 1] as usize;
        if pad_len == 0 || pad_len > end - offset {
            return None;
        }
        end -= pad_len;
    }

    Some((offset, end))
}

/// Parse an RTP + A2DP SBC media payload header (A2DP v1.3.2 §4.3.4).
///
/// Media payload header byte:
///   bit 7: F (fragmented)
///   bit 6: S (starting packet)
///   bit 5: L (last packet)
///   bit 4: RFA
///   bits 3..0: number of SBC frames in this packet
///
/// Returns `Some((sbc_payload_start, sbc_payload_end, frame_count))` or `None`
/// if malformed or fragmented.
fn parse_rtp_sbc(buf: &[u8]) -> Option<(usize, usize, u8)> {
    let (rtp_end, payload_end) = parse_rtp_header(buf)?;
    if rtp_end + A2DP_MEDIA_HEADER_SIZE > payload_end {
        return None;
    }

    let media_hdr = buf[rtp_end];
    if media_hdr & 0x80 != 0 {
        // Fragmented SBC frames are not reassembled here.
        return None;
    }
    let frame_count = media_hdr & 0x0F;
    Some((rtp_end + A2DP_MEDIA_HEADER_SIZE, payload_end, frame_count))
}

/// Parse an RTP header (if present) for aptX / aptX HD packets.
///
/// Per Qualcomm A2DP spec, aptX HD packets carry an RTP header, whereas many
/// standard aptX sources (Android, BlueZ, Windows) send raw 4-byte aptX
/// codewords directly over L2CAP without RTP.
///
/// Returns `Some((payload_start, payload_end))` or `None` if a known-RTP
/// packet is malformed.
fn parse_rtp_aptx(buf: &[u8], hd: bool, has_rtp: &mut Option<bool>) -> Option<(usize, usize)> {
    if let Some(rtp) = *has_rtp {
        return if rtp {
            parse_rtp_header(buf)
        } else {
            Some((0, buf.len()))
        };
    }

    if hd {
        // aptX HD uses RTP per spec; only treat as raw if packet 0 is not a
        // valid RTP header and matches 6-byte aptX HD codeword alignment.
        if let Some(bounds) = parse_rtp_header(buf) {
            *has_rtp = Some(true);
            return Some(bounds);
        }
        *has_rtp = Some(false);
        return Some((0, buf.len()));
    }

    // Standard aptX: require strict RTP v2 checks so raw aptX codewords whose
    // first byte happens to have top bits 10 (25% chance!) are not stripped.
    let looks_like_rtp = buf.len() >= RTP_HEADER_SIZE + 4
        && buf[0] == 0x80
        && (buf[1] & 0x7F) >= 96
        && (buf.len() - RTP_HEADER_SIZE).is_multiple_of(4);
    if looks_like_rtp {
        if let Some(bounds) = parse_rtp_header(buf) {
            *has_rtp = Some(true);
            return Some(bounds);
        }
    }

    *has_rtp = Some(false);
    Some((0, buf.len()))
}

/// Handle to a running A2DP reader thread.
#[derive(Clone)]
pub struct ReaderHandle {
    /// Set to `true` to ask the reader to stop. A blocking read only observes
    /// this once it returns, so in practice the reader exits when the media
    /// channel closes (CLOSE/disconnect → EOF) rather than mid-read.
    pub stop: Arc<AtomicBool>,
    /// `true` while the reader thread is alive; cleared when it exits for any
    /// reason. Lets the AVDTP state machine tell "paused but alive" (resume in
    /// place) from "reader died" (must respawn).
    pub running: Arc<AtomicBool>,
}

impl ReaderHandle {
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
}

/// Spawn a dedicated reader thread for the A2DP transport FD.
///
/// Reads RTP packets, decodes audio frames, resamples from the negotiated
/// `sample_rate` to `MIXER_RATE` (48 kHz), and pushes PCM into the MixerSlot.
/// Returns a [`ReaderHandle`] — set `stop` to true to halt the thread; check
/// `running` to see whether it is still alive.
pub fn spawn_reader(
    fd: OwnedFd,
    read_mtu: u16,
    slot: Arc<MixerSlot>,
    codec: A2dpCodec,
    sample_rate: u32,
    latency_target_ms: u32,
) -> Result<ReaderHandle> {
    let stop = Arc::new(AtomicBool::new(false));
    let running = Arc::new(AtomicBool::new(true));
    let stop_clone = stop.clone();
    let running_clone = running.clone();

    std::thread::Builder::new()
        .name("bt-a2dp-reader".into())
        .spawn(move || {
            let _guard = RunningGuard(running_clone);
            info!(
                "BT A2DP reader: started (codec={}, rate={}Hz, mtu={}, latency target {} ms)",
                codec, sample_rate, read_mtu, latency_target_ms
            );
            match codec {
                A2dpCodec::Sbc => reader_loop_sbc(
                    fd,
                    read_mtu,
                    slot,
                    stop_clone,
                    sample_rate,
                    latency_target_ms,
                ),
                A2dpCodec::Aptx => reader_loop_aptx(
                    fd,
                    read_mtu,
                    slot,
                    stop_clone,
                    false,
                    sample_rate,
                    latency_target_ms,
                ),
                A2dpCodec::AptxHd => reader_loop_aptx(
                    fd,
                    read_mtu,
                    slot,
                    stop_clone,
                    true,
                    sample_rate,
                    latency_target_ms,
                ),
            }
        })
        .context("failed to spawn BT A2DP reader thread")?;

    Ok(ReaderHandle { stop, running })
}

/// SBC reader loop — original decode path with negotiated + per-frame rate tracking.
fn reader_loop_sbc(
    fd: OwnedFd,
    read_mtu: u16,
    slot: Arc<MixerSlot>,
    stop: Arc<AtomicBool>,
    sample_rate: u32,
    latency_target_ms: u32,
) {
    let mut file = unsafe { std::fs::File::from_raw_fd(fd.into_raw_fd()) };
    let mut buf = vec![0u8; read_mtu as usize];
    let mut decoder = SbcDecoder::new();
    let mut pcm_buf = vec![0i16; SBC_MAX_SAMPLES * 2]; // stereo interleaved
    let mut current_rate = sample_rate;
    let mut resampler = AdaptiveResampler::new(current_rate, MIXER_RATE);
    let mut servo = LatencyServo::new(latency_target_ms);
    let mut resampled = Vec::with_capacity(SBC_MAX_SAMPLES * 4);
    let mut total_packets: u64 = 0;

    slot.set_active(true);

    while !stop.load(Ordering::Relaxed) {
        let n = match file.read(&mut buf) {
            Ok(0) => {
                debug!("BT A2DP SBC reader: EOF");
                break;
            }
            Ok(n) => n,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                warn!("BT A2DP SBC reader: read error: {}", e);
                break;
            }
        };

        let packet = &buf[..n];

        let (payload_start, payload_end, frame_count) = match parse_rtp_sbc(packet) {
            Some(v) => v,
            None => continue,
        };

        total_packets += 1;
        let mut pos = payload_start;
        // If a quirky source leaves frame_count == 0, still drain frames until payload_end.
        let max_frames = if frame_count == 0 {
            16
        } else {
            frame_count as usize
        };

        for _ in 0..max_frames {
            if pos >= payload_end {
                break;
            }

            match decoder.decode(&packet[pos..payload_end], &mut pcm_buf) {
                Ok(decoded) => {
                    if decoded.consumed == 0 {
                        break;
                    }
                    pos += decoded.consumed;
                    if decoded.sample_rate != current_rate {
                        info!(
                            "BT A2DP SBC: frame rate {}Hz differs from {}Hz, retargeting resampler",
                            decoded.sample_rate, current_rate
                        );
                        current_rate = decoded.sample_rate;
                        resampler = AdaptiveResampler::new(current_rate, MIXER_RATE);
                    }
                    // Upscale i16 → i32 (shift left 16 bits for 32-bit pipeline)
                    let s32: Vec<i32> = pcm_buf[..decoded.samples]
                        .iter()
                        .map(|&s| (s as i32) << 16)
                        .collect();
                    resample_servo_push(
                        &mut resampler,
                        &mut servo,
                        &slot,
                        &s32,
                        &mut resampled,
                        "SBC",
                    );
                }
                Err(e) => {
                    debug!("BT A2DP SBC: decode error: {}", e);
                    break;
                }
            }
        }

        // Log stream health periodically (every 5000 packets ≈ every ~100 seconds)
        if total_packets.is_multiple_of(5000) {
            info!(
                "BT A2DP SBC: packets={} rate={}Hz latency={}ms (target {}) skipped={} slot_avail={}",
                total_packets,
                current_rate,
                servo.latency_ms(),
                latency_target_ms,
                servo.skipped_chunks,
                slot.available()
            );
        }
    }

    slot.set_active(false);
    slot.clear();
    debug!("BT A2DP SBC reader: stopped");
}

/// aptX / aptX HD reader loop.
fn reader_loop_aptx(
    fd: OwnedFd,
    read_mtu: u16,
    slot: Arc<MixerSlot>,
    stop: Arc<AtomicBool>,
    hd: bool,
    sample_rate: u32,
    latency_target_ms: u32,
) {
    let mut file = unsafe { std::fs::File::from_raw_fd(fd.into_raw_fd()) };
    let mut buf = vec![0u8; read_mtu as usize];

    let mut decoder = match AptxDecoder::new(hd) {
        Ok(d) => d,
        Err(e) => {
            warn!("BT A2DP aptX: decoder init failed: {}", e);
            return;
        }
    };

    let codec_name = if hd { "aptX HD" } else { "aptX" };
    let mut pcm_buf = vec![0i32; APTX_MAX_SAMPLES];
    let mut total_packets: u64 = 0;
    let mut total_samples: u64 = 0;
    let mut zero_sample_packets: u64 = 0;
    let mut has_rtp: Option<bool> = None;
    let mut resampler = AdaptiveResampler::new(sample_rate, MIXER_RATE);
    let mut servo = LatencyServo::new(latency_target_ms);
    let mut resampled = Vec::with_capacity(APTX_MAX_SAMPLES * 2);
    let mut last_pkt_at: Option<std::time::Instant> = None;

    slot.set_active(true);

    while !stop.load(Ordering::Relaxed) {
        let n = match file.read(&mut buf) {
            Ok(0) => {
                debug!("BT A2DP {} reader: EOF", codec_name);
                break;
            }
            Ok(n) => n,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                warn!("BT A2DP {} reader: read error: {}", codec_name, e);
                break;
            }
        };

        // After an AVDTP SUSPEND/START pause-resume gap, the source resets its
        // aptX encoder; reset our ADPCM decoder so filter state stays in sync.
        let now = std::time::Instant::now();
        if last_pkt_at
            .is_some_and(|prev| now.duration_since(prev) > std::time::Duration::from_millis(400))
        {
            if let Ok(fresh) = AptxDecoder::new(hd) {
                decoder = fresh;
                debug!("BT A2DP {}: reset decoder after stream pause", codec_name);
            }
        }
        last_pkt_at = Some(now);

        let packet = &buf[..n];

        // Auto-detect RTP presence on first packet
        if total_packets == 0 {
            debug!(
                "BT A2DP {}: first packet {} bytes, header: {:02x?}",
                codec_name,
                n,
                &packet[..n.min(16)]
            );
        }

        let (payload_start, payload_end) = match parse_rtp_aptx(packet, hd, &mut has_rtp) {
            Some(v) => v,
            None => continue,
        };

        if total_packets == 0 {
            debug!(
                "BT A2DP {}: RTP {}detected, payload={}..{} (rate={}Hz)",
                codec_name,
                if has_rtp == Some(true) { "" } else { "NOT " },
                payload_start,
                payload_end,
                sample_rate
            );
        }

        let payload = &packet[payload_start..payload_end];

        total_packets += 1;
        match decoder.decode(payload, &mut pcm_buf) {
            Ok((consumed, samples)) => {
                if samples > 0 {
                    if total_samples == 0 {
                        info!(
                            "BT A2DP {}: first decode output: {} samples from {} bytes consumed (pkt #{})",
                            codec_name, samples, consumed, total_packets
                        );
                    }
                    total_samples += samples as u64;
                    resample_servo_push(
                        &mut resampler,
                        &mut servo,
                        &slot,
                        &pcm_buf[..samples],
                        &mut resampled,
                        codec_name,
                    );
                } else {
                    zero_sample_packets += 1;
                    if zero_sample_packets <= 3 {
                        info!(
                            "BT A2DP {}: decode returned 0 samples (consumed={}, pkt #{})",
                            codec_name, consumed, total_packets
                        );
                    }
                }
                // Log decode stats periodically (every 5000 packets ≈ every ~100 seconds)
                if total_packets.is_multiple_of(5000) {
                    info!(
                        "BT A2DP {}: packets={} rate={}Hz samples={} zero_decode={} latency={}ms (target {}) skipped={} slot_avail={}",
                        codec_name,
                        total_packets,
                        sample_rate,
                        total_samples,
                        zero_sample_packets,
                        servo.latency_ms(),
                        latency_target_ms,
                        servo.skipped_chunks,
                        slot.available()
                    );
                }
            }
            Err(e) => {
                warn!("BT A2DP {}: decode error: {}", codec_name, e);
            }
        }
    }

    slot.set_active(false);
    slot.clear();
    debug!("BT A2DP {} reader: stopped", codec_name);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The config value 0 means "unset" and resolves to the default; explicit
    /// values are honored but clamped into the safe range.
    #[test]
    fn latency_target_resolution_and_clamping() {
        assert_eq!(
            resolve_latency_target_ms(0),
            DEFAULT_LATENCY_TARGET_MS as u32
        );
        assert_eq!(resolve_latency_target_ms(150), 150);
        assert_eq!(resolve_latency_target_ms(5), 40); // too low to ride A2DP bursts
        assert_eq!(resolve_latency_target_ms(2000), 400); // lip-sync ceiling
    }

    /// The running flag flips false on drop so the AVDTP loop learns a reader
    /// died (and must respawn) rather than silently resuming a dead stream.
    #[test]
    fn running_guard_clears_flag_on_drop() {
        let flag = Arc::new(AtomicBool::new(true));
        {
            let _g = RunningGuard(flag.clone());
            assert!(flag.load(Ordering::Acquire));
        }
        assert!(!flag.load(Ordering::Acquire));
    }

    /// RTP byte 0 with version field = 2 (top two bits), padding/extension/CSRC clear.
    const RTP_V2_BYTE0: u8 = 0x80; // 0b1000_0000 -> (>>6 & 0x03) == 2

    /// Build a minimal SBC packet: 12-byte RTP header + 1-byte A2DP media header.
    /// `media_header` carries the frame-count nibble in bits 3..0 (A2DP v1.3.2 §4.3.4).
    fn sbc_packet(version_byte0: u8, media_header: u8) -> Vec<u8> {
        let mut p = vec![0u8; RTP_HEADER_SIZE + A2DP_MEDIA_HEADER_SIZE];
        p[0] = version_byte0;
        p[RTP_HEADER_SIZE] = media_header;
        p
    }

    #[test]
    fn parse_rtp_sbc_reads_low_nibble_frame_count() {
        // Normal unfragmented packet: F=0, S=0, L=0, RFA=0, frames=5 -> 0x05.
        let pkt = sbc_packet(RTP_V2_BYTE0, 0x05);
        assert_eq!(parse_rtp_sbc(&pkt), Some((13, 13, 5)));

        // Low nibble 0x0F -> 15 frames.
        let pkt15 = sbc_packet(RTP_V2_BYTE0, 0x0F);
        assert_eq!(parse_rtp_sbc(&pkt15), Some((13, 13, 15)));

        // 0x00 -> 0 frames.
        let pkt0 = sbc_packet(RTP_V2_BYTE0, 0x00);
        assert_eq!(parse_rtp_sbc(&pkt0), Some((13, 13, 0)));
    }

    #[test]
    fn parse_rtp_sbc_rejects_fragmented_packets() {
        // Bit 7 (F=1) set -> fragmented SBC packet must be rejected.
        let frag = sbc_packet(RTP_V2_BYTE0, 0xC1);
        assert_eq!(parse_rtp_sbc(&frag), None);
    }

    #[test]
    fn parse_rtp_header_handles_csrc_extension_and_padding() {
        // V=2, P=1, X=1, CC=1 -> byte0 = 0xB1.
        // 12 fixed + 4 CSRC + 4 ext hdr + 4 ext body (1 word) = 24 bytes header.
        // 4 bytes payload + 2 bytes padding (last byte = 2) -> total 30 bytes.
        let mut pkt = vec![0u8; 30];
        pkt[0] = 0x80 | 0x20 | 0x10 | 0x01;
        // Extension header at offset 16: profile=0xBEEF, length=1 word (4 bytes)
        pkt[18] = 0x00;
        pkt[19] = 0x01;
        // Padding length in final byte = 2
        pkt[29] = 2;
        assert_eq!(parse_rtp_header(&pkt), Some((24, 28)));
    }

    #[test]
    fn parse_rtp_sbc_too_short_or_wrong_version_returns_none() {
        let short = vec![RTP_V2_BYTE0; RTP_HEADER_SIZE];
        assert_eq!(parse_rtp_sbc(&short), None);
        assert_eq!(parse_rtp_sbc(&[]), None);
        assert_eq!(parse_rtp_sbc(&sbc_packet(0x00, 0x02)), None);
        assert_eq!(parse_rtp_sbc(&sbc_packet(0x40, 0x02)), None);
        assert_eq!(parse_rtp_sbc(&sbc_packet(0xC0, 0x02)), None);
    }

    #[test]
    fn parse_rtp_aptx_hd_strips_rtp_header() {
        let mut has_rtp: Option<bool> = None;
        let mut pkt = vec![0u8; RTP_HEADER_SIZE + 12]; // 12 RTP + 2 aptX HD codewords
        pkt[0] = RTP_V2_BYTE0;
        pkt[1] = 96; // dynamic RTP payload type

        assert_eq!(
            parse_rtp_aptx(&pkt, true, &mut has_rtp),
            Some((RTP_HEADER_SIZE, pkt.len()))
        );
        assert_eq!(has_rtp, Some(true));
    }

    #[test]
    fn parse_rtp_aptx_standard_does_not_misidentify_raw_codewords() {
        let mut has_rtp: Option<bool> = None;
        // Raw aptX codeword whose first byte happens to be 0x80 (top bits = 10)
        // but byte 1 is 0x12 (not a dynamic RTP PT >= 96).
        let mut raw = vec![0u8; 24];
        raw[0] = 0x80;
        raw[1] = 0x12;

        assert_eq!(parse_rtp_aptx(&raw, false, &mut has_rtp), Some((0, 24)));
        assert_eq!(has_rtp, Some(false));
    }

    #[test]
    fn parse_rtp_aptx_standard_detects_strict_rtp() {
        let mut has_rtp: Option<bool> = None;
        let mut pkt = vec![0u8; RTP_HEADER_SIZE + 16]; // 4-byte aligned payload
        pkt[0] = RTP_V2_BYTE0;
        pkt[1] = 96; // dynamic payload type

        assert_eq!(
            parse_rtp_aptx(&pkt, false, &mut has_rtp),
            Some((RTP_HEADER_SIZE, pkt.len()))
        );
        assert_eq!(has_rtp, Some(true));
    }

    #[test]
    fn parse_rtp_aptx_cached_modes() {
        let mut has_rtp_true = Some(true);
        let mut pkt = vec![0u8; RTP_HEADER_SIZE + 8];
        pkt[0] = RTP_V2_BYTE0;
        assert_eq!(
            parse_rtp_aptx(&pkt, false, &mut has_rtp_true),
            Some((RTP_HEADER_SIZE, pkt.len()))
        );
        // Truncated packet under cached RTP returns None rather than panicking.
        assert_eq!(parse_rtp_aptx(&[], false, &mut has_rtp_true), None);

        let mut has_rtp_false = Some(false);
        assert_eq!(
            parse_rtp_aptx(&pkt, false, &mut has_rtp_false),
            Some((0, pkt.len()))
        );
    }
}
