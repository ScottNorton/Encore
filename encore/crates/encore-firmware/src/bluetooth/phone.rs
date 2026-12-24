//! A phone or a computer as a service, like all others that play music here.

use super::avrcp::TrackMeta;
use super::A2dpCodec;
use crate::plugin::card::{Card, Field, Kind, Power};
use crate::plugin::lock;
use crate::plugin::turns::Manners;
use encore_common::service::{Can, Playing, Press, Prompt, Track};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub static CARD: Card = Card {
    id: "bluetooth",
    name: "Bluetooth",
    about: "Plays whatever your phone or computer plays.",
    has_logo: false,
    has_page: true,
    manners: Manners::Phone,

    never_spoken: false,
    shared_in_group: true,
    power: Power {
        get: |c| c.bluetooth.enabled,
        set: |c, on| c.bluetooth.enabled = on,
        at_once: false,
    },
    fields: &[Field {
        key: "mesh_enabled",
        name: "Appear as one with the group",
        hint: "Speakers that play together show up as a single Bluetooth device.",
        kind: Kind::Switch {
            get: |c| c.bluetooth.mesh_enabled,
            set: |c, on| c.bluetooth.mesh_enabled = on,
        },
    }],
};

/// When something other than silence came from the phone. Only one can be connected.
pub static SOUND: LastSound = LastSound(Mutex::new(None));

pub struct LastSound(Mutex<Option<Instant>>);

impl LastSound {
    /// Anything quieter is silence, a thousandth of the loudest sound.
    const QUIET: u32 = i32::MAX as u32 / 1_000;

    pub fn note(&self, samples: &[i32]) {
        if samples.iter().any(|s| s.unsigned_abs() > Self::QUIET) {
            *lock(&self.0) = Some(Instant::now());
        }
    }

    fn is_recent(&self) -> bool {
        lock(&self.0).is_some_and(|at| at.elapsed() < Duration::from_secs(1))
    }
}

/// Whether music comes from the phone. An open stream isn't enough: Android keeps it open for a few
/// seconds after a pause, and computers may never close it. But what the phone `says` isn't enough
/// either, because that is about its music player, and a game or a video may be heard as well.
pub fn plays(streams: bool, says: Option<bool>, sound: &LastSound) -> bool {
    streams && (says != Some(false) || sound.is_recent())
}

/// Whether it is music for sure, and not a notification or a game: the phone says that it plays, and
/// started to at about the same time as its sound. While it controls the music on another speaker,
/// it says so all along, and a notification still is one.
pub fn is_music(streams_since: Option<Instant>, says_since: Option<Instant>) -> bool {
    const TOGETHER: Duration = Duration::from_secs(3);
    let both = streams_since.zip(says_since);
    both.is_some_and(|(streams, says)| streams.saturating_duration_since(says) <= TOGETHER)
}

/// What is known about the phone.
#[derive(Default)]
pub struct Phone {
    /// Its name, while it is connected.
    pub name: Option<String>,
    /// It was connected before, and the speaker is trying to reach it again.
    pub reconnecting: Option<String>,
    /// New phones can see the speaker.
    pub is_open: bool,
    pub is_playing: bool,
    /// See [`is_music`].
    pub is_music: bool,
    pub codec: Option<A2dpCodec>,
    /// It takes orders and tells what it plays.
    pub has_remote: bool,
    pub track: TrackMeta,
    pub position_ms: u32,
    pub duration_ms: u32,
}

impl Phone {
    /// `speaker` is the name it looks for.
    pub fn describe(&self, speaker: &str) -> Playing {
        let meta = &self.track;
        let knows_track = !meta.title.is_empty();
        let track = match &self.name {
            Some(_) if knows_track => Some(Track {
                title: meta.title.clone(),
                artist: meta.artist.clone(),
                album: meta.album.clone(),
                duration_ms: self.duration_ms,
                ..Default::default()
            }),
            // Not every phone says what it plays.
            Some(phone) if self.is_playing => Some(Track {
                title: phone.clone(),
                ..Default::default()
            }),
            _ => None,
        };
        let can = self.has_remote;
        Playing {
            is_playing: self.is_playing,
            may_be_brief: !self.is_music,
            position_ms: if knows_track { self.position_ms } else { 0 },
            can: Can {
                play: can,
                pause: can,
                next: can,
                previous: can,
                ..Default::default()
            },
            note: self.codec.map(|c| c.to_string()).unwrap_or_default(),
            prompt: if track.is_none() {
                self.prompt(speaker)
            } else {
                Prompt::default()
            },
            track,
            ..Default::default()
        }
    }

