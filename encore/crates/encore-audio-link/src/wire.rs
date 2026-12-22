//! Messages on the socket. One connection carries one stream of sound.
//!
//! Each message is an 8 byte header (kind, three zero bytes, body length as little-endian `u32`)
//! and its body. The first message must be [`ToEncore::Open`]; closing the connection drops
//! whatever has not been heard yet.

/// Raise this when a message changes. Both ends ship in the same binary, so there is no
/// negotiation: a mismatch means a broken build and the connection is refused.
pub const VERSION: u16 = 1;

/// Largest body either end accepts. A longer write is split over several messages.
pub const MAX_BODY: usize = 32 * 1024;

pub const HEADER: usize = 8;

/// Bytes of one sample: 32 bit float, little-endian.
pub const SAMPLE: usize = 4;

/// The kind of sound a stream carries. Samples are always 32 bit float.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: u8,
}

impl Format {
    /// The usual sample rates. Converting an odd one, such as 191,999, would take a filter of
    /// many megabytes.
    pub const RATES: [u32; 13] = [
        8_000, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 88_200, 96_000,
        176_400, 192_000,
    ];

    /// What Encore can play. Checked by both ends.
    pub fn is_supported(&self) -> bool {
        Format::RATES.contains(&self.rate) && matches!(self.channels, 1 | 2)
    }

    /// Bytes of one frame, which is one sample for every channel.
    pub fn frame(&self) -> usize {
        self.channels as usize * SAMPLE
    }

    /// Bytes that take `ms` milliseconds to play.
    pub fn bytes_in_ms(&self, ms: u32) -> usize {
        (self.rate as u64 * ms as u64 / 1000) as usize * self.frame()
    }
}

#[derive(Debug, PartialEq)]
pub enum ToEncore<'a> {
    Open {
        format: Format,
        corked: bool,
    },
    /// Whole frames only.
    Audio(&'a [u8]),
    /// Pause or resume. Queued sound stays queued.
    Cork(bool),
    /// Drop everything queued and count from zero again under a new `epoch`.
    Flush {
        epoch: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToLibrary {
    /// `frames` of the sound sent since the last flush have been heard. The first one also
    /// confirms that the stream is open.
    Played { epoch: u32, frames: u64 },
}

/// Why a peer's data was refused. The connection can't be used after this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    Header,
    TooLong,
    Kind,
    Body,
    Version,
    Format,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Refused::Header => "malformed header",
            Refused::TooLong => "message too long",
            Refused::Kind => "unknown message",
            Refused::Body => "malformed message",
            Refused::Version => "different version",
            Refused::Format => "unsupported sound format",
        })
    }
}

impl std::error::Error for Refused {}

const OPEN: u8 = 1;
const AUDIO: u8 = 2;
const CORK: u8 = 3;
const FLUSH: u8 = 4;
const PLAYED: u8 = 0x81;

pub fn header(kind: u8, len: usize) -> [u8; HEADER] {
    debug_assert!(len <= MAX_BODY);
    let mut h = [0; HEADER];
    h[0] = kind;
    h[4..].copy_from_slice(&(len as u32).to_le_bytes());
    h
}

/// The header for `len` bytes of sound, so the sender doesn't have to copy the sound itself.
pub fn audio_header(len: usize) -> [u8; HEADER] {
    header(AUDIO, len)
}

