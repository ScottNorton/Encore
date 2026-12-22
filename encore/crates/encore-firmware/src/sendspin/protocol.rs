//! Sendspin RC1 wire message definitions, binary framing, and activation rules.
//!
//! Follows the normative Sendspin specification (`Sendspin/spec` RC1):
//! - Envelope: `{"type": "...", "payload": { ... }}`
//! - Forward-compatible JSON parsing: unrecognized message types and fields are ignored
//!   after activation.
//! - Binary message type 4: `[4][timestamp: i64 BE][send_ahead: u32 BE][audio payload]`.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Core Sendspin protocol version (exact match).
pub const PROTOCOL_VERSION: u32 = 1;

/// Noise cipher suite identifier selected by the client.
pub const CIPHER_SUITE_CHACHA: &str = "25519_ChaChaPoly_SHA256";

/// Binary message type constants (first byte of decrypted Noise transport payload).
pub const BIN_TYPE_JSON: u8 = 0;
pub const BIN_TYPE_FRAGMENT: u8 = 1;
pub const BIN_TYPE_AUDIO: u8 = 4;

/// Size of the fixed header on a binary audio chunk (1B type + 8B ts + 4B send_ahead).
pub const AUDIO_CHUNK_HEADER_LEN: usize = 13;

/// Role identifiers advertised by Encore.
pub const ROLE_PLAYER_V1: &str = "player@v1";
pub const ROLE_CONTROLLER_V1: &str = "controller@v1";
pub const ROLE_METADATA_V1: &str = "metadata@v1";
pub const ROLE_ARTWORK_V1: &str = "artwork@v1";

/// Outgoing JSON messages sent by the Sendspin client.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", content = "payload")]
pub enum OutgoingMessage {
    #[serde(rename = "client/init")]
    ClientInit(ClientInit),
    #[serde(rename = "noise/handshake")]
    NoiseHandshake(NoiseHandshake),
    #[serde(rename = "client/hello")]
    ClientHello(ClientHello),
    #[serde(rename = "client/time")]
    ClientTime(ClientTime),
    #[serde(rename = "client/state")]
    ClientState(ClientState),
    #[serde(rename = "client/command")]
    ClientCommand(ClientCommand),
    #[serde(rename = "client/goodbye")]
    ClientGoodbye(ClientGoodbye),
    #[serde(rename = "pair/abort")]
    PairAbort(PairAbort),
}

/// Decoded incoming JSON messages from the Sendspin server.
#[derive(Debug, Clone)]
pub enum IncomingMessage {
    ServerInit(ServerInit),
    ServerError(ServerError),
    NoiseHandshake(NoiseHandshake),
    ServerHello(ServerHello),
    ServerActivate(ServerActivate),
    ServerTime(ServerTime),
    ServerState(ServerState),
    ServerCommand(ServerCommand),
    StreamStart(StreamStart),
    StreamClear(StreamClear),
    StreamEnd(StreamEnd),
    GroupUpdate(GroupUpdate),
    ServerUnpair,
    /// Unrecognized message type with a valid `{type: string, payload: object}` envelope.
    /// Per spec §8, clients MUST ignore unrecognized JSON message types after activation.
    Unknown(String),
}

/// Parse an incoming Sendspin JSON envelope with forward compatibility for unknown types.
///
/// Validates that the root is a JSON object with a `type` string and `payload` object
/// (spec §8.1), returning an error on malformed envelopes.
pub fn parse_incoming_json(bytes: &[u8]) -> Result<IncomingMessage> {
    let root: Value = serde_json::from_slice(bytes)?;
    let obj = root
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Sendspin JSON message is not an object"))?;
    let msg_type = obj
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("Sendspin JSON message missing string 'type'"))?;
    let payload = obj
        .get("payload")
        .filter(|v| v.is_object())
        .ok_or_else(|| anyhow::anyhow!("Sendspin JSON message missing object 'payload'"))?
        .clone();

    let parsed = match msg_type {
        "server/init" => IncomingMessage::ServerInit(serde_json::from_value(payload)?),
        "server/error" => IncomingMessage::ServerError(serde_json::from_value(payload)?),
        "noise/handshake" => IncomingMessage::NoiseHandshake(serde_json::from_value(payload)?),
        "server/hello" => IncomingMessage::ServerHello(serde_json::from_value(payload)?),
        "server/activate" => IncomingMessage::ServerActivate(serde_json::from_value(payload)?),
        "server/time" => IncomingMessage::ServerTime(serde_json::from_value(payload)?),
        "server/state" => IncomingMessage::ServerState(serde_json::from_value(payload)?),
        "server/command" => IncomingMessage::ServerCommand(serde_json::from_value(payload)?),
        "stream/start" => IncomingMessage::StreamStart(serde_json::from_value(payload)?),
        "stream/clear" => IncomingMessage::StreamClear(serde_json::from_value(payload)?),
        "stream/end" => IncomingMessage::StreamEnd(serde_json::from_value(payload)?),
        "group/update" => IncomingMessage::GroupUpdate(serde_json::from_value(payload)?),
        "server/unpair" => IncomingMessage::ServerUnpair,
        other => IncomingMessage::Unknown(other.to_string()),
    };
    Ok(parsed)
}

