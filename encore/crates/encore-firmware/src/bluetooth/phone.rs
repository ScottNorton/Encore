//! A phone or a computer as a service, like all others that play music here.

use super::avrcp::TrackMeta;
use super::A2dpCodec;
use crate::plugin::card::{Card, Field, Kind, Power};
use crate::plugin::turns::Manners;
use encore_common::service::{Button, Can, Playing, Press, Prompt, Track};

pub static CARD: Card = Card {
    id: "bluetooth",
    name: "Bluetooth",
    about: "Plays whatever your phone or computer plays.",
    has_logo: false,
    has_page: true,
    manners: Manners {
        never_mixed: false,
        from_phone: true,
    },
    never_spoken: false,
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

/// What is known about the phone.
#[derive(Default)]
pub struct Phone {
    /// Its name, while it is connected.
    pub name: Option<String>,
    /// It was connected before, and the speaker is trying to reach it again.
    pub reconnecting: Option<String>,
    pub is_playing: bool,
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
                format!("{phone} is connected"),
                "Play something on it, and you hear it here.".to_string(),
            ),
            (None, Some(phone)) => (
                format!("Looking for {phone}"),
                "It was connected last. You can also connect another device.".to_string(),
            ),
            (None, None) => (
                "Play from your phone".to_string(),
                format!("Choose \u{201c}{speaker}\u{201d} in the Bluetooth settings of your phone or computer."),
            ),
        };
        let settings = Button {
            text: "Paired devices".into(),
            press: Press::OpenPage,
        };
        Prompt {
            title,
            text,
            percent: 0,
            buttons: vec![settings],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_card_is_in_order() {
        crate::plugin::card::check(&CARD);
    }

    #[test]
    fn a_phone_from_connecting_to_playing() {
        let mut phone = Phone::default();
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
