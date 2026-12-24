//! Scenes for looking at the dashboard without a speaker: `?demo` and `?demo=podcast`, for example.
//!
//! The names in [`SCENES`] are what can come after `?demo=`. A song plays without any. The words
//! are the speaker's own, or close to them.

use crate::dom;
use crate::state::AppState;
use encore_common::protocol::{EncoreConfig, SystemSnapshot};
use encore_common::service::{
    Can, Choice, Control, Playing, Press, Prompt, Service, Setting, Track,
};

const SPOTIFY: &str = "spotify";
const BLUETOOTH: &str = "bluetooth";
const SENDSPIN: &str = "sendspin";
const VOICE: &str = "voice";

/// A scene: what it is called, the service in front, and what that does.
const SCENES: [(&str, &str, fn() -> Playing); 14] = [
    ("", SPOTIFY, song),
    ("podcast", SPOTIFY, podcast),
    ("restricted", SPOTIFY, restricted),
    ("phone", BLUETOOTH, phone),
    ("music_assistant", SENDSPIN, music_assistant),
    // Nothing to press
    ("waiting", SPOTIFY, || {
        say(
            "Now choose \u{201c}Kitchen\u{201d} in Spotify",
            "Open the Spotify app on the same Wi-Fi, play something, and tap the devices symbol. You only have to do this once.",
            &[],
        )
    }),
    // Nothing to press but play
    ("ready", SPOTIFY, || {
        let mut ready = say(
            "Ready to play",
            "Choose \u{201c}Kitchen\u{201d} in the Spotify app, or press play to go on where you left off.",
            &[],
        );
        ready.can.play = true;
        ready
    }),
    // Something that takes a while
    ("downloading", SPOTIFY, || {
        let mut loading = say(
            "Getting Spotify ready",
            "The speaker is loading Spotify\u{2019}s player into its memory. It does that each time it is switched on.",
            &[],
        );
        loading.prompt.percent = 64;
        loading
    }),
    // One thing to press, of each kind
    ("problem", SPOTIFY, || {
        say(
            "Can\u{2019}t reach Spotify",
            "The speaker keeps trying by itself. If your internet works, it should only take a moment.",
            &[("Try now", Press::Retry)],
        )
    }),
    ("off", SPOTIFY, || {
        say(
            "Spotify is off",
            "Choose this speaker in the Spotify app, where you also set the sound quality. You need Spotify Premium.",
            &[("Turn on Spotify", Press::TurnOn)],
        )
    }),
    ("pairing", BLUETOOTH, pairing),
    ("permission", SENDSPIN, || {
        say(
            "One more step",
            "This speaker can\u{2019}t be paired yet, so please allow Music Assistant to play here without it.",
            &[("Open the settings", Press::OpenPage)],
        )
    }),
    // Two things to press
    ("needs_key", SPOTIFY, || {
        say(
            "Play Spotify on this speaker",
            "Set it up once with a key of your own. You need Spotify Premium and about two minutes.",
            &[
                ("Set up Spotify", Press::OpenPage),
                ("I don\u{2019}t use Spotify", Press::TurnOff),
            ],
        )
    }),
    // A speaker from before there were services
    ("older", "", Playing::default),
];

fn say(title: &str, text: &str, buttons: &[(&str, Press)]) -> Playing {
    Playing {
        prompt: Prompt::new(title, text, buttons),
        ..Default::default()
    }
}

fn song() -> Playing {
    Playing {
        is_playing: true,
        track: Some(Track {
            title: "Encore, Encore".into(),
            artist: "The Community Players".into(),
            album: "Second Life".into(),
            duration_ms: 331_000,
            // A drawing with a frame, to see whether all of a cover is there.
            cover: "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 300 300'%3E%3Cdefs%3E%3ClinearGradient id='g' x2='1' y2='1'%3E%3Cstop stop-color='%235b2a86'/%3E%3Cstop offset='1' stop-color='%23e07a5f'/%3E%3C/linearGradient%3E%3C/defs%3E%3Crect width='300' height='300' fill='url(%23g)'/%3E%3Ccircle cx='150' cy='150' r='70' fill='%23f4e4ba'/%3E%3Crect x='4' y='4' width='292' height='292' fill='none' stroke='white' stroke-width='8'/%3E%3C/svg%3E".into(),
            link: "https://open.spotify.com/".into(),
            is_explicit: true,
        }),
        position_ms: 84_000,
        can: Can {
            play: true,
            pause: true,
            next: true,
            previous: true,
            seek: true,
            shuffle: true,
            repeat: true,
            step_ms: 0,
        },
        note: "Lossless".into(),
        ..Default::default()
    }
}

