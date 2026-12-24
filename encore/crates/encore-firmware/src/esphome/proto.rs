//! The part of ESPHome's native API that a voice assistant needs, in protobuf's wire format.
//!
//! Message numbers, fields and values are those of `api.proto` in `esphome/aioesphomeapi`, which is
//! the library that Home Assistant uses.

use anyhow::{anyhow, Result};

/// Since 1.15, there is `DeviceCapabilitiesResponse`.
const VERSION: (u32, u32) = (1, 15);

/// What a message is.
pub mod kind {
    pub const HELLO: u16 = 1;
    pub const HELLO_ANSWER: u16 = 2;
    pub const DISCONNECT: u16 = 5;
    pub const DISCONNECT_ANSWER: u16 = 6;
    pub const PING: u16 = 7;
    pub const PING_ANSWER: u16 = 8;
    pub const DEVICE_INFO: u16 = 9;
    pub const DEVICE_INFO_ANSWER: u16 = 10;
    pub const LIST_ENTITIES: u16 = 11;
    pub const LIST_ENTITIES_DONE: u16 = 19;
    pub const SUBSCRIBE_STATES: u16 = 20;
    pub const PLAYER_ENTITY: u16 = 63;
    pub const PLAYER_STATE: u16 = 64;
    pub const PLAYER_COMMAND: u16 = 65;
    pub const SUBSCRIBE_VOICE: u16 = 89;
    pub const RUN: u16 = 90;
    pub const RUN_ANSWER: u16 = 91;
    pub const EVENT: u16 = 92;
    pub const AUDIO: u16 = 106;
    pub const TIMER: u16 = 115;
    pub const ANNOUNCE: u16 = 119;
    pub const FINISHED: u16 = 120;
    pub const WAKE_WORDS: u16 = 121;
    pub const WAKE_WORDS_ANSWER: u16 = 122;
    pub const CAPABILITIES: u16 = 149;
    pub const CAPABILITIES_ANSWER: u16 = 150;
}

/// What happens in a run of Home Assistant's pipeline.
pub mod event {
    pub const ERROR: u64 = 0;
    pub const RUN_START: u64 = 1;
    pub const RUN_END: u64 = 2;
    pub const STT_END: u64 = 4;
    pub const INTENT_END: u64 = 6;
    pub const TTS_END: u64 = 8;
    pub const WAKE_WORD_START: u64 = 9;
    pub const WAKE_WORD_END: u64 = 10;
    pub const STT_VAD_END: u64 = 12;
    pub const INTENT_PROGRESS: u64 = 100;
}

pub mod timer {
    pub const CANCELLED: u64 = 2;
    pub const FINISHED: u64 = 3;
}

/// What the player can be told to do.
pub mod command {
    pub const STOP: u64 = 2;
    pub const MUTE: u64 = 3;
    pub const UNMUTE: u64 = 4;
}

/// Voice over this connection, timers, announcements, and starting a conversation. Without the bit
/// for "speaker" (2), Home Assistant sends the address of an answer instead of its sound. That comes
/// in full quality, and starts while a language model is still thinking about the rest.
const VOICE_FEATURES: u32 = 1 | 1 << 2 | 1 << 3 | 1 << 4 | 1 << 5;
/// Volume, mute, "play media", stop and announcements. Home Assistant needs "play media" for
/// announcements. There is no play, pause or next, so that "pause the music" goes to the service that
/// plays it.
const PLAYER_FEATURES: u32 = 1 << 2 | 1 << 3 | 1 << 9 | 1 << 12 | 1 << 20;
/// The only thing there is, besides the assistant itself. Home Assistant remembers it by this.
pub const PLAYER: u32 = 0x454E_4301;
/// What answers have to come as.
const RATE: u32 = crate::audio::MIXER_RATE;

const WIRE_VARINT: u32 = 0;
const WIRE_I64: u32 = 1;
const WIRE_LEN: u32 = 2;
const WIRE_I32: u32 = 5;

/// Strict protobuf wire encoder. Skips default zero/empty/false values per proto3 rules.
#[derive(Default)]
struct ProtoWriter {
    buf: Vec<u8>,
}

impl ProtoWriter {
    fn finish(self) -> Vec<u8> {
        self.buf
    }

