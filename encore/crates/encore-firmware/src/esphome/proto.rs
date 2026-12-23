//! Hand-rolled protobuf encoder/decoder for the subset of ESPHome's Native API
//! used by Encore's Voice Satellite mode (zero external dependencies).
//!
//! Message IDs, field numbers, and enum values verified against
//! `esphome/aioesphomeapi` `api.proto` (v46.35.2, commit `ebec6af`).

use std::fmt;

/// Protocol version advertised in `HelloResponse` (1.15 supports `DeviceCapabilitiesResponse`).
pub const API_VERSION_MAJOR: u32 = 1;
pub const API_VERSION_MINOR: u32 = 15;

// ── Message IDs ──
pub const MSG_HELLO_REQUEST: u16 = 1;
pub const MSG_HELLO_RESPONSE: u16 = 2;
pub const MSG_DISCONNECT_REQUEST: u16 = 5;
pub const MSG_DISCONNECT_RESPONSE: u16 = 6;
pub const MSG_PING_REQUEST: u16 = 7;
pub const MSG_PING_RESPONSE: u16 = 8;
pub const MSG_DEVICE_INFO_REQUEST: u16 = 9;
pub const MSG_DEVICE_INFO_RESPONSE: u16 = 10;
pub const MSG_LIST_ENTITIES_REQUEST: u16 = 11;
pub const MSG_LIST_ENTITIES_DONE_RESPONSE: u16 = 19;
pub const MSG_SUBSCRIBE_STATES_REQUEST: u16 = 20;
pub const MSG_SUBSCRIBE_LOGS_REQUEST: u16 = 28;
pub const MSG_SUBSCRIBE_HA_SERVICES_REQUEST: u16 = 34;
pub const MSG_SUBSCRIBE_HA_STATES_REQUEST: u16 = 38;
pub const MSG_LIST_ENTITIES_MEDIA_PLAYER_RESPONSE: u16 = 63;
pub const MSG_MEDIA_PLAYER_STATE_RESPONSE: u16 = 64;
pub const MSG_MEDIA_PLAYER_COMMAND_REQUEST: u16 = 65;
pub const MSG_SUBSCRIBE_VOICE_ASSISTANT_REQUEST: u16 = 89;
pub const MSG_VOICE_ASSISTANT_REQUEST: u16 = 90;
pub const MSG_VOICE_ASSISTANT_RESPONSE: u16 = 91;
pub const MSG_VOICE_ASSISTANT_EVENT_RESPONSE: u16 = 92;
pub const MSG_VOICE_ASSISTANT_AUDIO: u16 = 106;
pub const MSG_VOICE_ASSISTANT_TIMER_EVENT_RESPONSE: u16 = 115;
pub const MSG_VOICE_ASSISTANT_ANNOUNCE_REQUEST: u16 = 119;
pub const MSG_VOICE_ASSISTANT_ANNOUNCE_FINISHED: u16 = 120;
pub const MSG_VOICE_ASSISTANT_CONFIGURATION_REQUEST: u16 = 121;
pub const MSG_VOICE_ASSISTANT_CONFIGURATION_RESPONSE: u16 = 122;
pub const MSG_VOICE_ASSISTANT_SET_CONFIGURATION: u16 = 123;
pub const MSG_DEVICE_CAPABILITIES_REQUEST: u16 = 149;
pub const MSG_DEVICE_CAPABILITIES_RESPONSE: u16 = 150;

// ── Feature bitmasks ──

/// `VoiceAssistantFeature` (Option B2: `SPEAKER` bit `1 << 1` is deliberately 0 so HA
/// streams TTS and announcements via the scoped `media_player` entity at native 48 kHz WAV
/// with early LLM->TTS streaming enabled).
pub const VA_FEATURE_VOICE_ASSISTANT: u32 = 1 << 0;
pub const VA_FEATURE_API_AUDIO: u32 = 1 << 2;
pub const VA_FEATURE_TIMERS: u32 = 1 << 3;
pub const VA_FEATURE_ANNOUNCE: u32 = 1 << 4;
pub const VA_FEATURE_START_CONVERSATION: u32 = 1 << 5;
pub const VOICE_ASSISTANT_FEATURES: u32 = VA_FEATURE_VOICE_ASSISTANT
    | VA_FEATURE_API_AUDIO
    | VA_FEATURE_TIMERS
    | VA_FEATURE_ANNOUNCE
    | VA_FEATURE_START_CONVERSATION; // 0x3D (61)

/// Stable entity key for Encore's scoped announcement/volume `media_player` entity.
pub const MEDIA_PLAYER_KEY: u32 = 0x454E_4301;