impl ToEncore<'_> {
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Vec::new();
        let kind = match self {
            ToEncore::Open { format, corked } => {
                body.extend(VERSION.to_le_bytes());
                body.push(format.channels);
                body.push(*corked as u8);
                body.extend(format.rate.to_le_bytes());
                OPEN
            }
            ToEncore::Audio(data) => {
                body.extend(*data);
                AUDIO
            }
            ToEncore::Cork(corked) => {
                body.push(*corked as u8);
                CORK
            }
            ToEncore::Flush { epoch } => {
                body.extend(epoch.to_le_bytes());
                FLUSH
            }
        };
        let mut message = header(kind, body.len()).to_vec();
        message.extend(body);
        message
    }

    fn decode(kind: u8, body: &[u8]) -> Result<ToEncore<'_>, Refused> {
        match (kind, body) {
            (OPEN, [v0, v1, channels, corked, r0, r1, r2, r3]) => {
                if u16::from_le_bytes([*v0, *v1]) != VERSION {
                    return Err(Refused::Version);
                }
                let format = Format {
                    rate: u32::from_le_bytes([*r0, *r1, *r2, *r3]),
                    channels: *channels,
                };
                if !format.is_supported() {
                    return Err(Refused::Format);
                }
                Ok(ToEncore::Open {
                    format,
                    corked: flag(*corked)?,
                })
            }
            (AUDIO, data) if !data.is_empty() => Ok(ToEncore::Audio(data)),
            (CORK, [corked]) => Ok(ToEncore::Cork(flag(*corked)?)),
            (FLUSH, [e0, e1, e2, e3]) => Ok(ToEncore::Flush {
                epoch: u32::from_le_bytes([*e0, *e1, *e2, *e3]),
            }),
            (OPEN | AUDIO | CORK | FLUSH, _) => Err(Refused::Body),
            _ => Err(Refused::Kind),
        }
    }
}

impl ToLibrary {
    pub fn encode(&self) -> Vec<u8> {
        let ToLibrary::Played { epoch, frames } = self;
        let mut message = header(PLAYED, 12).to_vec();
        message.extend(epoch.to_le_bytes());
        message.extend(frames.to_le_bytes());
        message
    }

    fn decode(kind: u8, body: &[u8]) -> Result<ToLibrary, Refused> {
        match (kind, body.len()) {
            (PLAYED, 12) => {
                let (epoch, frames) = body.split_at(4);
                Ok(ToLibrary::Played {
                    epoch: u32::from_le_bytes(epoch.try_into().unwrap_or_default()),
                    frames: u64::from_le_bytes(frames.try_into().unwrap_or_default()),
                })
            }
            (PLAYED, _) => Err(Refused::Body),
            _ => Err(Refused::Kind),
        }
    }
}

fn flag(b: u8) -> Result<bool, Refused> {
    match b {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Refused::Body),
    }
}

/// Puts messages back together from whatever pieces a socket delivers.
#[derive(Default)]
pub struct Inbox {
    data: Vec<u8>,
    at: usize,
}

impl Inbox {
    pub fn push(&mut self, bytes: &[u8]) {
        if self.at > 0 {
            self.data.drain(..self.at);
            self.at = 0;
        }
        self.data.extend_from_slice(bytes);
    }

