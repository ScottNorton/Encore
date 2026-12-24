//! Sendspin RC1 wire message definitions, binary framing, and activation rules.
//!
//! Follows the normative Sendspin specification (`Sendspin/spec` RC1):
//! - Envelope: `{"type": "...", "payload": { ... }}`
//! - Forward-compatible JSON parsing: unrecognized message types and fields are ignored
//!   after activation.
//! - Binary message type 4: `[4][timestamp: i64 BE][send_ahead: u32 BE][audio payload]`.

use anyhow::{anyhow, bail, ensure, Result};
use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize};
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
pub const ROLES: [&str; 4] = [
    ROLE_PLAYER_V1,
    ROLE_CONTROLLER_V1,
    ROLE_METADATA_V1,
    ROLE_ARTWORK_V1,
];

/// What a clock can say, in microseconds. No clock gets further within centuries, and nobody can
/// make a calculation overflow with this.
pub const LATEST_MOMENT: i64 = 1 << 53;

pub fn check_moment(at: i64) -> Result<i64> {
    ensure!((0..=LATEST_MOMENT).contains(&at), "{at} is no moment");
    Ok(at)
}

fn moment<'de, D: Deserializer<'de>>(from: D) -> Result<i64, D::Error> {
    check_moment(i64::deserialize(from)?).map_err(D::Error::custom)
}

fn optional_moment<'de, D: Deserializer<'de>>(from: D) -> Result<Option<i64>, D::Error> {
    moment(from).map(Some)
}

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
    #[serde(rename = "client/leave")]
    ClientLeave(ClientLeave),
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
/// Errors only say which kind of message it was, and nothing of what is in it: they end up in the
/// log, and that never says what somebody plays.
///
/// Validates that the root is a JSON object with a `type` string and `payload` object
/// (spec §8.1), returning an error on malformed envelopes.
pub fn parse_incoming_json(bytes: &[u8]) -> Result<IncomingMessage> {
    let Value::Object(mut obj) =
        serde_json::from_slice(bytes).map_err(|_| anyhow!("a message isn't JSON"))?
    else {
        bail!("Sendspin JSON message is not an object");
    };
    let Some(Value::String(msg_type)) = obj.remove("type") else {
        bail!("Sendspin JSON message missing string 'type'");
    };
    let Some(payload @ Value::Object(_)) = obj.remove("payload") else {
        bail!("Sendspin JSON message missing object 'payload'");
    };

    let parsed = match msg_type.as_str() {
        kind @ "server/init" => IncomingMessage::ServerInit(read(kind, payload)?),
        kind @ "server/error" => IncomingMessage::ServerError(read(kind, payload)?),
        kind @ "noise/handshake" => IncomingMessage::NoiseHandshake(read(kind, payload)?),
        kind @ "server/hello" => IncomingMessage::ServerHello(read(kind, payload)?),
        kind @ "server/activate" => IncomingMessage::ServerActivate(read(kind, payload)?),
        kind @ "server/time" => IncomingMessage::ServerTime(read(kind, payload)?),
        kind @ "server/state" => IncomingMessage::ServerState(read(kind, payload)?),
        kind @ "server/command" => IncomingMessage::ServerCommand(read(kind, payload)?),
        kind @ "stream/start" => IncomingMessage::StreamStart(read(kind, payload)?),
        kind @ "stream/clear" => IncomingMessage::StreamClear(read(kind, payload)?),
        kind @ "stream/end" => IncomingMessage::StreamEnd(read(kind, payload)?),
        kind @ "group/update" => IncomingMessage::GroupUpdate(read(kind, payload)?),
        "server/unpair" => IncomingMessage::ServerUnpair,
        other => IncomingMessage::Unknown(other.to_string()),
    };
    Ok(parsed)
}

fn read<T: serde::de::DeserializeOwned>(kind: &str, payload: Value) -> Result<T> {
    serde_json::from_value(payload).map_err(|_| anyhow!("its {kind} makes no sense"))
}

