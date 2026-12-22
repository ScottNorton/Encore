//! Sendspin `artwork@v1` binary receiver and in-memory artwork cache.
//!
//! Implements Sendspin spec `roles/artwork/v1.md`:
//! - Binary message types `8..=11` correspond to artwork channels `0..=3`.
//! - Transfers follow Announce (`flags=0x02`, 14 bytes) -> Part (`flags=0x00`) ->
//!   complete at `total_size` (or Cancel `flags=0x01`, 2 bytes).
//! - Validates magic bytes so only JPEG or PNG images are ever cached or served.
//! - Rejects malformed messages and malformed transfer sequences as protocol errors.

use super::protocol::{ArtworkChannelConfig, ArtworkStreamConfig};
use anyhow::{bail, Result};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};
use tracing::warn;

/// Binary message type for artwork channel 0 (channels 0..=3 use 8..=11).
pub const BIN_TYPE_ARTWORK_CH0: u8 = 8;
pub const BIN_TYPE_ARTWORK_CH3: u8 = 11;

pub const ARTWORK_FLAG_CANCEL: u8 = 0x01;
pub const ARTWORK_FLAG_ANNOUNCE: u8 = 0x02;
pub const ARTWORK_FLAG_RESERVED_MASK: u8 = 0xFC;

/// Maximum binary artwork message size per spec (fits in one Noise message).
pub const MAX_ARTWORK_MSG_LEN: usize = 65_519;

/// Maximum total image size we buffer in memory (512 KiB).
pub const MAX_ARTWORK_IMAGE_BYTES: u32 = 512 * 1024;

#[derive(Clone)]
struct CachedArtwork {
    content_type: &'static str,
    bytes: Vec<u8>,
}

static ARTWORK_CACHE: OnceLock<RwLock<Option<CachedArtwork>>> = OnceLock::new();
static ARTWORK_GEN: AtomicU64 = AtomicU64::new(1);

fn cache_lock() -> &'static RwLock<Option<CachedArtwork>> {
    ARTWORK_CACHE.get_or_init(|| RwLock::new(None))
}

/// Return the currently cached artwork image and strict MIME type, if any.
pub fn cached_artwork() -> Option<(&'static str, Vec<u8>)> {
    let guard = cache_lock().read().ok()?;
    let entry = guard.as_ref()?;
    Some((entry.content_type, entry.bytes.clone()))
}

/// Store a validated artwork image in memory and return its cache-busted local URL.
pub fn set_cached_artwork(content_type: &'static str, bytes: Vec<u8>) -> String {
    if let Ok(mut guard) = cache_lock().write() {
        *guard = Some(CachedArtwork {
            content_type,
            bytes,
        });
    }
    let gen = ARTWORK_GEN.fetch_add(1, Ordering::Relaxed);
    format!("/api/sendspin/artwork?v={gen}")
}

/// Clear the in-memory artwork cache.
pub fn clear_cached_artwork() {
    if let Ok(mut guard) = cache_lock().write() {
        *guard = None;
    }
}

/// Strictly detect JPEG or PNG from magic bytes. Returns `None` for any other content.
pub fn sniff_artwork_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n']) {
        Some("image/png")
    } else {
        None
    }
}

/// Action returned when stream lifecycle messages change artwork state.
#[derive(Debug, PartialEq, Eq)]
pub enum ArtworkAction {
    None,
    Clear,
}

/// Promotion update ready to publish to the cache / dashboard status.
#[derive(Debug, PartialEq, Eq)]
pub enum ArtworkUpdate {
    Image(&'static str, Vec<u8>),
    Clear,
}

struct InFlightTransfer {
    channel: u8,
    timestamp_us: i64,
    total_size: u32,
    received: u32,
    buf: Vec<u8>,
    discard: bool,
}

struct PendingArtwork {
    timestamp_us: i64,
    image: Option<(&'static str, Vec<u8>)>,
}

/// Per-connection state machine for Sendspin `artwork@v1` transfers.
pub struct ArtworkReceiver {
    stream_active: bool,
    channel0_config: Option<ArtworkChannelConfig>,
    in_flight: Option<InFlightTransfer>,
    pending_ch0: Option<PendingArtwork>,
    current_ch0: Option<(&'static str, Vec<u8>)>,
}

impl Default for ArtworkReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl ArtworkReceiver {
    pub fn new() -> Self {
        Self {
            stream_active: false,
            channel0_config: None,
            in_flight: None,
            pending_ch0: None,
            current_ch0: None,
        }
    }

