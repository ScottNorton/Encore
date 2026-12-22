//! Spotify Connect through Spotify's own headless player, Soloist.
//!
//! Soloist signs in, talks to the Spotify apps and decodes the music. Encore gives it a place to
//! run and everything around it:
//!
//! ```text
//! Spotify app ──Wi-Fi──► Soloist, locked into a folder in RAM (room, keeper)
//!      ▲                    │ sound                      ▲ commands and events (api, playback)
//!      │ finds the          ▼                            │
//!      │ speaker     encore-pulse ──► audio, deck      life
//!      └── network            Encore's mixer ◄──┘        ▼
//!                                             dashboard, ring, buttons, groups
//! ```
//!
//! Encore may not pass Soloist on. Each speaker downloads it from Spotify (`download`, `archive`)
//! once its owner has agreed and entered a key of their own (`login`). It lives in RAM only, so
//! it is fetched again after every restart, which also keeps it current.
//!
//! What Spotify asks of everything built with Soloist, and where it is taken care of:
//!
//! - Never mixed with other sound: `focus`, and `MixerSlot::set_exclusive`.
//! - Never changed or passed on: `room` and `download`.
//! - What someone listens to isn't stored: nothing here logs a title, and `system::redact` cleans
//!   what Soloist itself writes.
//! - Controls only where Spotify allows them: `SpotifyCan` in `playback`.

pub mod api;
pub mod archive;
#[cfg(target_os = "linux")]
pub mod audio;
pub mod deck;
#[cfg(target_os = "linux")]
pub mod download;
pub mod focus;
#[cfg(target_os = "linux")]
pub mod keeper;
#[cfg(target_os = "linux")]
mod life;
pub mod login;
pub mod playback;
#[cfg(target_os = "linux")]
pub mod room;
pub mod system;

#[cfg(target_os = "linux")]
pub use life::{Links, SpotifySubsystem};

use encore_common::config::EncoreConfigFile;
use encore_common::protocol::{ServerMsg, SpotifySetup, SpotifyStatus, TrackInfo};
use login::Key;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, oneshot, watch};

/// The saved login, next to where librespot kept its own.
pub const FOLDER: &str = "/lsync/encore/spotify";

/// The settings that matter to Soloist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    name: String,
    /// Speakers that play together appear under one name.
    group: Option<String>,
    pub loudness: &'static str,
}

impl Settings {
    pub fn from(config: &EncoreConfigFile) -> Settings {
        Settings {
            enabled: config.spotify.enabled,
            name: presentable(&config.device.name),
            group: None,
            loudness: config.spotify.loudness(),
        }
    }

    /// What the speaker is called in the Spotify app.
    pub fn name(&self) -> &str {
        self.group.as_deref().unwrap_or(&self.name)
    }
}

/// Every way of saving the settings has to call this, so that changes take effect at once.
pub fn publish_settings(to: &watch::Sender<Settings>, config: &EncoreConfigFile) {
    let mut new = Settings::from(config);
    to.send_if_modified(|old| {
        new.group = old.group.clone();
        let changed = *old != new;
        *old = new;
        changed
    });
}

/// The name of the group this speaker plays for, as decided by the group itself.
pub fn publish_group_name(to: &watch::Sender<Settings>, name: &str) {
    let name = presentable(name);
    to.send_if_modified(|now| {
        let name = Some(name).filter(|n| *n != now.name);
        let changed = now.group != name;
        now.group = name;
        changed
    });
}

/// A name that Soloist takes as a name, whatever someone typed in.
pub fn presentable(name: &str) -> String {
    let clean: String = name.chars().filter(|c| !c.is_control()).take(60).collect();
    // At the start of an argument, a dash would make it an option.
    let clean = clean.trim().trim_start_matches('-').trim();
    if clean.is_empty() {
        "Encore".to_string()
    } else {
        clean.to_string()
    }
}

/// What the dashboard can ask for apart from playing music.
pub enum SetupRequest {
    /// Set Spotify up, or replace the key.
    UseKey(Key, oneshot::Sender<Result<(), String>>),
    /// Remove Spotify from this speaker: the program, the key and the login.
    Forget(oneshot::Sender<Result<(), String>>),
    /// Try again after a problem.
    Retry,
}

/// What the dashboards show, also those that are opened later.
pub struct Screen {
    to: broadcast::Sender<String>,
    now: Mutex<Shown>,
}

#[derive(Default)]
struct Shown {
    setup: SpotifySetup,
    status: SpotifyStatus,
}

impl Screen {
    pub fn new(to: broadcast::Sender<String>) -> Arc<Screen> {
        Arc::new(Screen {
            to,
            now: Mutex::default(),
        })
    }

