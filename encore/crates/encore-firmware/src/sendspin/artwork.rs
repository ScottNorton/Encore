//! Sendspin `artwork@v1` binary receiver.
//!
//! Implements Sendspin spec `roles/artwork/v1.md`:
//! - Binary message types `8..=11` correspond to artwork channels `0..=3`.
//! - Transfers follow Announce (`flags=0x02`, 14 bytes) -> Part (`flags=0x00`) ->
//!   complete at `total_size` (or Cancel `flags=0x01`, 2 bytes).
//! - [`Cover`] makes sure that only JPEG or PNG images are ever kept or served.
//! - Rejects malformed messages and malformed transfer sequences as protocol errors.

use super::protocol::{check_moment, ArtworkChannelConfig, ArtworkStreamConfig};
use crate::plugin::Cover;
use anyhow::{bail, Result};

/// Binary message type for artwork channel 0 (channels 0..=3 use 8..=11).
pub const BIN_TYPE_ARTWORK_CH0: u8 = 8;
pub const BIN_TYPE_ARTWORK_CH3: u8 = 11;

pub const ARTWORK_FLAG_CANCEL: u8 = 0x01;
pub const ARTWORK_FLAG_ANNOUNCE: u8 = 0x02;
pub const ARTWORK_FLAG_RESERVED_MASK: u8 = 0xFC;

/// Maximum binary artwork message size per spec (fits in one Noise message).
pub const MAX_ARTWORK_MSG_LEN: usize = 65_519;

/// Maximum total image size we buffer in memory.
pub const MAX_ARTWORK_IMAGE_BYTES: u32 = Cover::LARGEST as u32;

struct InFlightTransfer {
    channel: u8,
    timestamp_us: i64,
    total_size: u32,
    received: u32,
    buf: Vec<u8>,
    discard: bool,
}

/// What to show from a certain moment on.
#[derive(Debug, PartialEq, Eq)]
pub struct PendingArtwork {
    /// 0 means at once.
    timestamp_us: i64,
    /// `None` clears it.
    pub image: Option<Cover>,
}

impl PendingArtwork {
    const CLEAR: PendingArtwork = PendingArtwork {
        timestamp_us: 0,
        image: None,
    };
}

/// Per-connection state machine for Sendspin `artwork@v1` transfers.
pub struct ArtworkReceiver {
    stream_active: bool,
    channel0_config: Option<ArtworkChannelConfig>,
    in_flight: Option<InFlightTransfer>,
    pending_ch0: Option<PendingArtwork>,
}

impl ArtworkReceiver {
    pub fn new() -> Self {
        Self {
            stream_active: false,
            channel0_config: None,
            in_flight: None,
            pending_ch0: None,
        }
    }

    /// Process `stream/start.artwork`. A channel without artwork shows none from then on.
    pub fn on_stream_start(&mut self, cfg: &ArtworkStreamConfig) {
        self.stream_active = true;
        let next_ch0 = cfg.channels.first().cloned();
        let ch0_disabled = next_ch0
            .as_ref()
            .map(|c| c.source == "none")
            .unwrap_or(true);
        let ch0_changed = next_ch0 != self.channel0_config;

        if ch0_disabled {
            self.pending_ch0 = Some(PendingArtwork::CLEAR);
        } else if ch0_changed {
            self.pending_ch0 = None;
        }
        if (ch0_disabled || ch0_changed) && self.in_flight.as_ref().is_some_and(|t| t.channel == 0)
        {
            self.in_flight = None;
        }
        self.channel0_config = next_ch0;
    }

    /// Process `stream/end` targeting the `artwork` role, or its removal in `server/activate`.
    pub fn on_stream_end(&mut self) {
        *self = Self::new();
        self.pending_ch0 = Some(PendingArtwork::CLEAR);
    }

