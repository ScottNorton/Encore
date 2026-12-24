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

use crate::plugin::card::{Card, Field, Kind, Power};
use crate::plugin::turns::Manners;
use encore_common::config::EncoreConfigFile;
use login::Key;
use tokio::sync::{oneshot, watch};

/// The saved login, next to where librespot kept its own.
pub const FOLDER: &str = "/lsync/encore/spotify";

pub static CARD: Card = Card {
    id: "spotify",
    name: "Spotify",
    about: "Choose this speaker in the Spotify app, where you also set the sound quality. You need Spotify Premium.",
    has_logo: true,
    has_page: true,
    manners: Manners {
        never_mixed: true,
        from_phone: false,
    },
    never_spoken: true,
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

/// The settings that matter to Soloist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    name: String,
    /// Speakers that play together appear under one name,
    group: Option<String>,
    /// and only one of them does.
    pub hidden: bool,
    pub loudness: &'static str,
}

impl Settings {
    pub fn from(config: &EncoreConfigFile) -> Settings {
        Settings {
            name: presentable(&config.device.name),
            group: None,
            hidden: false,
            loudness: config.spotify.loudness(),
        }
    }

    /// What the speaker is called in the Spotify app.
    pub fn name(&self) -> &str {
        self.group.as_deref().unwrap_or(&self.name)
    }

    /// Whether Soloist has to start again to take these over.
    pub fn need_restart_from(&self, old: &Settings) -> bool {
        (self.name(), self.loudness) != (old.name(), old.loudness)
    }
}

/// Takes over what was saved.
pub fn publish_settings(to: &watch::Sender<Settings>, config: &EncoreConfigFile) {
    publish(to, |now| {
        *now = Settings {
            group: now.group.take(),
            hidden: now.hidden,
            ..Settings::from(config)
        }
    });
}

/// Takes over what the group has decided: whether this speaker shows up in the Spotify app, and
/// under which name.
pub fn publish_group(to: &watch::Sender<Settings>, visible: bool, name: &str) {
    publish(to, |now| {
        now.hidden = !visible;
        if visible {
            now.group = Some(presentable(name)).filter(|n| *n != now.name);
        }
    });
}

fn publish(to: &watch::Sender<Settings>, change: impl FnOnce(&mut Settings)) {
    to.send_if_modified(|now| {
        let old = now.clone();
        change(now);
        *now != old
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
    fn settings_are_only_passed_on_when_they_change() {
        let mut config = EncoreConfigFile::default();
        let (tx, mut rx) = watch::channel(Settings::from(&config));
        config.audio.volume_ring_step = 3;
        publish_settings(&tx, &config);
        assert!(!rx.has_changed().unwrap());
        config.spotify.loudness = "quiet".into();
        publish_settings(&tx, &config);
        assert_eq!(rx.borrow_and_update().loudness, "quiet");

        publish_group(&tx, true, "Encore");
        assert!(!rx.has_changed().unwrap(), "that is its own name");
        publish_group(&tx, true, "Downstairs");
        assert_eq!(rx.borrow_and_update().name(), "Downstairs");
        config.device.name = "Kitchen".into();
        publish_settings(&tx, &config);
        let name = rx.borrow_and_update().name().to_string();
        assert_eq!(name, "Downstairs", "still in the group");
        publish_group(&tx, true, "Kitchen");
        assert_eq!(rx.borrow_and_update().name(), "Kitchen");
    }

    #[test]
    fn hiding_in_the_group_does_not_interrupt_anything() {
        let config = EncoreConfigFile::default();
        let (tx, mut rx) = watch::channel(Settings::from(&config));
        let old = rx.borrow().clone();
        publish_group(&tx, false, "Downstairs");
        let new = rx.borrow_and_update().clone();
        assert!(new.hidden && !new.need_restart_from(&old));
        publish_group(&tx, true, "Downstairs");
        assert!(rx.borrow().need_restart_from(&old));
    }

    #[test]
    fn the_card_is_in_order() {
        crate::plugin::card::check(&CARD);
    }
}
