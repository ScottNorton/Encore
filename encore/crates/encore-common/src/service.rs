//! What all services on the speaker have in common, as the dashboard sees them.
//!
//! A service is something like Spotify, Bluetooth or a player for Music Assistant. It describes
//! itself with a [`Service`], says what it is doing with [`Playing`], and obeys an [`Order`]. The
//! dashboard draws all of this without knowing any service by name, so a new one shows up there by
//! itself, even in an app that was built before it existed.

use rkyv::{Archive, Deserialize, Serialize};

/// A row on the Services page and a station on the tuner.
#[derive(
    Archive,
    Serialize,
    Deserialize,
    Debug,
    Clone,
    Default,
    PartialEq,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(default)]
pub struct Service {
    /// Short and fixed, such as "spotify".
    pub id: String,
    pub name: String,
    /// What it is good for, in one line.
    pub about: String,
    pub on: bool,
    /// The switch was used, but only takes effect once the speaker has been restarted.
    pub needs_restart: bool,
    /// Its logo has to be shown with everything it plays, see [`Service::logo`].
    pub has_logo: bool,
    /// Switching it on isn't all there is to do, so the dashboard has a page for it.
    pub has_page: bool,
    /// It talks instead of playing music, so it has no place on the Stage.
    pub is_assistant: bool,
    /// Of whatever does the work, such as "Soloist 2.1.0". Empty if there is nothing to tell.
    pub version: String,
    pub settings: Vec<Setting>,
}

impl Service {
    /// Where the speaker has its logo, for a light or a dark background.
    pub fn logo(id: &str, icon_only: bool, on_dark: bool) -> String {
        let kind = if icon_only { "icon" } else { "logo" };
        let color = if on_dark { "white" } else { "black" };
        format!("/branding/{id}-{kind}-{color}.svg")
    }

    /// Where the speaker has the cover of what plays, if it doesn't come from the web. Each one has
    /// a `number` of its own, or browsers would go on to show the last one.
    pub fn cover(id: &str, number: u32) -> String {
        format!("/api/services/{id}/cover?{number}")
    }
}

/// Something about a service that people can change.
#[derive(
    Archive, Serialize, Deserialize, Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize,
)]
pub struct Setting {
    /// What it is called in the settings file, such as "loudness".
    pub key: String,
    pub name: String,
    /// What it does, in a few words.
    pub hint: String,
    pub control: Control,
}

#[derive(
    Archive, Serialize, Deserialize, Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize,
)]
#[serde(tag = "kind")]
pub enum Control {
    Switch {
        on: bool,
    },
    Choice {
        value: String,
        options: Vec<Choice>,
    },
    Number {
        value: u32,
        min: u32,
        max: u32,
        /// How far one press of a button goes.
        step: u32,
        /// What it counts, such as "ms".
        unit: String,
    },
    /// The IPv4 address of a device. Empty if there is none.
    Address {
        value: String,
    },
    /// A key that connections are encrypted with. The speaker makes it, and only tells whoever has
    /// asked for it. It never says which one it has.
    Key,
    /// Somebody has to confirm at the speaker that this address may listen.
    Confirm {
        address: String,
    },
    /// From a speaker that is newer than the dashboard. It can't be changed there.
    #[serde(other)]
    Unknown,
}

#[derive(
    Archive, Serialize, Deserialize, Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize,
)]
pub struct Choice {
    pub value: String,
    pub name: String,
}

/// A new value for a [`Setting`], or for the switch of the service itself, which has the key
/// [`Change::POWER`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Change {
    pub key: String,
    pub value: Value,
}

impl Change {
    pub const POWER: &str = "enabled";

