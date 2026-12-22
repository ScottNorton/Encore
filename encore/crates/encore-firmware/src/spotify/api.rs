//! What Soloist says and understands on its WebSocket.
//!
//! See <https://developer.spotify.com/personal/documentation/soloist/reference/websocket-api>.
//! Soloist updates itself every few weeks, so anything missing or new is tolerated.

use encore_common::protocol::SpotifyAction;
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    AuthState {
        #[serde(default)]
        logged_in: bool,
        #[serde(default)]
        is_active: bool,
    },
    PlaybackState(Box<Snapshot>),
    TrackChanged {
        #[serde(default)]
        item: Entity,
    },
    PlaybackChanged {
        #[serde(default)]
        status: Status,
    },
    VolumeChanged {
        #[serde(default)]
        volume: f64,
    },
    DeviceChanged {
        #[serde(default)]
        is_active: bool,
    },
    OptionsChanged {
        #[serde(default)]
        options: Options,
    },
    PositionSync {
        #[serde(default)]
        position: Position,
    },
    Error {
        #[serde(default)]
        message: String,
    },
    /// The queue, contexts, confirmations, and whatever Spotify adds later.
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    pub status: Status,
    pub audio_quality: Quality,
    pub item: Entity,
    pub position: Position,
    pub is_active: bool,
    pub options: Options,
    pub available_actions: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Playing,
    Paused,
    Buffering,
    #[default]
    #[serde(other)]
    Idle,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Quality {
    pub tier: String,
    pub source_bit_depth: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Position {
    pub position_ms: f64,
    pub timestamp_ms: f64,
    pub speed: f64,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Options {
    pub shuffle: bool,
    pub repeat: String,
}

/// A track, episode, album, artist and so on.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Entity {
    pub uri: String,
    pub entity_type: String,
    pub decorations: Decorations,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Decorations {
    pub identity: Identity,
    pub visual_identity: Images,
    pub parent: Option<Box<Related>>,
    pub creators: Vec<Related>,
    pub playback: Playable,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Identity {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Images {
    pub cover: Vec<Image>,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Image {
    pub url: String,
    pub size: String,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Related {
    pub entity: Entity,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Playable {
    pub duration_ms: f64,
    pub content_ratings: Vec<String>,
}

pub fn parse(text: &str) -> Option<Event> {
    serde_json::from_str(text).ok()
}

fn command(name: &str) -> Value {
    json!({ "type": "command", "command": name })
}

fn with(name: &str, field: &str, value: impl Into<Value>) -> Value {
    let mut c = command(name);
    c[field] = value.into();
    c
}

pub fn get_state() -> Value {
    command("get_state")
}

pub fn set_volume(level: u8) -> Value {
    with("set_volume", "volume", level.min(100))
}

pub fn give_up_device() -> Value {
    command("deactivate")
}

/// The messages that carry out what someone pressed. The volume isn't among them: it belongs to
/// the speaker, not to Spotify.
pub fn commands(action: &SpotifyAction) -> Vec<Value> {
    let on = |name: &str, on: bool| with(name, "enabled", on);
    match action {
        // Without "activate" the Spotify app doesn't notice that this speaker plays.
        SpotifyAction::Play => vec![command("activate"), command("play")],
        SpotifyAction::Pause => vec![command("pause")],
        SpotifyAction::Next => vec![command("skip_next")],
        SpotifyAction::Previous => vec![command("skip_prev")],
        SpotifyAction::Seek { position_ms } => vec![with("seek", "position_ms", *position_ms)],
        SpotifyAction::Shuffle { enabled } => vec![on("set_shuffle", *enabled)],
        // Both kinds of repeat on is undefined, so one is always switched off first.
        SpotifyAction::Repeat { enabled } => vec![
            on("set_repeat_track", false),
            on("set_repeat_context", *enabled),
        ],
        SpotifyAction::RepeatTrack { enabled: true } => vec![
            on("set_repeat_context", false),
            on("set_repeat_track", true),
        ],
        SpotifyAction::RepeatTrack { enabled: false } => vec![on("set_repeat_track", false)],
        SpotifyAction::PlayPause | SpotifyAction::SetVolume { .. } => vec![],
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// The example from Spotify's reference, with the parts it leaves out filled in.
    pub const SNAPSHOT: &str = r#"{
        "type": "playback_state", "status": "playing",
        "audio_quality": { "tier": "lossless", "source_bit_depth": 24 },
        "item": { "uri": "spotify:track:2JRo0gjbX4GrCqBYdRohoo", "entity_type": "track",
            "decorations": {
                "identity": { "name": "My Song" },
                "visual_identity": { "cover": [
                    { "url": "https://i.scdn.co/image/small", "size": "small" },
                    { "url": "https://i.scdn.co/image/large", "size": "large" } ] },
                "parent": { "entity": { "uri": "spotify:album:4aawyAB9vmqN3uQ7FjRGTy",
                    "entity_type": "album", "decorations": { "identity": { "name": "Album Name" } } } },
                "creators": [
                    { "entity": { "uri": "spotify:artist:1", "entity_type": "artist",
                        "decorations": { "identity": { "name": "Artist One" } } } },
                    { "entity": { "decorations": { "identity": { "name": "Artist Two" } } } } ],
                "playback": { "duration_ms": 210000, "content_ratings": ["explicit"] } } },
        "context": { "uri": "spotify:playlist:x", "entity_type": "playlist", "decorations": {} },
        "position": { "position_ms": 45000, "timestamp_ms": 1747654321000, "speed": 1.0 },
        "volume": 65, "is_active": true,
        "options": { "shuffle": true, "repeat": "context", "playback_speed": 1.0, "modes": {} },
        "available_actions": { "pause": {}, "seek": {}, "seek_forward": { "step_ms": 15000 } } }"#;

    #[test]
    fn a_full_snapshot() {
        let Some(Event::PlaybackState(s)) = parse(SNAPSHOT) else {
            panic!("not understood");
        };
        assert_eq!((s.status, s.is_active), (Status::Playing, true));
        assert_eq!(s.audio_quality.source_bit_depth, Some(24));
        assert_eq!(s.item.decorations.identity.name, "My Song");
        assert_eq!(s.item.decorations.creators.len(), 2);
        assert_eq!(s.position.timestamp_ms, 1_747_654_321_000.0);
        assert!(s.available_actions.contains_key("seek_forward"));
    }

    #[test]
    fn small_events() {
        let is = |text, event| assert_eq!(parse(text), Some(event), "{text}");
        is(
            r#"{"type":"auth_state","logged_in":true,"is_active":false,"device_name":"x"}"#,
            Event::AuthState {
                logged_in: true,
                is_active: false,
            },
        );
        is(
            r#"{"type":"playback_changed","status":"buffering"}"#,
            Event::PlaybackChanged {
                status: Status::Buffering,
            },
        );
        is(
            r#"{"type":"volume_changed","volume":42}"#,
            Event::VolumeChanged { volume: 42.0 },
        );
        is(
            r#"{"type":"command_result","command":"pause"}"#,
            Event::Other,
        );
        is(r#"{"type":"something_new","x":[1]}"#, Event::Other);
    }

    #[test]
    fn missing_and_unknown_parts_are_no_problem() {
        let Some(Event::PlaybackState(s)) = parse(r#"{"type":"playback_state"}"#) else {
            panic!("not understood");
        };
        assert_eq!(s.status, Status::Idle);
        let odd = r#"{"type":"playback_state","status":"dreaming","audio_quality":{"tier":"unknown","source_bit_depth":null}}"#;
        assert!(matches!(parse(odd), Some(Event::PlaybackState(s)) if s.status == Status::Idle));
        for text in ["", "{", "[]", "{}", r#"{"type":5}"#] {
            assert_eq!(parse(text), None);
        }
    }

    #[test]
    fn actions_become_commands() {
        let sent = |a| {
            commands(&a)
                .iter()
                .map(|c| {
                    assert_eq!(c["type"], "command");
                    let extra = ["enabled", "position_ms"].iter().find_map(|k| c.get(*k));
                    let name = c["command"].as_str().unwrap();
                    extra.map_or(name.to_string(), |v| format!("{name} {v}"))
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(sent(SpotifyAction::Play), ["activate", "play"]);
        assert_eq!(
            sent(SpotifyAction::Seek {
                position_ms: 30_000
            }),
            ["seek 30000"]
        );
        assert_eq!(
            sent(SpotifyAction::Repeat { enabled: true }),
            ["set_repeat_track false", "set_repeat_context true"]
        );
        assert_eq!(
            sent(SpotifyAction::RepeatTrack { enabled: true }),
            ["set_repeat_context false", "set_repeat_track true"]
        );
        assert!(sent(SpotifyAction::SetVolume { level: 5 }).is_empty());
        assert_eq!(set_volume(200)["volume"], 100);
    }
}