    fn write_varint_raw(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.buf.push(((v as u8) & 0x7F) | 0x80);
            v >>= 7;
        }
        self.buf.push(v as u8);
    }

    fn write_tag(&mut self, field: u32, wire_type: u32) {
        self.write_varint_raw(((field as u64) << 3) | wire_type as u64);
    }

    fn write_fixed32(&mut self, field: u32, val: u32) {
        if val != 0 {
            self.write_tag(field, WIRE_I32);
            self.buf.extend_from_slice(&val.to_le_bytes());
        }
    }

    fn write_u32(&mut self, field: u32, val: u32) {
        if val != 0 {
            self.write_tag(field, WIRE_VARINT);
            self.write_varint_raw(val as u64);
        }
    }

    fn write_bool(&mut self, field: u32, val: bool) {
        if val {
            self.write_tag(field, WIRE_VARINT);
            self.buf.push(1);
        }
    }

    fn write_f32(&mut self, field: u32, val: f32) {
        if val != 0.0 || val.is_sign_negative() {
            self.write_tag(field, WIRE_I32);
            self.buf.extend_from_slice(&val.to_le_bytes());
        }
    }

    fn write_bytes(&mut self, field: u32, data: &[u8]) {
        if !data.is_empty() {
            self.write_tag(field, WIRE_LEN);
            self.write_varint_raw(data.len() as u64);
            self.buf.extend_from_slice(data);
        }
    }

    fn write_str(&mut self, field: u32, s: &str) {
        self.write_bytes(field, s.as_bytes());
    }

    fn write_submessage(&mut self, field: u32, sub: ProtoWriter) {
        let bytes = sub.finish();
        self.write_bytes(field, &bytes);
    }
}

/// Strict bounded protobuf wire decoder.
struct ProtoReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ProtoReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn read_varint(&mut self) -> Result<u64> {
        let mut result: u64 = 0;
        let mut shift: u32 = 0;
        for _ in 0..10 {
            let b = *self.data.get(self.pos).ok_or(anyhow!("truncated varint"))?;
            self.pos += 1;
            if shift == 63 && b > 1 {
                return Err(anyhow!("varint overflow"));
            }
            result |= ((b & 0x7F) as u64) << shift;
            if (b & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(anyhow!("varint exceeds 10 bytes"))
    }

    /// Read next `(field_number, wire_type)`, or `Ok(None)` at EOF.
    fn read_tag(&mut self) -> Result<Option<(u32, u32)>> {
        if self.pos >= self.data.len() {
            return Ok(None);
        }
        let tag = self.read_varint()?;
        let field = (tag >> 3) as u32;
        if field == 0 {
            return Err(anyhow!("invalid field number 0"));
        }
        let wire_type = (tag & 0x07) as u32;
        Ok(Some((field, wire_type)))
    }

    fn read_bytes(&mut self) -> Result<&'a [u8]> {
        let len_u64 = self.read_varint()?;
        let len = usize::try_from(len_u64).map_err(|_| anyhow!("length overflow"))?;
        if len > self.remaining() {
            return Err(anyhow!("length-delimited field truncated"));
        }
        let slice = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }

    fn read_fixed32(&mut self) -> Result<u32> {
        if self.remaining() < 4 {
            return Err(anyhow!("truncated fixed32"));
        }
        let mut arr = [0u8; 4];
        arr.copy_from_slice(&self.data[self.pos..self.pos + 4]);
        self.pos += 4;
        Ok(u32::from_le_bytes(arr))
    }
}

/// A message that was received: its fields, in the order they came. One that isn't there has the
/// value 0, or no text.
pub struct Message<'a>(Vec<(u32, Value<'a>)>);

enum Value<'a> {
    Number(u64),
    Bits(u32),
    Bytes(&'a [u8]),
}

impl<'a> Message<'a> {
    /// Nothing that is needed here has more.
    const MOST: usize = 256;

    pub fn read(data: &'a [u8]) -> Result<Message<'a>> {
        let (mut reader, mut fields) = (ProtoReader::new(data), Vec::new());
        while let Some((field, wire_type)) = reader.read_tag()? {
            if fields.len() >= Self::MOST {
                return Err(anyhow!("a message with too many fields"));
            }
            let value = match wire_type {
                WIRE_VARINT => Value::Number(reader.read_varint()?),
                WIRE_LEN => Value::Bytes(reader.read_bytes()?),
                WIRE_I32 => Value::Bits(reader.read_fixed32()?),
                WIRE_I64 => {
                    reader.read_fixed32()?;
                    reader.read_fixed32()?;
                    continue;
                }
                _ => return Err(anyhow!("unsupported wire type")),
            };
            fields.push((field, value));
        }
        Ok(Message(fields))
    }

    fn last(&self, field: u32) -> Option<&Value<'a>> {
        let mut all = self.0.iter().rev();
        all.find(|(f, _)| *f == field).map(|(_, value)| value)
    }