/// `MediaPlayerEntityFeature` flags deliberately scoped to omit PLAY/PAUSE/NEXT/PREVIOUS
/// so area-wide Assist music commands do not collide with Sendspin / Music Assistant.
pub const MP_FEATURE_VOLUME_SET: u32 = 1 << 2;
pub const MP_FEATURE_VOLUME_MUTE: u32 = 1 << 3;
pub const MP_FEATURE_PLAY_MEDIA: u32 = 1 << 9;
pub const MP_FEATURE_STOP: u32 = 1 << 12;
pub const MP_FEATURE_MEDIA_ANNOUNCE: u32 = 1 << 20;
pub const MEDIA_PLAYER_FEATURES: u32 = MP_FEATURE_VOLUME_SET
    | MP_FEATURE_VOLUME_MUTE
    | MP_FEATURE_PLAY_MEDIA
    | MP_FEATURE_STOP
    | MP_FEATURE_MEDIA_ANNOUNCE;

// ── Voice Assistant flags & enums ──
pub const VA_SUBSCRIBE_API_AUDIO: u32 = 1 << 2; // 4 in aioesphomeapi/model.py (api.proto lists 1)
pub const VA_REQUEST_USE_VAD: u32 = 1;
pub const VA_REQUEST_USE_WAKE_WORD: u32 = 2;

pub const MP_FORMAT_PURPOSE_DEFAULT: u32 = 0;
pub const MP_FORMAT_PURPOSE_ANNOUNCEMENT: u32 = 1;

/// `VoiceAssistantEvent` enum values from `api.proto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceAssistantEvent {
    Error,
    RunStart,
    RunEnd,
    SttStart,
    SttEnd,
    IntentStart,
    IntentEnd,
    TtsStart,
    TtsEnd,
    WakeWordStart,
    WakeWordEnd,
    SttVadStart,
    SttVadEnd,
    WakeWordRejected,
    TtsStreamStart,
    TtsStreamEnd,
    IntentProgress,
    Unknown(u32),
}

impl From<u32> for VoiceAssistantEvent {
    fn from(v: u32) -> Self {
        match v {
            0 => Self::Error,
            1 => Self::RunStart,
            2 => Self::RunEnd,
            3 => Self::SttStart,
            4 => Self::SttEnd,
            5 => Self::IntentStart,
            6 => Self::IntentEnd,
            7 => Self::TtsStart,
            8 => Self::TtsEnd,
            9 => Self::WakeWordStart,
            10 => Self::WakeWordEnd,
            11 => Self::SttVadStart,
            12 => Self::SttVadEnd,
            13 => Self::WakeWordRejected,
            98 => Self::TtsStreamStart,
            99 => Self::TtsStreamEnd,
            100 => Self::IntentProgress,
            other => Self::Unknown(other),
        }
    }
}

/// `VoiceAssistantTimerEvent` enum values from `api.proto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceAssistantTimerEvent {
    Started,
    Updated,
    Cancelled,
    Finished,
    Unknown(u32),
}

impl From<u32> for VoiceAssistantTimerEvent {
    fn from(v: u32) -> Self {
        match v {
            0 => Self::Started,
            1 => Self::Updated,
            2 => Self::Cancelled,
            3 => Self::Finished,
            other => Self::Unknown(other),
        }
    }
}

/// `MediaPlayerState` enum values from `api.proto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum MediaPlayerState {
    Idle = 1,
    Playing = 2,
    Announcing = 4,
}

/// `MediaPlayerCommand` enum values from `api.proto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaPlayerCommand {
    Play,
    Pause,
    Stop,
    Mute,
    Unmute,
    Toggle,
    VolumeUp,
    VolumeDown,
    Unknown(u32),
}

impl From<u32> for MediaPlayerCommand {
    fn from(v: u32) -> Self {
        match v {
            0 => Self::Play,
            1 => Self::Pause,
            2 => Self::Stop,
            3 => Self::Mute,
            4 => Self::Unmute,
            5 => Self::Toggle,
            6 => Self::VolumeUp,
            7 => Self::VolumeDown,
            other => Self::Unknown(other),
        }
    }
}