    /// Handle a decrypted binary artwork message (types `8..=11`).
    ///
    /// An update of channel 0 (image or clear) that is complete waits for
    /// [`Self::poll_promote`]. Returns `Err` on spec-defined protocol errors that require
    /// closing the connection.
    pub fn on_binary_message(&mut self, buf: &[u8], unavailable: bool) -> Result<()> {
        if !self.stream_active {
            bail!("artwork binary message received outside active artwork stream");
        }
        if buf.len() < 2 {
            bail!("artwork message too short: {} bytes", buf.len());
        }
        if buf.len() > MAX_ARTWORK_MSG_LEN {
            bail!(
                "artwork message too large: {} bytes (max {})",
                buf.len(),
                MAX_ARTWORK_MSG_LEN
            );
        }
        let ch = buf[0] - BIN_TYPE_ARTWORK_CH0;
        let flags = buf[1];
        if flags & ARTWORK_FLAG_RESERVED_MASK != 0 {
            bail!("artwork message has nonzero reserved flag bits: 0x{flags:02x}");
        }
        let is_cancel = (flags & ARTWORK_FLAG_CANCEL) != 0;
        let is_announce = (flags & ARTWORK_FLAG_ANNOUNCE) != 0;
        if is_cancel && is_announce {
            bail!("artwork message sets both cancel and announce flags");
        }

        if is_cancel {
            if buf.len() != 2 {
                bail!("artwork cancel message must be 2 bytes, got {}", buf.len());
            }
            if self.in_flight.as_ref().is_some_and(|t| t.channel == ch) {
                self.in_flight = None;
            }
            if ch == 0 {
                self.pending_ch0 = None;
            }
            return Ok(());
        }

        if is_announce {
            if buf.len() != 14 {
                bail!(
                    "artwork announce message must be 14 bytes, got {}",
                    buf.len()
                );
            }
            if self.in_flight.is_some() {
                bail!("artwork announce received while another transfer is in flight");
            }
            let timestamp_us = check_moment(i64::from_be_bytes(buf[2..10].try_into().unwrap()))?;
            let total_size = u32::from_be_bytes(buf[10..14].try_into().unwrap());
            if ch == 0 {
                self.pending_ch0 = None;
            }
            if total_size == 0 {
                if ch == 0 {
                    self.pending_ch0 = Some(PendingArtwork {
                        timestamp_us,
                        image: None,
                    });
                }
                return Ok(());
            }
            let discard = unavailable || ch != 0 || total_size > MAX_ARTWORK_IMAGE_BYTES;
            let buf = if discard {
                Vec::new()
            } else {
                Vec::with_capacity(total_size as usize)
            };
            self.in_flight = Some(InFlightTransfer {
                channel: ch,
                timestamp_us,
                total_size,
                received: 0,
                buf,
                discard,
            });
            return Ok(());
        }

        // Part message (flags == 0x00)
        let data = &buf[2..];
        let Some(ref mut transfer) = self.in_flight else {
            bail!("artwork part received with no transfer in flight");
        };
        if transfer.channel != ch {
            bail!(
                "artwork part on channel {ch} does not match in-flight channel {}",
                transfer.channel
            );
        }
        let next_received = transfer
            .received
            .checked_add(data.len() as u32)
            .ok_or_else(|| anyhow::anyhow!("artwork transfer size overflow"))?;
        if next_received > transfer.total_size {
            bail!(
                "artwork part exceeds announced total_size ({next_received} > {})",
                transfer.total_size
            );
        }
        if !transfer.discard {
            transfer.buf.extend_from_slice(data);
        }
        transfer.received = next_received;

        if transfer.received == transfer.total_size {
            let done = self.in_flight.take().unwrap();
            // Whatever isn't a picture, or was discarded, leaves the one that is there.
            if let Some(cover) = Cover::new(done.buf) {
                self.pending_ch0 = Some(PendingArtwork {
                    timestamp_us: done.timestamp_us,
                    image: Some(cover),
                });
            }
        }
        Ok(())
    }