fn podcast() -> Playing {
    let mut playing = song();
    if let Some(track) = &mut playing.track {
        track.title =
            "Episode 12: Why a speaker with a very long story deserves a title that needs two lines"
                .into();
    }
    playing.can = Can {
        previous: false,
        shuffle: false,
        repeat: false,
        step_ms: 15_000,
        ..playing.can
    };
    playing
}

/// All that remains is pausing and skipping.
fn restricted() -> Playing {
    Playing {
        can: Can {
            pause: true,
            next: true,
            ..Default::default()
        },
        ..song()
    }
}

/// A phone sends no cover, and sometimes doesn't know how long a song is.
fn phone() -> Playing {
    Playing {
        is_playing: true,
        track: Some(Track {
            title: "Curtain Call".into(),
            artist: "The Community Players".into(),
            ..Default::default()
        }),
        can: Can {
            play: true,
            pause: true,
            next: true,
            previous: true,
            ..Default::default()
        },
        note: "aptX HD".into(),
        ..Default::default()
    }
}

fn music_assistant() -> Playing {
    let mut playing = song();
    if let Some(track) = &mut playing.track {
        (track.link, track.is_explicit) = (String::new(), false);
    }
    playing.note = "48 kHz, 24 bit".into();
    playing
}

fn pairing() -> Playing {
    say(
        "Play from your phone",
        "Choose \u{201c}Kitchen\u{201d} in the Bluetooth settings of your phone or computer.",
        &[("Bluetooth page", Press::OpenPage)],
    )
}

fn services() -> Vec<Service> {
    let choice = |value: &str, name: &str| Choice {
        value: value.into(),
        name: name.into(),
    };
    vec![
        Service {
            id: SPOTIFY.into(),
            name: "Spotify".into(),
            about: "Choose this speaker in the Spotify app, where you also set the sound quality. You need Spotify Premium.".into(),
            on: true,
            has_logo: true,
            has_page: true,
            version: "Soloist 2.1.0".into(),
            settings: vec![Setting {
                key: "loudness".into(),
                name: "Even out loudness".into(),
                hint: "Quiet and loud songs sound about the same. A change waits until the music stops.".into(),
                control: Control::Choice {
                    value: "auto".into(),
                    options: vec![
                        choice("auto", "Automatic"),
                        choice("off", "Off"),
                        choice("quiet", "Quiet"),
                        choice("normal", "Normal"),
                        choice("loud", "Loud"),
                    ],
                },
            }],
            ..Default::default()
        },
        Service {
            id: BLUETOOTH.into(),
            name: "Bluetooth".into(),
            about: "Plays whatever your phone or computer plays.".into(),
            on: true,
            has_page: true,
            settings: vec![Setting {
                key: "mesh_enabled".into(),
                name: "Appear as one with the group".into(),
                hint: "Speakers that play together show up as a single Bluetooth device.".into(),
                control: Control::Switch { on: false },
            }],
            ..Default::default()
        },
        Service {
            id: SENDSPIN.into(),
            name: "Music Assistant".into(),
            about: "Plays from Music Assistant, in time with your other speakers. It finds this one by itself.".into(),
            on: true,
            settings: vec![
                Setting {
                    key: "unpaired_access".into(),
                    name: "Allow it without pairing".into(),
                    hint: "Needed for now, because this speaker can\u{2019}t be paired yet. Any device on your network can play here then.".into(),
                    control: Control::Switch { on: true },
                },
                Setting {
                    key: "output_delay_ms".into(),
                    name: "Sync delay".into(),
                    hint: "If this speaker is behind the others, raise it until the echo is gone.".into(),
                    control: Control::Number {
                        value: 0,
                        min: 0,
                        max: 5000,
                        step: 5,
                        unit: "ms".into(),
                    },
                },
            ],
            ..Default::default()
        },
        Service {
            id: VOICE.into(),
            name: "Voice assistant".into(),
            about: "Talk to Home Assistant with this speaker.".into(),
            on: true,
            is_assistant: true,
            settings: vec![
                Setting {
                    key: "protocol".into(),
                    name: "Connection".into(),
                    hint: "Home Assistant knows both. ESPHome is encrypted, sets the volume, and can ask something back. Wyoming is simpler, and not encrypted.".into(),
                    control: Control::Choice {
                        value: "esphome".into(),
                        options: vec![choice("esphome", "ESPHome"), choice("wyoming", "Wyoming")],
                    },
                },
                Setting {
                    key: "key".into(),
                    name: "Key".into(),
                    hint: "Home Assistant asks for it. You see it only once, and a new one replaces it.".into(),
                    control: Control::Key,
                },
                Setting {
                    key: "allowed_ip".into(),
                    name: "Address of Home Assistant".into(),
                    hint: "Such as 192.168.1.10. Only this address can connect, and it hears what is said near this speaker. With ESPHome, it may stay empty, because of the key.".into(),
                    control: Control::Address {
                        value: "192.168.1.10".into(),
                    },
                },
                Setting {
                    key: "only_speech".into(),
                    name: "Only send speech".into(),
                    hint: "While Home Assistant waits for the wake word, it only gets sound when somebody speaks, whatever they say. Switched off, it gets everything all the time.".into(),
                    control: Control::Switch { on: true },
                },
                Setting {
                    key: "ring".into(),
                    name: "Ring".into(),
                    hint: "What it looks like while you talk. One dim light means that Home Assistant waits for the wake word.".into(),
                    control: Control::Choice {
                        value: "stock".into(),
                        options: vec![
                            choice("stock", "Harman\u{2019}s"),
                            choice("classic", "Classic"),
                        ],
                    },
                },
            ],
            ..Default::default()
        },
    ]
}