    pub fn is_stream_active(&self) -> bool {
        self.stream_active
    }

    /// Process `stream/start.artwork`.
    pub fn on_stream_start(&mut self, cfg: &ArtworkStreamConfig) -> ArtworkAction {
        self.stream_active = true;
        let next_ch0 = cfg.channels.first().cloned();
        let ch0_disabled = next_ch0
            .as_ref()
            .map(|c| c.source == "none")
            .unwrap_or(true);
        let ch0_changed = next_ch0 != self.channel0_config;

        if ch0_disabled {
            if self.in_flight.as_ref().is_some_and(|t| t.channel == 0) {
                self.in_flight = None;
            }
            self.pending_ch0 = None;
            self.current_ch0 = None;
            self.channel0_config = next_ch0;
            return ArtworkAction::Clear;
        }

        if ch0_changed {
            if self.in_flight.as_ref().is_some_and(|t| t.channel == 0) {
                self.in_flight = None;
            }
            self.pending_ch0 = None;
        }
        self.channel0_config = next_ch0;
        ArtworkAction::None
    }

    /// Process `stream/end` targeting the `artwork` role.
    pub fn on_stream_end(&mut self) -> ArtworkAction {
        self.stream_active = false;
        self.in_flight = None;
        self.pending_ch0 = None;
        self.current_ch0 = None;
        self.channel0_config = None;
        ArtworkAction::Clear
    }

    /// Process removal of the `artwork@v1` role in `server/activate`.
    pub fn on_role_deactivated(&mut self) -> ArtworkAction {
        self.on_stream_end()
    }

    /// Handle a decrypted binary artwork message (types `8..=11`).
    ///
    /// Returns `Ok(true)` if a pending channel 0 update (image or clear) became ready
    /// to check for promotion via [`Self::poll_promote`]. Returns `Err` on spec-defined
    /// protocol errors that require closing the connection.
    pub fn on_binary_message(&mut self, buf: &[u8], unavailable: bool) -> Result<bool> {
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
        let msg_type = buf[0];
        if !(BIN_TYPE_ARTWORK_CH0..=BIN_TYPE_ARTWORK_CH3).contains(&msg_type) {
            bail!("invalid artwork binary message type {msg_type}");
        }
        let ch = msg_type - BIN_TYPE_ARTWORK_CH0;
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
            return Ok(false);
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
            let timestamp_us = i64::from_be_bytes(buf[2..10].try_into().unwrap());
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
                    return Ok(true);
                }
                return Ok(false);
            }
            let discard = unavailable || ch != 0 || total_size > MAX_ARTWORK_IMAGE_BYTES;
            if ch == 0 && total_size > MAX_ARTWORK_IMAGE_BYTES {
                warn!(
                    "Sendspin artwork: discarding oversized image ({total_size} bytes > {MAX_ARTWORK_IMAGE_BYTES})"
                );
            }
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
            return Ok(false);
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
            if !done.discard && done.channel == 0 {
                match sniff_artwork_mime(&done.buf) {
                    Some(mime) => {
                        self.pending_ch0 = Some(PendingArtwork {
                            timestamp_us: done.timestamp_us,
                            image: Some((mime, done.buf)),
                        });
                        return Ok(true);
                    }
                    None => {
                        warn!("Sendspin artwork: discarding payload with unrecognized image magic bytes");
                    }
                }
            }
        }
        Ok(false)
    }