// ── Errors & low-level protobuf wire codec ──

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoError(pub &'static str);

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ProtoError {}

const WIRE_VARINT: u32 = 0;
const WIRE_I64: u32 = 1;
const WIRE_LEN: u32 = 2;
const WIRE_I32: u32 = 5;

/// Strict protobuf wire encoder. Skips default zero/empty/false values per proto3 rules.
#[derive(Default)]
pub struct ProtoWriter {
    buf: Vec<u8>,
}

impl ProtoWriter {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn finish(self) -> Vec<u8> {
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

    pub fn write_u32(&mut self, field: u32, val: u32) {
        if val != 0 {
            self.write_tag(field, WIRE_VARINT);
            self.write_varint_raw(val as u64);
        }
    }

    pub fn write_bool(&mut self, field: u32, val: bool) {
        if val {
            self.write_tag(field, WIRE_VARINT);
            self.buf.push(1);
        }
    }

    pub fn write_fixed32(&mut self, field: u32, val: u32) {
        if val != 0 {
            self.write_tag(field, WIRE_I32);
            self.buf.extend_from_slice(&val.to_le_bytes());
        }
    }

    pub fn write_f32(&mut self, field: u32, val: f32) {
        if val != 0.0 || val.is_sign_negative() {
            self.write_tag(field, WIRE_I32);
            self.buf.extend_from_slice(&val.to_le_bytes());
        }
    }

    pub fn write_bytes(&mut self, field: u32, data: &[u8]) {
        if !data.is_empty() {
            self.write_tag(field, WIRE_LEN);
            self.write_varint_raw(data.len() as u64);
            self.buf.extend_from_slice(data);
        }
    }

    pub fn write_str(&mut self, field: u32, s: &str) {
        self.write_bytes(field, s.as_bytes());
    }

    pub fn write_submessage(&mut self, field: u32, sub: ProtoWriter) {
        let bytes = sub.finish();
        self.write_bytes(field, &bytes);
    }
}

/// Strict bounded protobuf wire decoder.
pub struct ProtoReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ProtoReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    pub fn read_varint(&mut self) -> Result<u64, ProtoError> {
        let mut result: u64 = 0;
        let mut shift: u32 = 0;
        for _ in 0..10 {
            let b = *self
                .data
                .get(self.pos)
                .ok_or(ProtoError("truncated varint"))?;
            self.pos += 1;
            if shift == 63 && b > 1 {
                return Err(ProtoError("varint overflow"));
            }
            result |= ((b & 0x7F) as u64) << shift;
            if (b & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(ProtoError("varint exceeds 10 bytes"))
    }

    /// Read next `(field_number, wire_type)`, or `Ok(None)` at EOF.
    pub fn read_tag(&mut self) -> Result<Option<(u32, u32)>, ProtoError> {
        if self.pos >= self.data.len() {
            return Ok(None);
        }
        let tag = self.read_varint()?;
        let field = (tag >> 3) as u32;
        if field == 0 {
            return Err(ProtoError("invalid field number 0"));
        }
        let wire_type = (tag & 0x07) as u32;
        Ok(Some((field, wire_type)))
    }

    pub fn read_bytes(&mut self) -> Result<&'a [u8], ProtoError> {
        let len_u64 = self.read_varint()?;
        let len = usize::try_from(len_u64).map_err(|_| ProtoError("length overflow"))?;
        if len > self.remaining() {
            return Err(ProtoError("length-delimited field truncated"));
        }
        let slice = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }

    pub fn read_str(&mut self) -> Result<String, ProtoError> {
        let bytes = self.read_bytes()?;
        std::str::from_utf8(bytes)
            .map(|s| s.to_string())
            .map_err(|_| ProtoError("invalid UTF-8 string"))
    }

    pub fn read_fixed32(&mut self) -> Result<u32, ProtoError> {
        if self.remaining() < 4 {
            return Err(ProtoError("truncated fixed32"));
        }
        let mut arr = [0u8; 4];
        arr.copy_from_slice(&self.data[self.pos..self.pos + 4]);
        self.pos += 4;
        Ok(u32::from_le_bytes(arr))
    }

    pub fn read_f32(&mut self) -> Result<f32, ProtoError> {
        Ok(f32::from_bits(self.read_fixed32()?))
    }

    pub fn read_u32(&mut self) -> Result<u32, ProtoError> {
        Ok(self.read_varint()? as u32)
    }

    pub fn read_bool(&mut self) -> Result<bool, ProtoError> {
        Ok(self.read_varint()? != 0)
    }

    pub fn skip_field(&mut self, wire_type: u32) -> Result<(), ProtoError> {
        match wire_type {
            WIRE_VARINT => {
                self.read_varint()?;
                Ok(())
            }
            WIRE_I64 => {
                if self.remaining() < 8 {
                    return Err(ProtoError("truncated fixed64"));
                }
                self.pos += 8;
                Ok(())
            }
            WIRE_LEN => {
                self.read_bytes()?;
                Ok(())
            }
            WIRE_I32 => {
                self.read_fixed32()?;
                Ok(())
            }
            _ => Err(ProtoError("unsupported wire type")),
        }
    }
}

// ── Typed message structs & codecs ──

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HelloRequest {
    pub client_info: String,
    pub api_version_major: u32,
    pub api_version_minor: u32,
}

impl HelloRequest {
    pub fn decode(data: &[u8]) -> Result<Self, ProtoError> {
        let mut r = ProtoReader::new(data);
        let mut out = Self::default();
        while let Some((field, wt)) = r.read_tag()? {
            match (field, wt) {
                (1, WIRE_LEN) => out.client_info = r.read_str()?,
                (2, WIRE_VARINT) => out.api_version_major = r.read_u32()?,
                (3, WIRE_VARINT) => out.api_version_minor = r.read_u32()?,
                (_, wt) => r.skip_field(wt)?,
            }
        }
        Ok(out)
    }
}

pub fn encode_hello_response(server_info: &str, name: &str, keepalive_secs: u32) -> Vec<u8> {
    let mut w = ProtoWriter::new();
    w.write_u32(1, API_VERSION_MAJOR);
    w.write_u32(2, API_VERSION_MINOR);
    w.write_str(3, truncate_utf8(server_info, 32));
    w.write_str(4, truncate_utf8(name, 31));
    if keepalive_secs != 60 {
        w.write_u32(5, keepalive_secs);
    }
    w.finish()
}

pub struct DeviceInfoFields<'a> {
    pub name: &'a str,
    pub mac_upper: &'a str,
    pub version: &'a str,
    pub friendly_name: &'a str,
    pub voice_assistant_feature_flags: u32,
}

pub fn encode_device_info_response(info: &DeviceInfoFields<'_>) -> Vec<u8> {
    let mut w = ProtoWriter::new();
    w.write_str(2, truncate_utf8(info.name, 31));
    w.write_str(3, truncate_utf8(info.mac_upper, 17));
    w.write_str(4, truncate_utf8(info.version, 32));
    w.write_str(5, "");
    w.write_str(6, "Harman Kardon Invoke");
    w.write_str(8, "encore.invoke");
    w.write_str(9, truncate_utf8(info.version, 127));
    w.write_u32(10, 443);
    w.write_str(12, "Encore");
    w.write_str(13, truncate_utf8(info.friendly_name, 120));
    w.write_u32(17, info.voice_assistant_feature_flags);
    w.write_bool(19, true); // api_encryption_supported
    w.write_bool(26, false); // api_encryption_provisionable (never accept zero-PSK)
    w.finish()
}

pub fn encode_device_capabilities_response(voice_assistant_feature_flags: u32) -> Vec<u8> {
    let mut va = ProtoWriter::new();
    va.write_u32(1, voice_assistant_feature_flags);
    let mut w = ProtoWriter::new();
    w.write_submessage(2, va);
    w.finish()
}

pub fn encode_list_entities_media_player(key: u32, sample_rate: u32) -> Vec<u8> {
    let mut w = ProtoWriter::new();
    w.write_str(1, "media_player");
    w.write_fixed32(2, key);
    // Field 3 (`name`) is intentionally empty: HA composes "<device>" for primary entities.
    for purpose in [MP_FORMAT_PURPOSE_DEFAULT, MP_FORMAT_PURPOSE_ANNOUNCEMENT] {
        let mut fmt_msg = ProtoWriter::new();
        fmt_msg.write_str(1, "wav");
        fmt_msg.write_u32(2, sample_rate);
        fmt_msg.write_u32(3, 1); // mono
        fmt_msg.write_u32(4, purpose);
        fmt_msg.write_u32(5, 2); // 16-bit S16_LE
        w.write_submessage(9, fmt_msg);
    }
    w.write_u32(11, MEDIA_PLAYER_FEATURES);
    w.finish()
}

pub fn encode_media_player_state(
    key: u32,
    state: MediaPlayerState,
    volume: f32,
    muted: bool,
) -> Vec<u8> {
    let mut w = ProtoWriter::new();
    w.write_fixed32(1, key);
    w.write_u32(2, state as u32);
    w.write_f32(3, volume.clamp(0.0, 1.0));
    w.write_bool(4, muted);
    w.finish()
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct MediaPlayerCommandRequest {
    pub key: u32,
    pub has_command: bool,
    pub command: u32,
    pub has_volume: bool,
    pub volume: f32,
    pub has_media_url: bool,
    pub media_url: String,
    pub has_announcement: bool,
    pub announcement: bool,
}

impl MediaPlayerCommandRequest {
    pub fn decode(data: &[u8]) -> Result<Self, ProtoError> {
        let mut r = ProtoReader::new(data);
        let mut out = Self::default();
        while let Some((field, wt)) = r.read_tag()? {
            match (field, wt) {
                (1, WIRE_I32) => out.key = r.read_fixed32()?,
                (2, WIRE_VARINT) => out.has_command = r.read_bool()?,
                (3, WIRE_VARINT) => out.command = r.read_u32()?,
                (4, WIRE_VARINT) => out.has_volume = r.read_bool()?,
                (5, WIRE_I32) => out.volume = r.read_f32()?,
                (6, WIRE_VARINT) => out.has_media_url = r.read_bool()?,
                (7, WIRE_LEN) => out.media_url = r.read_str()?,
                (8, WIRE_VARINT) => out.has_announcement = r.read_bool()?,
                (9, WIRE_VARINT) => out.announcement = r.read_bool()?,
                (_, wt) => r.skip_field(wt)?,
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SubscribeVoiceAssistantRequest {
    pub subscribe: bool,
    pub flags: u32,
}

impl SubscribeVoiceAssistantRequest {
    pub fn decode(data: &[u8]) -> Result<Self, ProtoError> {
        let mut r = ProtoReader::new(data);
        let mut out = Self::default();
        while let Some((field, wt)) = r.read_tag()? {
            match (field, wt) {
                (1, WIRE_VARINT) => out.subscribe = r.read_bool()?,
                (2, WIRE_VARINT) => out.flags = r.read_u32()?,
                (_, wt) => r.skip_field(wt)?,
            }
        }
        Ok(out)
    }
}

pub fn encode_voice_assistant_request(start: bool, conversation_id: &str, flags: u32) -> Vec<u8> {
    let mut w = ProtoWriter::new();
    w.write_bool(1, start);
    w.write_str(2, conversation_id);
    w.write_u32(3, flags);
    if start {
        let mut audio = ProtoWriter::new();
        audio.write_f32(3, 1.0); // volume_multiplier = 1.0 (0 would silence STT)
        w.write_submessage(4, audio);
    }
    w.finish()
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VoiceAssistantResponse {
    pub port: u32,
    pub error: bool,
}

impl VoiceAssistantResponse {
    pub fn decode(data: &[u8]) -> Result<Self, ProtoError> {
        let mut r = ProtoReader::new(data);
        let mut out = Self::default();
        while let Some((field, wt)) = r.read_tag()? {
            match (field, wt) {
                (1, WIRE_VARINT) => out.port = r.read_u32()?,
                (2, WIRE_VARINT) => out.error = r.read_bool()?,
                (_, wt) => r.skip_field(wt)?,
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceAssistantEventResponse {
    pub event_type: VoiceAssistantEvent,
    pub data: Vec<(String, String)>,
}

impl VoiceAssistantEventResponse {
    pub fn decode(data: &[u8]) -> Result<Self, ProtoError> {
        let mut r = ProtoReader::new(data);
        let mut raw_type: u32 = 0;
        let mut pairs = Vec::new();
        while let Some((field, wt)) = r.read_tag()? {
            match (field, wt) {
                (1, WIRE_VARINT) => raw_type = r.read_u32()?,
                (2, WIRE_LEN) => {
                    let sub = r.read_bytes()?;
                    let mut sr = ProtoReader::new(sub);
                    let mut name = String::new();
                    let mut value = String::new();
                    while let Some((sf, swt)) = sr.read_tag()? {
                        match (sf, swt) {
                            (1, WIRE_LEN) => name = sr.read_str()?,
                            (2, WIRE_LEN) => value = sr.read_str()?,
                            (_, swt) => sr.skip_field(swt)?,
                        }
                    }
                    pairs.push((name, value));
                }
                (_, wt) => r.skip_field(wt)?,
            }
        }
        Ok(Self {
            event_type: VoiceAssistantEvent::from(raw_type),
            data: pairs,
        })
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.data
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

pub fn encode_voice_assistant_audio(pcm: &[u8], end: bool) -> Vec<u8> {
    let mut w = ProtoWriter::new();
    w.write_bytes(1, pcm);
    w.write_bool(2, end);
    w.finish()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceAssistantTimerEventResponse {
    pub event_type: VoiceAssistantTimerEvent,
    pub timer_id: String,
    pub name: String,
    pub total_seconds: u32,
    pub seconds_left: u32,
    pub is_active: bool,
}

impl VoiceAssistantTimerEventResponse {
    pub fn decode(data: &[u8]) -> Result<Self, ProtoError> {
        let mut r = ProtoReader::new(data);
        let mut raw_type: u32 = 0;
        let mut timer_id = String::new();
        let mut name = String::new();
        let mut total_seconds = 0;
        let mut seconds_left = 0;
        let mut is_active = false;
        while let Some((field, wt)) = r.read_tag()? {
            match (field, wt) {
                (1, WIRE_VARINT) => raw_type = r.read_u32()?,
                (2, WIRE_LEN) => timer_id = r.read_str()?,
                (3, WIRE_LEN) => name = r.read_str()?,
                (4, WIRE_VARINT) => total_seconds = r.read_u32()?,
                (5, WIRE_VARINT) => seconds_left = r.read_u32()?,
                (6, WIRE_VARINT) => is_active = r.read_bool()?,
                (_, wt) => r.skip_field(wt)?,
            }
        }
        Ok(Self {
            event_type: VoiceAssistantTimerEvent::from(raw_type),
            timer_id,
            name,
            total_seconds,
            seconds_left,
            is_active,
        })
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VoiceAssistantAnnounceRequest {
    pub media_id: String,
    pub text: String,
    pub preannounce_media_id: String,
    pub start_conversation: bool,
}

impl VoiceAssistantAnnounceRequest {
    pub fn decode(data: &[u8]) -> Result<Self, ProtoError> {
        let mut r = ProtoReader::new(data);
        let mut out = Self::default();
        while let Some((field, wt)) = r.read_tag()? {
            match (field, wt) {
                (1, WIRE_LEN) => out.media_id = r.read_str()?,
                (2, WIRE_LEN) => out.text = r.read_str()?,
                (3, WIRE_LEN) => out.preannounce_media_id = r.read_str()?,
                (4, WIRE_VARINT) => out.start_conversation = r.read_bool()?,
                (_, wt) => r.skip_field(wt)?,
            }
        }
        Ok(out)
    }
}

pub fn encode_voice_assistant_announce_finished(success: bool) -> Vec<u8> {
    let mut w = ProtoWriter::new();
    w.write_bool(1, success);
    w.finish()
}

/// Empty wake-word config response (keeps on-device wake words pluggable later
/// without causing HA's 5-second setup stall on `ANNOUNCE`-capable devices).
pub fn encode_empty_voice_assistant_configuration_response() -> Vec<u8> {
    Vec::new()
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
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
mod tests {
    use super::*;

    #[test]
    fn feature_flags_match_option_b2_spec() {
        // VOICE_ASSISTANT(1) | API_AUDIO(4) | TIMERS(8) | ANNOUNCE(16) | START_CONVERSATION(32) = 61
        assert_eq!(VOICE_ASSISTANT_FEATURES, 0x3D);
        // SPEAKER bit (1 << 1) must stay 0 for Option B2.
        assert_eq!(VOICE_ASSISTANT_FEATURES & (1 << 1), 0);
        // Media player omits PLAY/PAUSE/NEXT/PREVIOUS.
        assert_eq!(MEDIA_PLAYER_FEATURES & (1 << 0), 0); // PAUSE
        assert_eq!(MEDIA_PLAYER_FEATURES & (1 << 14), 0); // PLAY
        assert_ne!(MEDIA_PLAYER_FEATURES & MP_FEATURE_MEDIA_ANNOUNCE, 0);
        assert_ne!(MEDIA_PLAYER_FEATURES & MP_FEATURE_VOLUME_SET, 0);
        assert_ne!(MEDIA_PLAYER_FEATURES & MP_FEATURE_VOLUME_MUTE, 0);
        assert_ne!(MEDIA_PLAYER_FEATURES & MP_FEATURE_PLAY_MEDIA, 0);
        assert_ne!(MEDIA_PLAYER_FEATURES & MP_FEATURE_STOP, 0);
    }

    #[test]
    fn hello_and_device_info_wire_fields() {
        let mut req_w = ProtoWriter::new();
        req_w.write_str(1, "Home Assistant 2026.12");
        req_w.write_u32(2, 1);
        req_w.write_u32(3, 21);
        req_w.write_bool(4, true); // unknown/extra field skipped cleanly
        let req = HelloRequest::decode(&req_w.finish()).unwrap();
        assert_eq!(req.client_info, "Home Assistant 2026.12");
        assert_eq!(req.api_version_major, 1);
        assert_eq!(req.api_version_minor, 21);

        let resp = encode_hello_response("0.1.0-cf.15", "kitchen-invoke", 30);
        let mut r = ProtoReader::new(&resp);
        let mut major = 0;
        let mut minor = 0;
        let mut server = String::new();
        let mut name = String::new();
        let mut ka = 0;
        while let Some((f, wt)) = r.read_tag().unwrap() {
            match (f, wt) {
                (1, WIRE_VARINT) => major = r.read_u32().unwrap(),
                (2, WIRE_VARINT) => minor = r.read_u32().unwrap(),
                (3, WIRE_LEN) => server = r.read_str().unwrap(),
                (4, WIRE_LEN) => name = r.read_str().unwrap(),
                (5, WIRE_VARINT) => ka = r.read_u32().unwrap(),
                (_, wt) => r.skip_field(wt).unwrap(),
            }
        }
        assert_eq!((major, minor), (API_VERSION_MAJOR, API_VERSION_MINOR));
        assert_eq!(server, "0.1.0-cf.15");
        assert_eq!(name, "kitchen-invoke");
        assert_eq!(ka, 30);

        let info = encode_device_info_response(&DeviceInfoFields {
            name: "kitchen-invoke",
            mac_upper: "AA:BB:CC:DD:EE:FF",
            version: "0.1.0-cf.15",
            friendly_name: "Kitchen Invoke",
            voice_assistant_feature_flags: VOICE_ASSISTANT_FEATURES,
        });
        let mut ir = ProtoReader::new(&info);
        let mut mac = String::new();
        let mut flags = 0;
        let mut enc_supported = false;
        let mut enc_prov = true;
        while let Some((f, wt)) = ir.read_tag().unwrap() {
            match (f, wt) {
                (3, WIRE_LEN) => mac = ir.read_str().unwrap(),
                (17, WIRE_VARINT) => flags = ir.read_u32().unwrap(),
                (19, WIRE_VARINT) => enc_supported = ir.read_bool().unwrap(),
                (26, WIRE_VARINT) => enc_prov = ir.read_bool().unwrap(),
                (_, wt) => ir.skip_field(wt).unwrap(),
            }
        }
        assert_eq!(mac, "AA:BB:CC:DD:EE:FF");
        assert_eq!(flags, VOICE_ASSISTANT_FEATURES);
        assert!(enc_supported);
        assert!(enc_prov); // proto3 default false is omitted on wire

        let caps = encode_device_capabilities_response(VOICE_ASSISTANT_FEATURES);
        let mut cr = ProtoReader::new(&caps);
        let (cf, cwt) = cr.read_tag().unwrap().unwrap();
        assert_eq!((cf, cwt), (2, WIRE_LEN));
        let mut sub = ProtoReader::new(cr.read_bytes().unwrap());
        let (sf, swt) = sub.read_tag().unwrap().unwrap();
        assert_eq!((sf, swt), (1, WIRE_VARINT));
        assert_eq!(sub.read_u32().unwrap(), VOICE_ASSISTANT_FEATURES);
    }

    #[test]
    fn voice_and_media_player_messages_round_trip() {
        // SubscribeVoiceAssistantRequest
        let mut sub_w = ProtoWriter::new();
        sub_w.write_bool(1, true);
        sub_w.write_u32(2, VA_SUBSCRIBE_API_AUDIO);
        let sub = SubscribeVoiceAssistantRequest::decode(&sub_w.finish()).unwrap();
        assert!(sub.subscribe);
        assert_eq!(sub.flags, VA_SUBSCRIBE_API_AUDIO);

        // VoiceAssistantRequest
        let va_req = encode_voice_assistant_request(
            true,
            "conv-1",
            VA_REQUEST_USE_WAKE_WORD | VA_REQUEST_USE_VAD,
        );
        let mut vr = ProtoReader::new(&va_req);
        let mut saw_vol_mult = 0.0f32;
        while let Some((f, wt)) = vr.read_tag().unwrap() {
            if (f, wt) == (4, WIRE_LEN) {
                let mut ar = ProtoReader::new(vr.read_bytes().unwrap());
                while let Some((af, awt)) = ar.read_tag().unwrap() {
                    if (af, awt) == (3, WIRE_I32) {
                        saw_vol_mult = ar.read_f32().unwrap();
                    } else {
                        ar.skip_field(awt).unwrap();
                    }
                }
            } else {
                vr.skip_field(wt).unwrap();
            }
        }
        assert!((saw_vol_mult - 1.0).abs() < f32::EPSILON);

        // VoiceAssistantEventResponse with INTENT_END / continue_conversation
        let mut kv = ProtoWriter::new();
        kv.write_str(1, "continue_conversation");
        kv.write_str(2, "1");
        let mut ev_w = ProtoWriter::new();
        ev_w.write_u32(1, 6); // INTENT_END
        ev_w.write_submessage(2, kv);
        let ev = VoiceAssistantEventResponse::decode(&ev_w.finish()).unwrap();
        assert_eq!(ev.event_type, VoiceAssistantEvent::IntentEnd);
        assert_eq!(ev.get("continue_conversation"), Some("1"));

        // VoiceAssistantTimerEventResponse
        let mut tw = ProtoWriter::new();
        tw.write_u32(1, 3); // FINISHED
        tw.write_str(2, "t1");
        tw.write_str(3, "pasta");
        tw.write_u32(4, 600);
        tw.write_u32(5, 0);
        tw.write_bool(6, false);
        let timer = VoiceAssistantTimerEventResponse::decode(&tw.finish()).unwrap();
        assert_eq!(timer.event_type, VoiceAssistantTimerEvent::Finished);
        assert_eq!(timer.timer_id, "t1");
        assert_eq!(timer.name, "pasta");
        assert_eq!(timer.total_seconds, 600);

        // VoiceAssistantAnnounceRequest
        let mut aw = ProtoWriter::new();
        aw.write_str(1, "http://ha:8123/a.wav");
        aw.write_str(2, "Dinner ready");
        aw.write_str(3, "http://ha:8123/chime.wav");
        aw.write_bool(4, true);
        let ann = VoiceAssistantAnnounceRequest::decode(&aw.finish()).unwrap();
        assert_eq!(ann.media_id, "http://ha:8123/a.wav");
        assert_eq!(ann.text, "Dinner ready");
        assert_eq!(ann.preannounce_media_id, "http://ha:8123/chime.wav");
        assert!(ann.start_conversation);

        // MediaPlayerCommandRequest
        let mut mw = ProtoWriter::new();
        mw.write_fixed32(1, MEDIA_PLAYER_KEY);
        mw.write_bool(2, true);
        mw.write_u32(3, 2); // STOP
        mw.write_bool(4, true);
        mw.write_f32(5, 0.75);
        mw.write_bool(6, true);
        mw.write_str(7, "http://ha:8123/tts.wav");
        mw.write_bool(8, true);
        mw.write_bool(9, true);
        let cmd = MediaPlayerCommandRequest::decode(&mw.finish()).unwrap();
        assert_eq!(cmd.key, MEDIA_PLAYER_KEY);
        assert_eq!(
            MediaPlayerCommand::from(cmd.command),
            MediaPlayerCommand::Stop
        );
        assert!((cmd.volume - 0.75).abs() < f32::EPSILON);
        assert_eq!(cmd.media_url, "http://ha:8123/tts.wav");
        assert!(cmd.announcement);

        // MediaPlayer entity listing + state
        let ent = encode_list_entities_media_player(MEDIA_PLAYER_KEY, 48_000);
        let mut er = ProtoReader::new(&ent);
        let mut formats = 0;
        let mut key = 0;
        let mut has_name = false;
        while let Some((f, wt)) = er.read_tag().unwrap() {
            match (f, wt) {
                (2, WIRE_I32) => key = er.read_fixed32().unwrap(),
                (3, _) => has_name = true,
                (9, WIRE_LEN) => {
                    er.read_bytes().unwrap();
                    formats += 1;
                }
                (_, wt) => er.skip_field(wt).unwrap(),
            }
        }
        assert_eq!(key, MEDIA_PLAYER_KEY);
        assert!(!has_name);
        assert_eq!(formats, 2);

        let st =
            encode_media_player_state(MEDIA_PLAYER_KEY, MediaPlayerState::Announcing, 0.5, true);
        let mut sr = ProtoReader::new(&st);
        let mut st_val = 0;
        let mut muted = false;
        while let Some((f, wt)) = sr.read_tag().unwrap() {
            match (f, wt) {
                (2, WIRE_VARINT) => st_val = sr.read_u32().unwrap(),
                (4, WIRE_VARINT) => muted = sr.read_bool().unwrap(),
                (_, wt) => sr.skip_field(wt).unwrap(),
            }
        }
        assert_eq!(st_val, 4);
        assert!(muted);

        // Misc encoders exercised cleanly
        let fin = encode_voice_assistant_announce_finished(true);
        assert_eq!(fin, [0x08, 0x01]);
        let audio = encode_voice_assistant_audio(&[1, 2, 3, 4], true);
        assert!(!audio.is_empty());
        assert!(encode_empty_voice_assistant_configuration_response().is_empty());
        let resp_msg = VoiceAssistantResponse::decode(&[0x08, 0x00, 0x10, 0x01]).unwrap();
        assert_eq!(resp_msg.port, 0);
        assert!(resp_msg.error);
        assert_eq!(
            VoiceAssistantEvent::from(98),
            VoiceAssistantEvent::TtsStreamStart
        );
        assert_eq!(
            VoiceAssistantEvent::from(99),
            VoiceAssistantEvent::TtsStreamEnd
        );
        assert_eq!(
            VoiceAssistantEvent::from(100),
            VoiceAssistantEvent::IntentProgress
        );
    }

    #[test]
    fn malformed_inputs_return_errors() {
        // Truncated varint
        let mut r = ProtoReader::new(&[0x80, 0x80]);
        assert!(r.read_varint().is_err());

        // Overlong varint (>10 bytes)
        let mut r = ProtoReader::new(&[0x80; 11]);
        assert!(r.read_varint().is_err());

        // Truncated length-delimited payload
        let mut r = ProtoReader::new(&[0x0A, 0x10, 0x41]);
        let (f, wt) = r.read_tag().unwrap().unwrap();
        assert_eq!((f, wt), (1, WIRE_LEN));
        assert!(r.read_bytes().is_err());

        // Invalid field number 0
        let mut r = ProtoReader::new(&[0x00]);
        assert!(r.read_tag().is_err());

        // Unsupported wire type
        let mut r = ProtoReader::new(&[0x0B]); // field 1, wire type 3
        let (_, wt) = r.read_tag().unwrap().unwrap();
        assert!(r.skip_field(wt).is_err());

        // Truncated fixed32
        let mut r = ProtoReader::new(&[0x01, 0x02]);
        assert!(r.read_fixed32().is_err());

        // UTF-8 safe truncation
        assert_eq!(truncate_utf8("héllo", 2), "h");
        assert_eq!(truncate_utf8("hello", 10), "hello");

        // All message constants referenced
        let ids = [
            MSG_HELLO_REQUEST,
            MSG_HELLO_RESPONSE,
            MSG_DISCONNECT_REQUEST,
            MSG_DISCONNECT_RESPONSE,
            MSG_PING_REQUEST,
            MSG_PING_RESPONSE,
            MSG_DEVICE_INFO_REQUEST,
            MSG_DEVICE_INFO_RESPONSE,
            MSG_LIST_ENTITIES_REQUEST,
            MSG_LIST_ENTITIES_DONE_RESPONSE,
            MSG_SUBSCRIBE_STATES_REQUEST,
            MSG_SUBSCRIBE_LOGS_REQUEST,
            MSG_SUBSCRIBE_HA_SERVICES_REQUEST,
            MSG_SUBSCRIBE_HA_STATES_REQUEST,
            MSG_LIST_ENTITIES_MEDIA_PLAYER_RESPONSE,
            MSG_MEDIA_PLAYER_STATE_RESPONSE,
            MSG_MEDIA_PLAYER_COMMAND_REQUEST,
            MSG_SUBSCRIBE_VOICE_ASSISTANT_REQUEST,
            MSG_VOICE_ASSISTANT_REQUEST,
            MSG_VOICE_ASSISTANT_RESPONSE,
            MSG_VOICE_ASSISTANT_EVENT_RESPONSE,
            MSG_VOICE_ASSISTANT_AUDIO,
            MSG_VOICE_ASSISTANT_TIMER_EVENT_RESPONSE,
            MSG_VOICE_ASSISTANT_ANNOUNCE_REQUEST,
            MSG_VOICE_ASSISTANT_ANNOUNCE_FINISHED,
            MSG_VOICE_ASSISTANT_CONFIGURATION_REQUEST,
            MSG_VOICE_ASSISTANT_CONFIGURATION_RESPONSE,
            MSG_VOICE_ASSISTANT_SET_CONFIGURATION,
            MSG_DEVICE_CAPABILITIES_REQUEST,
            MSG_DEVICE_CAPABILITIES_RESPONSE,
        ];
        assert_eq!(ids.len(), 30);
    }
}