    /// The next complete message for Encore, or `None` until more data arrives.
    pub fn next_for_encore(&mut self) -> Result<Option<ToEncore<'_>>, Refused> {
        match self.take()? {
            Some((kind, from, to)) => ToEncore::decode(kind, &self.data[from..to]).map(Some),
            None => Ok(None),
        }
    }

    /// The next complete message for the library, or `None` until more data arrives.
    pub fn next_for_library(&mut self) -> Result<Option<ToLibrary>, Refused> {
        match self.take()? {
            Some((kind, from, to)) => ToLibrary::decode(kind, &self.data[from..to]).map(Some),
            None => Ok(None),
        }
    }

    /// The kind and place of the next message, which then counts as taken.
    fn take(&mut self) -> Result<Option<(u8, usize, usize)>, Refused> {
        let rest = &self.data[self.at..];
        let Some(h) = rest.first_chunk::<HEADER>() else {
            return Ok(None);
        };
        if h[1..4] != [0; 3] {
            return Err(Refused::Header);
        }
        let len = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize;
        if len > MAX_BODY {
            return Err(Refused::TooLong);
        }
        if rest.len() < HEADER + len {
            return Ok(None);
        }
        let from = self.at + HEADER;
        self.at = from + len;
        Ok(Some((h[0], from, self.at)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CD: Format = Format {
        rate: 44_100,
        channels: 2,
    };

    #[test]
    fn messages_survive_the_trip_in_pieces_of_any_size() {
        let sound: Vec<u8> = (0..4096u32).map(|n| n as u8).collect();
        let all = [
            ToEncore::Open {
                format: CD,
                corked: true,
            },
            ToEncore::Audio(&sound),
            ToEncore::Cork(false),
            ToEncore::Flush { epoch: 7 },
            ToEncore::Audio(&sound[..8]),
        ];
        let stream: Vec<u8> = all.iter().flat_map(|m| m.encode()).collect();
        for piece in [1, 3, 8, 9, 1000, stream.len()] {
            let mut inbox = Inbox::default();
            let mut seen = 0;
            for bytes in stream.chunks(piece) {
                inbox.push(bytes);
                while let Some(m) = inbox.next_for_encore().unwrap() {
                    assert_eq!(m, all[seen], "message {seen} in pieces of {piece}");
                    seen += 1;
                }
            }
            assert_eq!(seen, all.len(), "pieces of {piece}");
        }
    }

    #[test]
    fn reports_come_back() {
        let sent = ToLibrary::Played {
            epoch: 3,
            frames: 1 << 40,
        };
        let mut inbox = Inbox::default();
        inbox.push(&sent.encode());
        assert_eq!(inbox.next_for_library(), Ok(Some(sent)));
        assert_eq!(inbox.next_for_library(), Ok(None));
    }

    #[test]
    fn the_sound_header_matches_a_full_message() {
        let sound = [1u8; 24];
        let whole = ToEncore::Audio(&sound).encode();
        assert_eq!(whole[..HEADER], audio_header(sound.len()));
    }

    #[test]
    fn anything_unexpected_is_refused() {
        let open = |edit: fn(&mut Vec<u8>)| {
            let mut m = ToEncore::Open {
                format: CD,
                corked: false,
            }
            .encode();
            edit(&mut m);
            m
        };
        let cases: [(&str, Vec<u8>, Refused); 11] = [
            (
                "dirty header",
                vec![1, 0, 9, 0, 0, 0, 0, 0],
                Refused::Header,
            ),
            (
                "huge length",
                vec![2, 0, 0, 0, 0xff, 0xff, 0xff, 0xff],
                Refused::TooLong,
            ),
            ("unknown kind", header(99, 0).to_vec(), Refused::Kind),
            (
                "a report sent the wrong way",
                ToLibrary::Played {
                    epoch: 0,
                    frames: 0,
                }
                .encode(),
                Refused::Kind,
            ),
            ("empty sound", header(AUDIO, 0).to_vec(), Refused::Body),
            ("short cork", header(CORK, 0).to_vec(), Refused::Body),
            (
                "odd cork",
                [header(CORK, 1).to_vec(), vec![2]].concat(),
                Refused::Body,
            ),
            (
                "short flush",
                [header(FLUSH, 2).to_vec(), vec![0, 0]].concat(),
                Refused::Body,
            ),
            ("other version", open(|m| m[8] = 9), Refused::Version),
            ("no channels", open(|m| m[10] = 0), Refused::Format),
            ("no rate", open(|m| m[12..16].fill(0)), Refused::Format),
        ];
        for (what, bytes, expected) in cases {
            let mut inbox = Inbox::default();
            inbox.push(&bytes);
            assert_eq!(inbox.next_for_encore(), Err(expected), "{what}");
        }
    }

    #[test]
    fn a_length_is_refused_before_its_body_is_awaited() {
        let mut inbox = Inbox::default();
        inbox.push(&header(AUDIO, MAX_BODY));
        assert_eq!(inbox.next_for_encore(), Ok(None), "the largest is fine");
        let mut inbox = Inbox::default();
        let mut h = header(AUDIO, 0);
        h[4..].copy_from_slice(&(MAX_BODY as u32 + 1).to_le_bytes());
        inbox.push(&h);
        assert_eq!(inbox.next_for_encore(), Err(Refused::TooLong));
    }

    #[test]
    fn formats() {
        assert_eq!(CD.frame(), 8);
        assert_eq!(CD.bytes_in_ms(500), 176_400);
        let odd = |rate, channels| Format { rate, channels }.is_supported();
        assert!(odd(48_000, 1) && odd(192_000, 2) && odd(8_000, 2));
        assert!(!odd(48_000, 0) && !odd(48_000, 6) && !odd(7_999, 2) && !odd(u32::MAX, 2));
        assert!(!odd(191_999, 2) && !odd(44_101, 2) && odd(44_100, 2));
    }
}