    /// Promote pending channel 0 artwork once its server display timestamp has been reached.
    pub fn poll_promote(&mut self, server_now_us: Option<i64>) -> Option<ArtworkUpdate> {
        let ready = self.pending_ch0.as_ref().is_some_and(|p| {
            p.timestamp_us <= 0 || server_now_us.is_some_and(|now| now >= p.timestamp_us)
        });
        if !ready {
            return None;
        }
        let pending = self.pending_ch0.take().unwrap();
        match pending.image {
            Some((mime, bytes)) => {
                self.current_ch0 = Some((mime, bytes.clone()));
                Some(ArtworkUpdate::Image(mime, bytes))
            }
            None => {
                self.current_ch0 = None;
                Some(ArtworkUpdate::Clear)
            }
        }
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

    fn cancel(ch: u8) -> Vec<u8> {
        vec![BIN_TYPE_ARTWORK_CH0 + ch, ARTWORK_FLAG_CANCEL]
    }

    #[test]
    fn assembles_multipart_jpeg_and_png() {
        let mut rx = ArtworkReceiver::new();
        assert_eq!(
            rx.on_stream_start(&stream_cfg("album")),
            ArtworkAction::None
        );

        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46];
        assert!(!rx
            .on_binary_message(&announce(0, 1000, jpeg.len() as u32), false)
            .unwrap());
        assert!(!rx.on_binary_message(&part(0, &jpeg[..4]), false).unwrap());
        assert!(rx.on_binary_message(&part(0, &jpeg[4..]), false).unwrap());

        assert_eq!(rx.poll_promote(Some(999)), None);
        assert_eq!(
            rx.poll_promote(Some(1000)),
            Some(ArtworkUpdate::Image("image/jpeg", jpeg.to_vec()))
        );

        let png = [
            0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', 0x00, 0x01,
        ];
        assert!(!rx
            .on_binary_message(&announce(0, 0, png.len() as u32), false)
            .unwrap());
        assert!(rx.on_binary_message(&part(0, &png), false).unwrap());
        assert_eq!(
            rx.poll_promote(None),
            Some(ArtworkUpdate::Image("image/png", png.to_vec()))
        );
    }

    #[test]
    fn discards_non_image_magic_bytes() {
        let mut rx = ArtworkReceiver::new();
        rx.on_stream_start(&stream_cfg("album"));

        let html = b"<html><script>alert(1)</script></html>";
        rx.on_binary_message(&announce(0, 0, html.len() as u32), false)
            .unwrap();
        assert!(!rx.on_binary_message(&part(0, html), false).unwrap());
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
        assert_eq!(
            rx.poll_promote(Some(100)),
            Some(ArtworkUpdate::Image("image/jpeg", jpeg.to_vec()))
        );

        // Schedule a future clear, then cancel it; current image stays intact.
        assert!(rx.on_binary_message(&announce(0, 500, 0), false).unwrap());
        assert!(!rx.on_binary_message(&cancel(0), false).unwrap());
        assert_eq!(rx.poll_promote(Some(600)), None);
        assert!(rx.current_ch0.is_some());

        // Now deliver a scheduled clear and let it promote.
        assert!(rx.on_binary_message(&announce(0, 700, 0), false).unwrap());
        assert_eq!(rx.poll_promote(Some(699)), None);
        assert_eq!(rx.poll_promote(Some(700)), Some(ArtworkUpdate::Clear));
        assert!(rx.current_ch0.is_none());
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
            assert!(!rx.on_binary_message(&part(0, &chunk), false).unwrap());
            remaining -= take;
        }
        // Subsequent announce succeeds because transfer finished cleanly.
        let jpeg = [0xFF, 0xD8, 0xFF, 0x02];
        rx.on_binary_message(&announce(0, 0, jpeg.len() as u32), true)
            .unwrap();
        assert!(!rx.on_binary_message(&part(0, &jpeg), true).unwrap());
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

        assert_eq!(
            rx.on_stream_start(&stream_cfg("none")),
            ArtworkAction::Clear
        );
        assert!(rx.current_ch0.is_none());

        rx.on_stream_start(&stream_cfg("album"));
        rx.on_binary_message(&announce(0, 100, jpeg.len() as u32), false)
            .unwrap();
        rx.on_binary_message(&part(0, &jpeg), false).unwrap();
        assert_eq!(rx.on_stream_end(), ArtworkAction::Clear);
        assert!(!rx.is_stream_active());
        assert!(rx.current_ch0.is_none());
        assert!(rx.pending_ch0.is_none());
    }
}