    pub fn power(on: bool) -> Change {
        Change {
            key: Change::POWER.into(),
            value: Value::Switch(on),
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum Value {
    Switch(bool),
    Number(u32),
    /// Or an address.
    Choice(String),
}

/// What a service is doing, and what can be done about it.
#[derive(
    Archive,
    Serialize,
    Deserialize,
    Debug,
    Clone,
    Default,
    PartialEq,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(default)]
pub struct Playing {
    pub is_playing: bool,
    /// It may only be a short sound, such as a phone's notification.
    pub may_be_brief: bool,
    /// What plays or is paused. Without it, the `prompt` is shown.
    pub track: Option<Track>,
    /// Goes on by itself while something plays, so it is only sent after a jump.
    pub position_ms: u32,
    pub shuffle: bool,
    pub repeat: Repeat,
    pub can: Can,
    /// A fact that belongs to the music, such as "Lossless". May be empty.
    pub note: String,
    pub prompt: Prompt,
}

impl Playing {
    /// What the button for play and pause does right now, and whether that works.
    pub fn toggle(&self) -> (Order, bool) {
        if self.is_playing {
            (Order::Pause, self.can.pause)
        } else {
            (Order::Play, self.can.play)
        }
    }
}

#[derive(
    Archive,
    Serialize,
    Deserialize,
    Debug,
    Clone,
    Default,
    PartialEq,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(default)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// 0 if nobody knows.
    pub duration_ms: u32,
    /// The address of a picture, on the web or on the speaker, see [`Service::cover`]. May be empty.
    pub cover: String,
    /// Where to find it on the web. May be empty.
    pub link: String,
    pub is_explicit: bool,
}

/// Makes a name from outside fit to be shown: no longer than `most` bytes, and only text.
pub fn tidy(name: &mut String, most: usize) {
    name.truncate(name.floor_char_boundary(most));
    if name.contains(char::is_control) {
        *name = name.replace(char::is_control, " ");
    }
}

impl Track {
    /// Limits what comes from outside, so that nobody can fill the memory with it.
    pub fn tidy(&mut self) {
        for name in [&mut self.title, &mut self.artist, &mut self.album] {
            tidy(name, 300);
        }
        for address in [&mut self.cover, &mut self.link] {
            if address.len() > 2_000 {
                address.clear(); // half of it would lead nowhere
            }
        }
    }
}

#[derive(
    Archive,
    Serialize,
    Deserialize,
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum Repeat {
    #[default]
    Off,
    /// Everything that is queued.
    All,
    /// This track.
    One,
}

/// Which orders work right now. The dashboard doesn't offer the others.
#[derive(
    Archive,
    Serialize,
    Deserialize,
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(default)]
pub struct Can {
    pub play: bool,
    pub pause: bool,
    pub next: bool,
    pub previous: bool,
    pub seek: bool,
    pub shuffle: bool,
    pub repeat: bool,
    /// Offer jumps of this length instead of shuffle and repeat, for podcasts. 0 if not.
    pub step_ms: u32,
}

/// What to say while there is nothing to show: how far it is, what to do next, or what is wrong.
#[derive(
    Archive,
    Serialize,
    Deserialize,
    Debug,
    Clone,
    Default,
    PartialEq,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(default)]
pub struct Prompt {
    pub title: String,
    pub text: String,
    /// How far something has got that takes a while. 0 if there is nothing to wait for.
    pub percent: u8,
    /// The first one is the one to press.
    pub buttons: Vec<Button>,
}

impl Prompt {
    pub fn new(title: &str, text: &str, buttons: &[(&str, Press)]) -> Prompt {
        let button = |(text, press): &(&str, Press)| Button {
            text: text.to_string(),
            press: *press,
        };
        Prompt {
            title: title.into(),
            text: text.into(),
            percent: 0,
            buttons: buttons.iter().map(button).collect(),
        }
    }
}

#[derive(
    Archive, Serialize, Deserialize, Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize,
)]
pub struct Button {
    pub text: String,
    pub press: Press,
}

/// What a [`Button`] does.
#[derive(
    Archive,
    Serialize,
    Deserialize,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum Press {
    TurnOn,
    TurnOff,
    /// Opens the page of the service, or its settings if it has none.
    OpenPage,
    /// Gives [`Order::Retry`].
    Retry,
    /// From a speaker that is newer than the dashboard.
    #[serde(other)]
    Unknown,
}