// ---------------------------------------------------------------------------
// Handshake Messages
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct ClientInit {
    pub client_id: String,
    pub version: u32,
    pub suite: &'static str,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerInit {
    pub server_id: String,
    pub version: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerError {
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoiseHandshake {
    pub data: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerHello {
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClientHello {
    pub name: String,
    pub device_info: DeviceInfo,
    pub supported_roles: &'static [&'static str],
    #[serde(rename = "player@v1_support")]
    pub player_v1_support: PlayerV1Support,
    pub supported_pair_methods: SupportedPairMethods,
    pub unpaired_access: UnpairedAccess,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceInfo {
    pub product_name: &'static str,
    pub manufacturer: &'static str,
    pub software_version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mac_address: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlayerV1Support {
    pub supported_formats: Vec<AudioFormat>,
    pub buffer_capacity: u32,
}

/// How sound comes, as offered to servers and as they announce it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFormat {
    pub codec: String,
    pub channels: u8,
    pub sample_rate: u32,
    pub bit_depth: u8,
}

/// Every client has to offer this one, and strict servers turn away those that don't. Pairing isn't
/// implemented yet though, so an attempt ends at once.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SupportedPairMethods {
    pub pairing_psk: PairMethodDescriptor,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PairMethodDescriptor {}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct UnpairedAccess {
    pub enabled: bool,
}

// ---------------------------------------------------------------------------
// Activation & Admission (Spec §10.7)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Playback,
    Pairing,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerActivate {
    #[serde(default)]
    pub activities: Vec<Activity>,
    #[serde(default)]
    pub active_roles: Option<Vec<String>>,
}

/// PSK category matched during the Noise handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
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

impl AdmittedActivation {
    pub fn has(&self, role: &str) -> bool {
        self.active_roles.iter().any(|r| r == role)
    }

    /// Whether the server may play sound here.
    pub fn may_play(&self) -> bool {
        self.activities.contains(&Activity::Playback) && self.has(ROLE_PLAYER_V1)
    }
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

    if !active_roles
        .iter()
        .all(|role| ROLES.contains(&role.as_str()))
    {
        return Err(ActivationReject::Goodbye(GoodbyeReason::Unauthorized));
    }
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

#[derive(Debug, Clone, Serialize)]
pub struct ClientTime {
    pub client_transmitted: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerTime {
    #[serde(deserialize_with = "moment")]
    pub client_transmitted: i64,
    #[serde(deserialize_with = "moment")]
    pub server_received: i64,
    #[serde(deserialize_with = "moment")]
    pub server_transmitted: i64,
}

// ---------------------------------------------------------------------------
// State & Command Messages
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct ClientState {
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub player: Option<PlayerState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artwork: Option<ArtworkClientState>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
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

#[derive(Debug, Clone, Serialize)]
pub struct PlayerState {
    pub volume: u8,
    pub muted: bool,
    pub output_delay_ms: u32,
    pub required_lead_time_ms: u32,
    pub min_buffer_ms: u32,
    pub supported_commands: &'static [&'static str],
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
    pub controller: ControllerCommand,
}

#[derive(Debug, Clone, Serialize)]
pub struct ControllerCommand {
    pub command: &'static str,
    /// Only for "seek".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_ms: Option<u64>,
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
    pub repeat: String,
    #[serde(default)]
    pub shuffle: bool,
    #[serde(default)]
    pub seek_max_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MetadataState {
    #[serde(deserialize_with = "moment")]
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
    #[serde(default)]
    pub player: Option<AudioFormat>,
    #[serde(default)]
    pub artwork: Option<ArtworkStreamConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StreamClear {
    #[serde(default, deserialize_with = "optional_moment")]
    pub from_timestamp: Option<i64>,
    #[serde(default)]
    pub roles: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StreamEnd {
    #[serde(default)]
    pub roles: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackState {
    Playing,
    Stopped,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GroupUpdate {
    pub playback_state: PlaybackState,
    pub group_id: String,
}

/// Validate a 43-character unpadded base64url identifier (spec §10.21).
pub fn is_valid_base64url_id(id: &str) -> bool {
    id.len() == 43
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GoodbyeReason {
    AnotherServer,
    Shutdown,
    Restart,
    Unauthorized,
    PairingRequired,
    ConcurrentAttempt,
}

/// Leaves the group, which goes on without this speaker (spec §10.13).
#[derive(Debug, Clone, Serialize)]
pub struct ClientLeave {}

#[derive(Debug, Clone, Serialize)]
pub struct ClientGoodbye {
    pub reason: GoodbyeReason,
}

#[derive(Debug, Clone, Serialize)]
pub struct PairAbort {
    /// How many attempts there have been since the last handshake.
    pub pairing_index: u32,
    pub reason: &'static str,
}

// ---------------------------------------------------------------------------
// Binary Audio Chunk Framing (Spec §12.6)
// ---------------------------------------------------------------------------

/// Parsed binary audio chunk (message type 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioChunk<'a> {
    /// Server clock timestamp in microseconds when the first sample should play.
    pub timestamp_us: i64,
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
    // The rest of the header says how early the server has sent it, which nobody needs here.
    let timestamp_us = check_moment(i64::from_be_bytes(buf[1..9].try_into().unwrap()))?;
    Ok(AudioChunk {
        timestamp_us,
        payload: &buf[AUDIO_CHUNK_HEADER_LEN..],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_hello_serializes_spec_keys() {
        let msg = OutgoingMessage::ClientHello(ClientHello {
            name: "Invoke".into(),
            device_info: DeviceInfo {
                product_name: "Harman Kardon Invoke",
                manufacturer: "Encore",
                software_version: "0.1.0",
                mac_address: Some("aa:bb:cc:dd:ee:ff".into()),
            },
            supported_roles: &ROLES,
            player_v1_support: PlayerV1Support {
                supported_formats: vec![AudioFormat {
                    codec: "pcm".into(),
                    channels: 2,
                    sample_rate: 48000,
                    bit_depth: 24,
                }],
                buffer_capacity: 524_288,
            },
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
        };
        let admitted =
            admit_activation(Some(&persisted), follow, PskCategory::Sentinel, true).unwrap();
        assert_eq!(admitted.active_roles, persisted);

        // A role that nobody has offered
        let other = ServerActivate {
            activities: vec![Activity::Playback],
            active_roles: Some(vec![ROLE_PLAYER_V1.into(), "visualizer@v1".into()]),
        };
        assert_eq!(
            admit_activation(None, other, PskCategory::Sentinel, true),
            Err(ActivationReject::Goodbye(GoodbyeReason::Unauthorized))
        );

        // Pairing on LongTerm is Unauthorized
        let pair_req = ServerActivate {
            activities: vec![Activity::Pairing],
            active_roles: Some(vec![]),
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
        assert_eq!(chunk.payload, &[0x11, 0x22, 0x33, 0x44]);

        assert!(parse_audio_chunk(&frame[..12]).is_err());
    }

    #[test]
    fn no_moment_can_make_a_calculation_overflow() {
        for at in [-1, LATEST_MOMENT + 1, i64::MAX, i64::MIN] {
            let mut frame = vec![BIN_TYPE_AUDIO];
            frame.extend(at.to_be_bytes());
            frame.extend([0; 8]);
            assert!(parse_audio_chunk(&frame).is_err());
            for message in [
                format!(r#"{{"type":"stream/clear","payload":{{"from_timestamp":{at}}}}}"#),
                format!(
                    r#"{{"type":"server/time","payload":{{"client_transmitted":1,
                    "server_received":{at},"server_transmitted":1}}}}"#
                ),
                format!(
                    r#"{{"type":"server/state","payload":{{"metadata":{{"timestamp":{at}}}}}}}"#
                ),
            ] {
                assert!(
                    parse_incoming_json(message.as_bytes()).is_err(),
                    "{message}"
                );
            }
        }
        let clear = r#"{"type":"stream/clear","payload":{"from_timestamp":5}}"#;
        assert!(matches!(
            parse_incoming_json(clear.as_bytes()).unwrap(),
            IncomingMessage::StreamClear(StreamClear {
                from_timestamp: Some(5),
                ..
            })
        ));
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