fn set_the_stage(s: &mut AppState, name: &str) {
    let scene = SCENES.iter().find(|(n, ..)| *n == name);
    let (name, front, play) = scene.unwrap_or(&SCENES[0]);
    s.services.greeted = true;
    if front.is_empty() {
        return;
    }
    let mut list = services();
    list[0].on = *name != "off";
    s.services.set_list(list);
    let now = dom::time_of_day();
    s.services.set_playing(BLUETOOTH.into(), pairing(), now);
    let ready = say(
        "Ready for the wake word",
        "Or hold the button on top of the speaker, and talk.",
        &[],
    );
    s.services.set_playing(VOICE.into(), ready, now);
    s.services.set_playing(front.to_string(), play(), now);
    s.services.set_front(front.to_string());
}

/// Whether the address asks for a scene, and for which.
pub fn requested() -> Option<String> {
    let query = dom::window().location().search().ok()?;
    scene_in(&query)
}

fn scene_in(query: &str) -> Option<String> {
    let mut all = query.trim_start_matches('?').split('&');
    all.find_map(|part| match part.split_once('=') {
        Some(("demo", scene)) => Some(scene.to_string()),
        _ => (part == "demo").then(String::new),
    })
}

/// Shows a scene without connecting to a speaker.
pub fn run(scene: &str) {
    crate::state::with_mut(|s| {
        s.connected = true;
        s.config = Some(EncoreConfig::default());
        s.system = Some(SystemSnapshot {
            uptime_secs: 3600,
            cpu_percent: 8,
            ram_used_kb: 96_000,
            ram_total_kb: 256_000,
            cores: Vec::new(),
            load_avg: [0.12, 0.10, 0.08],
            ram_free_kb: 140_000,
            ram_buffers_kb: 6_000,
            ram_cached_kb: 14_000,
            temperature_mc: Some(42_000),
            disks: Vec::new(),
            net_interfaces: Vec::new(),
            process_count: 48,
        });
        s.master_volume = Some(42);
        s.boot_config_received = true;
        s.boot_system_received = true;
        set_the_stage(s, scene);
    });
    crate::app::init_after_boot("home");
    crate::app::mini_update();
    let now = dom::time_of_day();
    let view = |s: &AppState| {
        s.services
            .view_shown(now)
            .is_some_and(|v| v.playing.is_playing)
    };
    if crate::state::with(view) {
        move_the_rays();
    }
}

/// Levels that go up and down like a slow wave, as if there were sound.
fn move_the_rays() {
    let phase = std::cell::Cell::new(0.0f32);
    dom::set_interval(
        move || {
            let t = phase.get();
            phase.set(t + 0.18);
            let rms = 0.6 + 0.3 * t.sin();
            let peak = (rms + 0.08).min(1.0);
            crate::graphics::ovation::note_levels(rms, rms, peak, peak);
        },
        100,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_says_which_scene() {
        let is = |query, scene: Option<&str>| assert_eq!(scene_in(query).as_deref(), scene);
        is("?demo", Some(""));
        is("?demo=podcast", Some("podcast"));
        is("?a=b&demo=phone&c", Some("phone"));
        is("", None);
        is("?democracy=1", None);
    }

    #[test]
    fn every_scene_belongs_to_a_service_and_says_something() {
        for (name, front, play) in SCENES.iter().filter(|(name, ..)| *name != "older") {
            assert!(services().iter().any(|s| s.id == *front), "{name}");
            let playing = play();
            let something = playing.track.is_some() || !playing.prompt.title.is_empty();
            assert!(something, "{name}");
        }
    }
}
