//! Spotify Connect through Spotify's own headless player, Soloist.
//!
//! Soloist signs in, talks to the Spotify apps and decodes the music. Encore gives it a place to
//! run and everything around it:
//!
//! ```text
//! Spotify app ──Wi-Fi──► Soloist, locked into a folder in RAM (room, keeper)
//!      ▲                    │ sound                      ▲ commands and events (api, playback)
//!      │ finds the          ▼                            │
//!      │ speaker     encore-pulse ──► audio, deck      life ──► screen
//!      └── network            the socket ◄──┘              │        │
//!                             (crate::plugin) ◄────────────┴────────┘
//! ```
//!
//! Encore may not pass Soloist on. Each speaker downloads it from Spotify (`download`, `archive`)
//! once its owner has agreed and entered a key of their own (`login`). It lives in RAM only, so
//! it is fetched again after every restart, which also keeps it current.
//!
//! What Spotify asks of everything built with Soloist, and where it is taken care of:
//!
//! - Never mixed with other sound, never controlled by voice, always with its logo: [`CARD`].
//! - Never changed or passed on: `room` and `download`.
//! - What someone listens to isn't stored: nothing here logs a title, and `system::redact` cleans
//!   what Soloist itself writes.
//! - Controls only where Spotify allows them: `Can` in `playback`.

pub mod api;
pub mod archive;
#[cfg(target_os = "linux")]
pub mod audio;
pub mod deck;
#[cfg(target_os = "linux")]
pub mod download;
#[cfg(target_os = "linux")]
pub mod keeper;
#[cfg(target_os = "linux")]
mod life;
pub mod login;
pub mod playback;
#[cfg(target_os = "linux")]
pub mod room;
pub mod screen;
pub mod system;

#[cfg(target_os = "linux")]
pub use life::{Links, Spotify};

use crate::group::election::Zone;
use crate::plugin::card::{Card, Field, Kind, Power};
use crate::plugin::turns::Manners;
use encore_common::config::EncoreConfigFile;
use login::Key;
use tokio::sync::oneshot;

/// The saved login, next to where librespot kept its own.
pub const FOLDER: &str = "/lsync/encore/spotify";

pub static CARD: Card = Card {
    id: "spotify",
    name: "Spotify",
    about: "Choose this speaker in the Spotify app, where you also set the sound quality. You need Spotify Premium.",
    has_logo: true,
    has_page: true,
        manners: Manners::NeverMixed,

    never_spoken: true,
    shared_in_group: true,
    power: Power {
        get: |c| c.spotify.enabled,
        set: |c, on| c.spotify.enabled = on,
        at_once: true,
    },
    fields: &[Field {
        key: "loudness",
        name: "Even out loudness",
        hint: "Quiet and loud songs sound about the same. A change waits until the music stops.",
        kind: Kind::Choice {
            options: &[
                ("auto", "Automatic"),
                ("off", "Off"),
                ("quiet", "Quiet"),
                ("normal", "Normal"),
                ("loud", "Loud"),
            ],
            get: |c| c.spotify.loudness(),
            set: |c, value| c.spotify.loudness = value.into(),
        },
    }],
};

/// What Soloist is started with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// What the speaker is called in the Spotify app.
    pub name: String,
    pub loudness: &'static str,
}

impl Settings {
    pub fn from(config: &EncoreConfigFile) -> Settings {
        Settings {
            name: presentable(&config.device.name),
            loudness: config.spotify.loudness(),
        }
    }

    /// The same for a speaker that shows up like this.
    pub fn in_zone(mut self, zone: &Zone) -> Settings {
        if let Zone::Group(name) = zone {
            self.name = presentable(name);
        }
        self
    }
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

/// What only Spotify's own page can ask for.
pub enum SetupRequest {
    /// Set Spotify up, or replace the key.
    UseKey(Key, oneshot::Sender<Result<(), String>>),
    /// Remove Spotify from this speaker: the program, the key and the login.
    Forget(oneshot::Sender<Result<(), String>>),
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_group_shows_up_under_its_own_name() {
        let mut config = EncoreConfigFile::default();
        config.device.name = "Kitchen".into();
        let name = |zone| Settings::from(&config).in_zone(&zone).name;
        assert_eq!(name(Zone::Alone), "Kitchen");
        assert_eq!(name(Zone::Group("Downstairs".into())), "Downstairs");
        assert_eq!(name(Zone::Hidden), "Kitchen");
    }

    #[test]
    fn the_card_is_in_order() {
        crate::plugin::card::check(&CARD);
    }
}