    fn prompt(&self, speaker: &str) -> Prompt {
        let (title, text) = match (&self.name, &self.reconnecting) {
            (Some(phone), _) => (
                &*format!("{phone} is connected"),
                "Play something on it, and you hear it here.",
            ),
            (None, Some(phone)) => (
                &*format!("Looking for {phone}"),
                "It was connected last. You can also connect another device.",
            ),
            (None, None) if !self.is_open => (
                "Play from your phone",
                "A phone that knows this speaker can connect. For a new one, press the Bluetooth button on the speaker, or open the Bluetooth page.",
            ),
            (None, None) => (
                "Play from your phone",
                &*format!("Choose \u{201c}{speaker}\u{201d} in the Bluetooth settings of your phone or computer."),
            ),
        };
        Prompt::new(title, text, &[("Bluetooth page", Press::OpenPage)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notification_is_no_music() {
        let start = Instant::now();
        let at = |s| Some(start + Duration::from_secs(s));
        assert!(is_music(at(10), at(10)) && is_music(at(10), at(8)));
        assert!(is_music(at(10), at(60)), "the stream was still open");
        assert!(!is_music(at(10), None), "it is paused, or says nothing");
        assert!(!is_music(at(60), at(10)), "its music plays somewhere else");
        assert!(!is_music(None, at(10)));
    }

    #[test]
    fn the_card_is_in_order() {
        crate::plugin::card::check(&CARD);
    }

    #[test]
    fn a_paused_phone_does_not_play_unless_something_is_heard() {
        let sound = LastSound(Mutex::new(None));
        assert!(plays(true, None, &sound), "it may not say anything");
        assert!(plays(true, Some(true), &sound), "a quiet moment");
        sound.note(&[0, 1_000, -1_000]);
        assert!(!plays(true, Some(false), &sound));
        sound.note(&[0, i32::MIN]);
        assert!(plays(true, Some(false), &sound), "a game, for example");
        assert!(!plays(false, Some(true), &sound));
        *lock(&sound.0) = Instant::now().checked_sub(Duration::from_secs(2));
        assert!(!plays(true, Some(false), &sound));
    }

    #[test]
    fn a_phone_from_connecting_to_playing() {
        let mut phone = Phone::default();
        assert!(phone.describe("Kitchen").prompt.text.contains("button"));
        phone.is_open = true;
        let title = |p: &Phone| p.describe("Kitchen").prompt.title;
        assert_eq!(title(&phone), "Play from your phone");
        assert!(phone
            .describe("Kitchen")
            .prompt
            .text
            .contains("\u{201c}Kitchen\u{201d}"));
        phone.reconnecting = Some("Pixel".into());
        assert_eq!(title(&phone), "Looking for Pixel");
        phone.name = Some("Pixel".into());
        let connected = phone.describe("Kitchen");
        assert_eq!(connected.prompt.title, "Pixel is connected");
        assert!(!connected.can.play, "nobody has offered a remote control");

        phone.is_playing = true;
        phone.codec = Some(A2dpCodec::AptxHd);
        let playing = phone.describe("Kitchen");
        assert_eq!(playing.track.unwrap().title, "Pixel", "that is all it says");
        assert_eq!(playing.note, "aptX HD");

        phone.has_remote = true;
        phone.track.title = "Song".into();
        (phone.position_ms, phone.duration_ms) = (5_000, 180_000);
        let playing = phone.describe("Kitchen");
        let track = playing.track.unwrap();
        assert_eq!((track.title.as_str(), track.duration_ms), ("Song", 180_000));
        assert!(playing.can.pause && playing.can.next && !playing.can.seek);
        assert_eq!(
            (playing.position_ms, playing.prompt),
            (5_000, Prompt::default())
        );
    }

    #[test]
    fn nothing_is_left_of_a_phone_that_has_gone() {
        let phone = Phone {
            track: TrackMeta {
                title: "Song".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(phone.describe("Kitchen").track, None);
    }
}