    /// Promote pending channel 0 artwork once its server display timestamp has been reached.
    pub fn poll_promote(&mut self, server_now_us: Option<i64>) -> Option<PendingArtwork> {
        self.pending_ch0.take_if(|p| {
            p.timestamp_us == 0 || server_now_us.is_some_and(|now| now >= p.timestamp_us)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream_cfg(source: &str) -> ArtworkStreamConfig {
        ArtworkStreamConfig {
            channels: vec![ArtworkChannelConfig {
                source: source.into(),
                format: (source != "none").then(|| "jpeg".into()),
                width: (source != "none").then_some(512),
                height: (source != "none").then_some(512),
            }],
        }
    }

    fn announce(ch: u8, ts: i64, total_size: u32) -> Vec<u8> {
        let mut msg = Vec::with_capacity(14);
        msg.push(BIN_TYPE_ARTWORK_CH0 + ch);
        msg.push(ARTWORK_FLAG_ANNOUNCE);
        msg.extend_from_slice(&ts.to_be_bytes());
        msg.extend_from_slice(&total_size.to_be_bytes());
        msg
    }

    fn part(ch: u8, data: &[u8]) -> Vec<u8> {
        let mut msg = Vec::with_capacity(2 + data.len());
        msg.push(BIN_TYPE_ARTWORK_CH0 + ch);
        msg.push(0x00);
        msg.extend_from_slice(data);
        msg
    }

    /// What there is to show now, if that is something new.
    fn shown(rx: &mut ArtworkReceiver, now: Option<i64>) -> Option<Option<Cover>> {
        rx.poll_promote(now).map(|due| due.image)
    }

    fn cancel(ch: u8) -> Vec<u8> {
        vec![BIN_TYPE_ARTWORK_CH0 + ch, ARTWORK_FLAG_CANCEL]
    }

    #[test]
    fn assembles_multipart_jpeg_and_png() {
        let mut rx = ArtworkReceiver::new();
        rx.on_stream_start(&stream_cfg("album"));
        assert_eq!(rx.poll_promote(None), None);

        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46];
        rx.on_binary_message(&announce(0, 1000, jpeg.len() as u32), false)
            .unwrap();
        rx.on_binary_message(&part(0, &jpeg[..4]), false).unwrap();
        rx.on_binary_message(&part(0, &jpeg[4..]), false).unwrap();

        assert_eq!(rx.poll_promote(Some(999)), None);
        assert_eq!(shown(&mut rx, Some(1000)), Some(Cover::new(jpeg.to_vec())));

        let png = [
            0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', 0x00, 0x01,
        ];
        rx.on_binary_message(&announce(0, 0, png.len() as u32), false)
            .unwrap();
        rx.on_binary_message(&part(0, &png), false).unwrap();
        assert_eq!(shown(&mut rx, None), Some(Cover::new(png.to_vec())));
    }

    #[test]
    fn discards_non_image_magic_bytes() {
        let mut rx = ArtworkReceiver::new();
        rx.on_stream_start(&stream_cfg("album"));

        let html = b"<html><script>alert(1)</script></html>";
        rx.on_binary_message(&announce(0, 0, html.len() as u32), false)
            .unwrap();
        rx.on_binary_message(&part(0, html), false).unwrap();
        assert_eq!(rx.poll_promote(Some(100)), None);
    }

    #[test]
    fn empty_announce_schedules_clear_and_cancel_preserves_current() {
        let mut rx = ArtworkReceiver::new();
        rx.on_stream_start(&stream_cfg("album"));

        let jpeg = [0xFF, 0xD8, 0xFF, 0x01];
        rx.on_binary_message(&announce(0, 100, jpeg.len() as u32), false)
            .unwrap();
        rx.on_binary_message(&part(0, &jpeg), false).unwrap();
        assert_eq!(shown(&mut rx, Some(100)), Some(Cover::new(jpeg.to_vec())));

        // Schedule a future clear, then cancel it; current image stays intact.
        rx.on_binary_message(&announce(0, 500, 0), false).unwrap();
        rx.on_binary_message(&cancel(0), false).unwrap();
        assert_eq!(rx.poll_promote(Some(600)), None);

        // Now deliver a scheduled clear and let it promote.
        rx.on_binary_message(&announce(0, 700, 0), false).unwrap();
        assert_eq!(rx.poll_promote(Some(699)), None);
        assert_eq!(shown(&mut rx, Some(700)), Some(None));
    }

    #[test]
    fn discards_oversized_and_unavailable_while_counting_bytes() {
        let mut rx = ArtworkReceiver::new();
        rx.on_stream_start(&stream_cfg("album"));

        let oversize = MAX_ARTWORK_IMAGE_BYTES + 10;
        rx.on_binary_message(&announce(0, 0, oversize), false)
            .unwrap();
        // Send in valid <= 65519 chunks until total_size is reached.
        let mut remaining = oversize as usize;
        while remaining > 0 {
            let take = remaining.min(60_000);
            let chunk = vec![0xFFu8; take];
            rx.on_binary_message(&part(0, &chunk), false).unwrap();
            remaining -= take;
        }
        // Subsequent announce succeeds because transfer finished cleanly.
        let jpeg = [0xFF, 0xD8, 0xFF, 0x02];
        rx.on_binary_message(&announce(0, 0, jpeg.len() as u32), true)
            .unwrap();
        rx.on_binary_message(&part(0, &jpeg), true).unwrap();
        assert_eq!(rx.poll_promote(Some(100)), None);
    }

    #[test]
    fn rejects_malformed_messages_and_sequences() {
        let mut rx = ArtworkReceiver::new();
        // Outside active stream
        assert!(rx.on_binary_message(&cancel(0), false).is_err());

        rx.on_stream_start(&stream_cfg("album"));
        assert!(rx
            .on_binary_message(&[BIN_TYPE_ARTWORK_CH0], false)
            .is_err());
        assert!(rx
            .on_binary_message(&[BIN_TYPE_ARTWORK_CH0, 0x04], false)
            .is_err());
        assert!(rx
            .on_binary_message(&[BIN_TYPE_ARTWORK_CH0, 0x03], false)
            .is_err());
        assert!(rx
            .on_binary_message(&[BIN_TYPE_ARTWORK_CH0, 0x01, 0x00], false)
            .is_err());
        assert!(rx
            .on_binary_message(&[BIN_TYPE_ARTWORK_CH0, 0x02, 0x00], false)
            .is_err());
        assert!(rx.on_binary_message(&part(0, &[1, 2]), false).is_err());
        assert!(rx
            .on_binary_message(&vec![0u8; MAX_ARTWORK_MSG_LEN + 1], false)
            .is_err());
        assert!(rx.on_binary_message(&announce(0, -1, 4), false).is_err());

        // Announce while in flight, wrong channel part, overflow part
        rx.on_binary_message(&announce(0, 0, 4), false).unwrap();
        assert!(rx.on_binary_message(&announce(1, 0, 4), false).is_err());
        assert!(rx.on_binary_message(&part(1, &[1, 2]), false).is_err());
        assert!(rx
            .on_binary_message(&part(0, &[1, 2, 3, 4, 5]), false)
            .is_err());
    }

    #[test]
    fn stream_start_none_and_stream_end_clear_artwork() {
        let mut rx = ArtworkReceiver::new();
        rx.on_stream_start(&stream_cfg("album"));
        let jpeg = [0xFF, 0xD8, 0xFF, 0xAA];
        rx.on_binary_message(&announce(0, 0, jpeg.len() as u32), false)
            .unwrap();
        rx.on_binary_message(&part(0, &jpeg), false).unwrap();
        assert!(rx.poll_promote(None).is_some());

        rx.on_stream_start(&stream_cfg("none"));
        assert_eq!(shown(&mut rx, None), Some(None));

        rx.on_stream_start(&stream_cfg("album"));
        rx.on_binary_message(&announce(0, 100, jpeg.len() as u32), false)
            .unwrap();
        rx.on_binary_message(&part(0, &jpeg), false).unwrap();
        rx.on_stream_end();
        assert_eq!(shown(&mut rx, None), Some(None));
        assert_eq!(rx.poll_promote(Some(200)), None);
        assert!(rx.on_binary_message(&part(0, &jpeg), false).is_err());
    }
}