// ---------------------------------------------------------------------------
// Handshake Messages
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientInit {
    pub client_id: String,
    pub version: u32,
    pub suite: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerInit {
    pub server_id: String,
    pub version: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerError {
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoiseHandshake {
    pub data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerHello {
    pub name: String,
    #[serde(default)]
    pub languages: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientHello {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_info: Option<DeviceInfo>,
    pub supported_roles: Vec<String>,
    #[serde(rename = "player@v1_support", skip_serializing_if = "Option::is_none")]
    pub player_v1_support: Option<PlayerV1Support>,
    pub supported_pair_methods: SupportedPairMethods,
    pub unpaired_access: UnpairedAccess,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub software_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mac_address: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayerV1Support {
    pub supported_formats: Vec<AudioFormatSpec>,
    pub buffer_capacity: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioFormatSpec {
    pub codec: String,
    pub channels: u8,
    pub sample_rate: u32,
    pub bit_depth: u8,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SupportedPairMethods {
    pub pairing_psk: PairMethodDescriptor,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PairMethodDescriptor {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnpairedAccess {
    pub enabled: bool,
}

// ---------------------------------------------------------------------------
// Activation & Admission (Spec §10.7)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Playback,
    Pairing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingParams {
    pub method: String,
    #[serde(default)]
    pub format: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerActivate {
    #[serde(default)]
    pub activities: Vec<Activity>,
    #[serde(default)]
    pub active_roles: Option<Vec<String>>,
    #[serde(default)]
    pub pairing: Option<PairingParams>,
}

/// PSK category matched during the Noise handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum PskCategory {
    #[serde(rename = "lt")]
    LongTerm,
    #[serde(rename = "pr")]
    Pairing,
    #[serde(rename = "sn")]
    Sentinel,
}

/// Admitted activation state after merging omitted `active_roles`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedActivation {
    pub activities: Vec<Activity>,
    pub active_roles: Vec<String>,
}

/// Why a `server/activate` message was rejected per spec §10.7.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationReject {
    /// Close the connection with `client/goodbye`.
    Goodbye(GoodbyeReason),
    /// Reply with `pair/abort` (`method_not_supported`) and leave the connection open.
    PairAbortUnsupported,
}

/// Validate and apply a `server/activate` message against the matched PSK and
/// `unpaired_access` setting (Sendspin spec §10.7).
pub fn admit_activation(
    persisted_roles: Option<&[String]>,
    activation: ServerActivate,
    psk: PskCategory,
    unpaired_access: bool,
) -> std::result::Result<AdmittedActivation, ActivationReject> {
    let explicit_roles = activation.active_roles.is_some();
    let candidate_roles = activation
        .active_roles
        .or_else(|| persisted_roles.map(<[String]>::to_vec))
        .unwrap_or_default();

    let allowed = |activities: &[Activity], allow_unpaired: bool| match psk {
        PskCategory::LongTerm => !activities.contains(&Activity::Pairing),
        PskCategory::Pairing | PskCategory::Sentinel => {
            allow_unpaired || !activities.contains(&Activity::Playback)
        }
    };

    let playback_capable = |activities: &[Activity], allow_unpaired: bool| {
        let mut with_playback = activities.to_vec();
        if !with_playback.contains(&Activity::Playback) {
            with_playback.push(Activity::Playback);
        }
        allowed(&with_playback, allow_unpaired)
    };

    // Spec §10.7: if a later activation omits active_roles and the connection is no
    // longer playback-capable, persisted roles are treated as empty rather than rejected.
    let active_roles =
        if !explicit_roles && !playback_capable(&activation.activities, unpaired_access) {
            Vec::new()
        } else {
            candidate_roles
        };

    let is_admissible = |allow_unpaired: bool| {
        allowed(&activation.activities, allow_unpaired)
            && (active_roles.is_empty() || playback_capable(&activation.activities, allow_unpaired))
    };

    if !is_admissible(unpaired_access) {
        let unpaired_session = psk != PskCategory::LongTerm;
        if unpaired_session && !unpaired_access && is_admissible(true) {
            return Err(ActivationReject::Goodbye(GoodbyeReason::PairingRequired));
        }
        return Err(ActivationReject::Goodbye(GoodbyeReason::Unauthorized));
    }

    // Pairing is not implemented in V1: if the server requests pairing, reply
    // with pair/abort(method_not_supported) and keep the connection open (§10.7).
    if activation.activities.contains(&Activity::Pairing) {
        return Err(ActivationReject::PairAbortUnsupported);
    }

    Ok(AdmittedActivation {
        activities: activation.activities,
        active_roles,
    })
}

/// Compare the priority rank of two activity sets per spec §6.1.1:
/// `playback` (2) > `pairing` (1) > empty (0).
pub fn activity_rank(activities: &[Activity]) -> u8 {
    if activities.contains(&Activity::Playback) {
        2
    } else if activities.contains(&Activity::Pairing) {
        1
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Clock Sync Messages
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientTime {
    pub client_transmitted: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerTime {
    pub client_transmitted: i64,
    pub server_received: i64,
    pub server_transmitted: i64,
}

// ---------------------------------------------------------------------------
// State & Command Messages
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientState {
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub player: Option<PlayerState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artwork: Option<ArtworkClientState>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtworkClientState {
    pub channels: Vec<ArtworkChannelConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtworkChannelConfig {
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ArtworkStreamConfig {
    #[serde(default)]
    pub channels: Vec<ArtworkChannelConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayerState {
    pub volume: u8,
    pub muted: bool,
    pub output_delay_ms: u32,
    pub required_lead_time_ms: u32,
    pub min_buffer_ms: u32,
    pub supported_commands: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerCommand {
    #[serde(default)]
    pub player: Option<PlayerCommand>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PlayerCommand {
    pub command: String,
    #[serde(default)]
    pub volume: Option<u8>,
    #[serde(default)]
    pub mute: Option<bool>,
    #[serde(default)]
    pub output_delay_ms: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClientCommand {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub controller: Option<ControllerCommand>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ControllerCommand {
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mute: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset_ms: Option<i64>,
}

impl ControllerCommand {
    pub fn simple(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            volume: None,
            mute: None,
            position_ms: None,
            offset_ms: None,
        }
    }

    pub fn seek(position_ms: u64) -> Self {
        Self {
            command: "seek".into(),
            volume: None,
            mute: None,
            position_ms: Some(position_ms),
            offset_ms: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerState {
    #[serde(default)]
    pub controller: Option<ControllerState>,
    #[serde(default)]
    pub metadata: Option<MetadataState>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ControllerState {
    #[serde(default)]
    pub supported_commands: Vec<String>,
    #[serde(default)]
    pub volume: u8,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub repeat: String,
    #[serde(default)]
    pub shuffle: bool,
    #[serde(default)]
    pub seek_max_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MetadataState {
    pub timestamp: i64,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub album_artist: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub year: Option<u32>,
    #[serde(default)]
    pub track: Option<u32>,
    #[serde(default)]
    pub progress: Option<TrackProgress>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TrackProgress {
    pub track_progress: i64,
    pub track_duration: i64,
    pub playback_speed: i32,
}

// ---------------------------------------------------------------------------
// Stream & Group Lifecycle Messages
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct StreamStart {
    pub server_transmitted: i64,
    #[serde(default)]
    pub player: Option<PlayerStreamConfig>,
    #[serde(default)]
    pub artwork: Option<ArtworkStreamConfig>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PlayerStreamConfig {
    pub codec: String,
    pub sample_rate: u32,
    pub channels: u8,
    #[serde(default = "default_bit_depth")]
    pub bit_depth: u8,
    #[serde(default)]
    pub codec_header: Option<String>,
}

fn default_bit_depth() -> u8 {
    16
}

#[derive(Debug, Clone, Deserialize)]
pub struct StreamClear {
    pub server_transmitted: i64,
    #[serde(default)]
    pub from_timestamp: Option<i64>,
    #[serde(default)]
    pub roles: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StreamEnd {
    #[serde(default)]
    pub roles: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackState {
    Playing,
    Stopped,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GroupUpdate {
    pub playback_state: PlaybackState,
    pub group_id: String,
    pub group_name: String,
}

/// Validate a 43-character unpadded base64url identifier (spec §10.21).
pub fn is_valid_base64url_id(id: &str) -> bool {
    id.len() == 43
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GoodbyeReason {
    AnotherServer,
    Shutdown,
    Restart,
    UserRequest,
    Unauthorized,
    PairingRequired,
    ConcurrentAttempt,
    Unpaired,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClientGoodbye {
    pub reason: GoodbyeReason,
}

#[derive(Debug, Clone, Serialize)]
pub struct PairAbort {
    pub reason: String,
}

// ---------------------------------------------------------------------------
// Binary Audio Chunk Framing (Spec §12.6)
// ---------------------------------------------------------------------------

/// Parsed binary audio chunk (message type 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioChunk<'a> {
    /// Server clock timestamp in microseconds when the first sample should play.
    pub timestamp_us: i64,
    /// Server send-ahead lead in microseconds (0 or u32::MAX = saturated / unmeasured).
    pub send_ahead_us: u32,
    /// Encoded PCM bytes.
    pub payload: &'a [u8],
}

/// Parse a decrypted binary message of type 4 (`BIN_TYPE_AUDIO`).
pub fn parse_audio_chunk(buf: &[u8]) -> Result<AudioChunk<'_>> {
    if buf.len() < AUDIO_CHUNK_HEADER_LEN {
        bail!(
            "Sendspin audio chunk too short: {} bytes (minimum {})",
            buf.len(),
            AUDIO_CHUNK_HEADER_LEN
        );
    }
    if buf[0] != BIN_TYPE_AUDIO {
        bail!(
            "expected audio chunk type {}, got {}",
            BIN_TYPE_AUDIO,
            buf[0]
        );
    }
    let timestamp_us = i64::from_be_bytes(buf[1..9].try_into().unwrap());
    let send_ahead_us = u32::from_be_bytes(buf[9..13].try_into().unwrap());
    Ok(AudioChunk {
        timestamp_us,
        send_ahead_us,
        payload: &buf[AUDIO_CHUNK_HEADER_LEN..],
    })
}

/// Truncate a string cleanly to at most `max_bytes` UTF-8 bytes for spec limits.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_hello_serializes_spec_keys() {
        let msg = OutgoingMessage::ClientHello(ClientHello {
            name: "Invoke".into(),
            device_info: Some(DeviceInfo {
                product_name: Some("Harman Kardon Invoke".into()),
                manufacturer: Some("Encore".into()),
                software_version: Some("0.1.0".into()),
                mac_address: Some("aa:bb:cc:dd:ee:ff".into()),
            }),
            supported_roles: vec![ROLE_PLAYER_V1.into(), ROLE_CONTROLLER_V1.into()],
            player_v1_support: Some(PlayerV1Support {
                supported_formats: vec![AudioFormatSpec {
                    codec: "pcm".into(),
                    channels: 2,
                    sample_rate: 48000,
                    bit_depth: 24,
                }],
                buffer_capacity: 524_288,
            }),
            supported_pair_methods: SupportedPairMethods::default(),
            unpaired_access: UnpairedAccess { enabled: true },
        });

        let v: Value = serde_json::to_value(&msg).unwrap();
        assert_eq!(v["type"], "client/hello");
        assert_eq!(v["payload"]["name"], "Invoke");
        assert_eq!(
            v["payload"]["player@v1_support"]["buffer_capacity"],
            524_288
        );
        assert!(v["payload"]["supported_pair_methods"]["pairing_psk"].is_object());
        assert_eq!(v["payload"]["unpaired_access"]["enabled"], true);
    }

    #[test]
    fn parse_incoming_ignores_unknown_types_and_extra_fields() {
        let unknown = br#"{"type":"future/event","payload":{"foo":123}}"#;
        assert!(matches!(
            parse_incoming_json(unknown).unwrap(),
            IncomingMessage::Unknown(ref t) if t == "future/event"
        ));

        let hello = br#"{"type":"server/hello","payload":{"name":"MA","unknown_field":42}}"#;
        match parse_incoming_json(hello).unwrap() {
            IncomingMessage::ServerHello(h) => assert_eq!(h.name, "MA"),
            other => panic!("unexpected: {other:?}"),
        }

        // Malformed envelope must fail
        assert!(parse_incoming_json(br#"{"type":"server/hello","payload":123}"#).is_err());
        assert!(parse_incoming_json(br#"not json"#).is_err());
    }

    #[test]
    fn admit_activation_enforces_spec_rules() {
        let playback = ServerActivate {
            activities: vec![Activity::Playback],
            active_roles: Some(vec![ROLE_PLAYER_V1.into()]),
            pairing: None,
        };

        // Sentinel with unpaired_access=true succeeds
        let admitted = admit_activation(None, playback.clone(), PskCategory::Sentinel, true)
            .expect("unpaired playback allowed");
        assert_eq!(admitted.active_roles, vec![ROLE_PLAYER_V1]);

        // Sentinel with unpaired_access=false returns PairingRequired
        assert_eq!(
            admit_activation(None, playback, PskCategory::Sentinel, false),
            Err(ActivationReject::Goodbye(GoodbyeReason::PairingRequired))
        );

        // Omitted active_roles persists from earlier activation
        let persisted = vec![ROLE_PLAYER_V1.to_string()];
        let follow = ServerActivate {
            activities: vec![Activity::Playback],
            active_roles: None,
            pairing: None,
        };
        let admitted =
            admit_activation(Some(&persisted), follow, PskCategory::Sentinel, true).unwrap();
        assert_eq!(admitted.active_roles, persisted);

        // Pairing on LongTerm is Unauthorized
        let pair_req = ServerActivate {
            activities: vec![Activity::Pairing],
            active_roles: Some(vec![]),
            pairing: Some(PairingParams {
                method: "pairing_psk".into(),
                format: None,
            }),
        };
        assert_eq!(
            admit_activation(None, pair_req.clone(), PskCategory::LongTerm, true),
            Err(ActivationReject::Goodbye(GoodbyeReason::Unauthorized))
        );

        // Pairing on Sentinel returns PairAbortUnsupported (leaves connection open)
        assert_eq!(
            admit_activation(None, pair_req, PskCategory::Sentinel, true),
            Err(ActivationReject::PairAbortUnsupported)
        );
    }

    #[test]
    fn parse_audio_chunk_round_trips_and_rejects_short() {
        let mut frame = Vec::new();
        frame.push(BIN_TYPE_AUDIO);
        frame.extend_from_slice(&1_234_567_890i64.to_be_bytes());
        frame.extend_from_slice(&250_000u32.to_be_bytes());
        frame.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);

        let chunk = parse_audio_chunk(&frame).unwrap();
        assert_eq!(chunk.timestamp_us, 1_234_567_890);
        assert_eq!(chunk.send_ahead_us, 250_000);
        assert_eq!(chunk.payload, &[0x11, 0x22, 0x33, 0x44]);

        assert!(parse_audio_chunk(&frame[..12]).is_err());
    }

    #[test]
    fn base64url_id_validation() {
        assert!(is_valid_base64url_id(
            "GFsV9tLaSQm9HcFWpKsgYQOr7wFTvNUtkmFwuVz3zoo"
        ));
        assert!(!is_valid_base64url_id("short"));
        assert!(!is_valid_base64url_id(
            "GFsV9tLaSQm9HcFWpKsgYQOr7wFTvNUtkmFwuVz3zo="
        ));
    }
}