    pub fn number(&self, field: u32) -> u64 {
        match self.last(field) {
            Some(Value::Number(n)) => *n,
            _ => 0,
        }
    }

    pub fn is(&self, field: u32) -> bool {
        self.number(field) != 0
    }

    pub fn bits(&self, field: u32) -> u32 {
        match self.last(field) {
            Some(Value::Bits(bits)) => *bits,
            _ => 0,
        }
    }

    pub fn text(&self, field: u32) -> &'a str {
        match self.last(field) {
            Some(Value::Bytes(bytes)) => std::str::from_utf8(bytes).unwrap_or_default(),
            _ => "",
        }
    }

    /// Events come with pairs of a name and a value. This looks for one of them.
    pub fn detail(&self, name: &str) -> &'a str {
        let mut pairs = self.0.iter().filter_map(|(field, value)| match value {
            Value::Bytes(pair) if *field == 2 => Message::read(pair).ok(),
            _ => None,
        });
        let pair = pairs.find(|pair| pair.text(1) == name);
        pair.map(|pair| pair.text(2)).unwrap_or_default()
    }
}

pub fn hello(name: &str, ping_every: u32) -> Vec<u8> {
    let mut w = ProtoWriter::default();
    w.write_u32(1, VERSION.0);
    w.write_u32(2, VERSION.1);
    w.write_str(3, truncate_utf8(encore_common::VERSION, 32));
    w.write_str(4, name);
    w.write_u32(5, ping_every);
    w.finish()
}

/// `mac` is how Home Assistant recognises the speaker, even if its name or address changes.
pub fn device_info(name: &str, mac: &str, friendly_name: &str) -> Vec<u8> {
    let mut w = ProtoWriter::default();
    w.write_str(2, name);
    w.write_str(3, &mac.to_ascii_uppercase());
    w.write_str(4, truncate_utf8(encore_common::VERSION, 32));
    w.write_str(6, "Harman Kardon Invoke");
    w.write_str(8, "encore.invoke");
    w.write_str(9, truncate_utf8(encore_common::VERSION, 32));
    w.write_u32(10, 80); // the dashboard
    w.write_str(12, "Encore");
    w.write_str(13, truncate_utf8(friendly_name, 120));
    w.write_u32(17, VOICE_FEATURES);
    w.write_bool(19, true); // encrypted, and there is no way to send a new key over this
    w.finish()
}

pub fn capabilities() -> Vec<u8> {
    let mut voice = ProtoWriter::default();
    voice.write_u32(1, VOICE_FEATURES);
    let mut w = ProtoWriter::default();
    w.write_submessage(2, voice);
    w.finish()
}

/// The player that sets the volume and plays announcements. Without a name, it is called like the
/// speaker. Home Assistant converts everything into the format that stands here.
pub fn player_entity() -> Vec<u8> {
    let mut w = ProtoWriter::default();
    w.write_str(1, "media_player");
    w.write_fixed32(2, PLAYER);
    for purpose in [0, 1] {
        // for music, and for announcements
        let mut format = ProtoWriter::default();
        format.write_str(1, "wav");
        format.write_u32(2, RATE);
        format.write_u32(3, 1);
        format.write_u32(4, purpose);
        format.write_u32(5, 2);
        w.write_submessage(9, format);
    }
    w.write_u32(11, PLAYER_FEATURES);
    w.finish()
}

/// `volume` goes from 0 to 100.
pub fn player_state(announces: bool, volume: u8, muted: bool) -> Vec<u8> {
    let mut w = ProtoWriter::default();
    w.write_fixed32(1, PLAYER);
    w.write_u32(2, if announces { 4 } else { 1 });
    w.write_f32(3, f32::from(volume.min(100)) / 100.0);
    w.write_bool(4, muted);
    w.finish()
}

/// Asks for a run that begins with the wake word, or with what somebody says.
pub fn start_run(wake_word: bool) -> Vec<u8> {
    let mut audio = ProtoWriter::default();
    audio.write_f32(3, 1.0); // louder or quieter: older versions take 0 for silence
    let mut w = ProtoWriter::default();
    w.write_bool(1, true);
    w.write_u32(3, if wake_word { 1 | 2 } else { 1 }); // 1: notice when somebody has finished
    w.write_submessage(4, audio);
    w.finish()
}