    /// Everything a dashboard needs to know when it connects.
    pub fn greeting(&self) -> Vec<String> {
        let now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        let all = [
            ServerMsg::SpotifySetup(now.setup.clone()),
            ServerMsg::SpotifyStatus(now.status.clone()),
        ];
        all.iter()
            .filter_map(|m| serde_json::to_string(m).ok())
            .collect()
    }

    fn send(&self, message: &ServerMsg) {
        if let Ok(json) = serde_json::to_string(message) {
            let _ = self.to.send(json); // nobody may be watching
        }
    }

    pub fn setup(&self, change: impl FnOnce(&mut SpotifySetup)) {
        let setup = {
            let mut now = self.now.lock().unwrap_or_else(|e| e.into_inner());
            change(&mut now.setup);
            now.setup.clone()
        };
        self.send(&ServerMsg::SpotifySetup(setup));
    }

    pub fn status(&self, status: SpotifyStatus) {
        let new_track = {
            let mut now = self.now.lock().unwrap_or_else(|e| e.into_inner());
            let same = same_track(&now.status.track, &status.track);
            now.status = status.clone();
            status.track.clone().filter(|_| !same)
        };
        if let Some(track) = new_track {
            self.send(&ServerMsg::TrackChanged(track));
        }
        self.send(&ServerMsg::SpotifyStatus(status));
    }
}

fn same_track(a: &Option<TrackInfo>, b: &Option<TrackInfo>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => (&a.uri, &a.title, &a.artist) == (&b.uri, &b.title, &b.artist),
        (None, None) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_common::protocol::SpotifyStage;

    #[test]
    fn names_are_names() {
        for (typed, name) in [
            ("Kitchen", "Kitchen"),
            ("  --pair ", "pair"),
            ("- - x", "- x"),
            ("Küche 🎵", "Küche 🎵"),
            ("a\nb\0c", "abc"),
            ("", "Encore"),
            (" -- ", "Encore"),
        ] {
            assert_eq!(presentable(typed), name, "{typed:?}");
        }
        assert_eq!(presentable(&"é".repeat(100)).chars().count(), 60);
    }

    #[test]
    fn settings_are_only_passed_on_when_they_change() {
        let mut config = EncoreConfigFile::default();
        let (tx, mut rx) = watch::channel(Settings::from(&config));
        config.audio.master_volume = 3;
        publish_settings(&tx, &config);
        assert!(!rx.has_changed().unwrap());
        config.spotify.loudness = "quiet".into();
        publish_settings(&tx, &config);
        assert_eq!(rx.borrow_and_update().loudness, "quiet");

        publish_group_name(&tx, "Encore");
        assert!(!rx.has_changed().unwrap(), "that is its own name");
        publish_group_name(&tx, "Downstairs");
        assert_eq!(rx.borrow_and_update().name(), "Downstairs");
        config.device.name = "Kitchen".into();
        publish_settings(&tx, &config);
        assert_eq!(
            rx.borrow_and_update().name(),
            "Downstairs",
            "still in the group"
        );
        publish_group_name(&tx, "Kitchen");
        assert_eq!(rx.borrow_and_update().name(), "Kitchen");
    }

    #[test]
    fn a_dashboard_opened_later_sees_the_same() {
        let (tx, mut rx) = broadcast::channel(16);
        let screen = Screen::new(tx);
        screen.setup(|s| s.stage = SpotifyStage::Ready);
        let track = TrackInfo {
            title: "T".into(),
            artist: String::new(),
            album: String::new(),
            duration_ms: 1,
            position_ms: 0,
            cover_url: String::new(),
            uri: "u".into(),
            is_explicit: false,
        };
        let playing = SpotifyStatus {
            is_playing: true,
            track: Some(track.clone()),
            ..Default::default()
        };
        screen.status(playing.clone());
        screen.status(playing.clone());
        // The artist is sometimes only known a moment later.
        let more = SpotifyStatus {
            track: Some(TrackInfo {
                artist: "A".into(),
                ..track
            }),
            ..playing
        };
        screen.status(more);
        let mut kinds = Vec::new();
        while let Ok(json) = rx.try_recv() {
            let v: serde_json::Value = serde_json::from_str(&json).unwrap();
            kinds.push(v["type"].as_str().unwrap().to_string());
        }
        assert_eq!(
            kinds,
            [
                "SpotifySetup",
                "TrackChanged",
                "SpotifyStatus",
                "SpotifyStatus",
                "TrackChanged",
                "SpotifyStatus"
            ]
        );
        let greeting = screen.greeting();
        assert!(greeting[0].contains("ready") && greeting[1].contains("\"A\""));
    }
}