/// What people want from a service.
#[derive(
    Archive,
    Serialize,
    Deserialize,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(tag = "kind")]
pub enum Order {
    Play,
    Pause,
    Next,
    Previous,
    Seek {
        position_ms: u32,
    },
    Shuffle {
        on: bool,
    },
    Repeat {
        mode: Repeat,
    },
    /// Try again after a problem, without waiting any longer.
    Retry,
    /// Pause, because something else plays on this speaker now. A service that plays on several
    /// speakers goes on with the others. Only the speaker itself gives this order.
    #[serde(skip)]
    GiveWay,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read<T: serde::de::DeserializeOwned>(json: &str) -> T {
        serde_json::from_str(json).unwrap_or_else(|e| panic!("{json}: {e}"))
    }

    #[test]
    fn names_from_outside_are_made_fit() {
        let mut track = Track {
            title: "\u{e4}".repeat(200),
            artist: "Two\nlines".into(),
            cover: "https://example.com/".repeat(200),
            link: "https://example.com/a".into(),
            ..Default::default()
        };
        track.tidy();
        assert_eq!(track.title, "\u{e4}".repeat(150));
        assert_eq!((&*track.artist, &*track.cover), ("Two lines", ""));
        assert_eq!(track.link, "https://example.com/a");
    }

    #[test]
    fn a_newer_speaker_is_still_understood() {
        let service: Service = read(
            r#"{ "id": "radio", "name": "Radio", "on": true, "color": "red", "settings": [
                { "key": "a", "name": "A", "hint": "", "control": { "kind": "Dial", "turns": 3 } },
                { "key": "b", "name": "B", "hint": "", "control": { "kind": "Switch", "on": true } }
            ] }"#,
        );
        assert_eq!((service.id.as_str(), service.on), ("radio", true));
        assert_eq!(service.settings[0].control, Control::Unknown);
        assert_eq!(service.settings[1].control, Control::Switch { on: true });
        let button: Button = read(r#"{ "text": "Dance", "press": "Dance" }"#);
        assert_eq!(button.press, Press::Unknown);
    }

    #[test]
    fn an_older_speaker_leaves_things_out() {
        let playing: Playing = read(r#"{ "is_playing": true, "track": { "title": "T" } }"#);
        assert_eq!(playing.track.unwrap().title, "T");
        assert_eq!((playing.can, playing.repeat), (Can::default(), Repeat::Off));
    }

    #[test]
    fn changes_look_natural() {
        for (json, change) in [
            (r#"{"key":"enabled","value":true}"#, Change::power(true)),
            (
                r#"{"key":"loudness","value":"quiet"}"#,
                Change {
                    key: "loudness".into(),
                    value: Value::Choice("quiet".into()),
                },
            ),
        ] {
            assert_eq!(serde_json::to_string(&change).unwrap(), json);
            assert_eq!(read::<Change>(json), change);
        }
        for odd in [
            r#"{"key":"enabled","value":null}"#,
            r#"{"key":"enabled","value":[true]}"#,
            r#"{"key":"enabled","value":{"on":true}}"#,
        ] {
            assert!(serde_json::from_str::<Change>(odd).is_err(), "{odd}");
        }
    }

    #[test]
    fn orders_name_what_they_change() {
        let order = |json| read::<Order>(json);
        assert_eq!(order(r#"{"kind":"Play"}"#), Order::Play);
        let seek = Order::Seek { position_ms: 7 };
        assert_eq!(order(r#"{"kind":"Seek","position_ms":7}"#), seek);
        let repeat = Order::Repeat { mode: Repeat::One };
        assert_eq!(order(r#"{"kind":"Repeat","mode":"One"}"#), repeat);
    }

    #[test]
    fn logos_have_addresses_of_their_own() {
        assert_eq!(
            Service::logo("spotify", false, true),
            "/branding/spotify-logo-white.svg"
        );
        assert_eq!(
            Service::logo("spotify", true, false),
            "/branding/spotify-icon-black.svg"
        );
    }
}