pub fn abort_run() -> Vec<u8> {
    Vec::new() // "start" is false
}

pub fn audio(sound: &[u8]) -> Vec<u8> {
    let mut w = ProtoWriter::default();
    w.write_bytes(1, sound);
    w.finish()
}

pub fn end_of_audio() -> Vec<u8> {
    let mut w = ProtoWriter::default();
    w.write_bool(2, true);
    w.finish()
}

/// An answer or an announcement has been heard.
pub fn finished(success: bool) -> Vec<u8> {
    let mut w = ProtoWriter::default();
    w.write_bool(1, success);
    w.finish()
}

pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[derive(Clone)]
    pub enum Part<'a> {
        Number(u32, u64),
        Bits(u32, u32),
        Text(u32, &'a str),
    }

    pub fn message(parts: &[Part]) -> Vec<u8> {
        let mut w = ProtoWriter::default();
        for part in parts {
            match part {
                Part::Number(field, n) => w.write_u32(*field, *n as u32),
                Part::Bits(field, bits) => w.write_fixed32(*field, *bits),
                Part::Text(field, text) => w.write_str(*field, text),
            }
        }
        w.finish()
    }

    /// An event, the way Home Assistant sends it.
    pub fn event(kind: u64, details: &[(&str, &str)]) -> Vec<u8> {
        let mut w = ProtoWriter::default();
        w.write_u32(1, kind as u32);
        for (name, value) in details {
            let mut pair = ProtoWriter::default();
            pair.write_str(1, name);
            pair.write_str(2, value);
            w.write_submessage(2, pair);
        }
        w.finish()
    }

    #[test]
    fn what_is_written_can_be_read() {
        let hello = hello("kitchen", 30);
        let hello = Message::read(&hello).unwrap();
        assert_eq!((hello.number(1), hello.number(2)), (1, 15));
        assert_eq!((hello.text(4), hello.number(5)), ("kitchen", 30));
        let state = player_state(true, 50, false);
        let state = Message::read(&state).unwrap();
        assert_eq!((state.bits(1), state.number(2)), (PLAYER, 4));
        assert_eq!(f32::from_bits(state.bits(3)), 0.5);
        assert!(!state.is(4) && !state.is(99) && state.text(99).is_empty());
    }

    #[test]
    fn an_event_has_details() {
        let bytes = event(event::INTENT_END, &[("speech", "x"), ("continue", "1")]);
        let message = Message::read(&bytes).unwrap();
        assert_eq!(message.number(1), event::INTENT_END);
        assert_eq!(message.detail("continue"), "1");
        assert_eq!(message.detail("nothing"), "");
        // An error is 0, which isn't even sent.
        assert_eq!(
            Message::read(&event(event::ERROR, &[])).unwrap().number(1),
            0
        );
    }

    #[test]
    fn known_bytes() {
        assert!(abort_run().is_empty());
        assert_eq!(end_of_audio(), [0x10, 1]);
        assert_eq!(finished(true), [0x08, 1]);
        assert_eq!(
            start_run(false),
            [8, 1, 0x18, 1, 0x22, 5, 0x1D, 0, 0, 0x80, 0x3F]
        );
        assert_eq!(audio(&[7; 300])[..3], [0x0A, 0xAC, 0x02]);
    }

    #[test]
    fn nonsense_is_an_error_and_never_a_panic() {
        for bad in [
            &[0x08][..],
            &[0x08, 0x80],
            &[0x0A, 5, 1],
            &[
                0x0A, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 1,
            ],
            &[0x0D, 1, 2],
            &[0x09, 1, 2, 3, 4],
            &[0x0B],
            &[0x00],
        ] {
            assert!(Message::read(bad).is_err(), "{bad:?}");
        }
        assert!(Message::read(&[8, 1].repeat(257)).is_err());
        assert_eq!(Message::read(&[0x0A, 1, 0xFF]).unwrap().text(1), "");
        let mut random = 1u32;
        for len in 0..2_000 {
            let bytes: Vec<u8> = (0..len % 64)
                .map(|_| {
                    random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (random >> 24) as u8
                })
                .collect();
            if let Ok(message) = Message::read(&bytes) {
                message.detail("x");
            }
        }
    }
}
