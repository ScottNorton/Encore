//! Spotify on the Stage: setting it up, and playing.
//!
//! There is one picture for everything, the ring with its rays. While music plays it shows the
//! cover and how far the song has got. Before that the same ring shows how far the setup is, and
//! the lines below it say what happens or what to do, with a button if there is something to press.
//! Only entering a key gets a page of its own (`setup`).
//!
//! Spotify has rules for showing its content, see
//! <https://developer.spotify.com/documentation/design>. The ones that shape this page:
//! covers stay whole, square and uncovered; the logo and a link to Spotify go with them; and
//! controls that Spotify doesn't allow right now don't look as if they worked.

mod player;
mod settings;
mod setup;

use crate::dom;
use encore_common::protocol::{SpotifySetup, SpotifyStage, SpotifyStatus, SpotifyTrouble};
use std::cell::Cell;

#[derive(Clone, Copy, PartialEq)]
enum View {
    Player,
    /// Entering a key, for the first time or again.
    Form,
}

thread_local! {
    static SHOWN: Cell<Option<View>> = const { Cell::new(None) };
    static ENTERING_KEY: Cell<bool> = const { Cell::new(false) };
}

pub fn render(container: &web_sys::Element) {
    let card = dom::el("div", "card glass-card sp-card", None);
    card.set_id("spotify-card");
    dom::append(container, &card);
    SHOWN.set(None);
    ENTERING_KEY.set(false);
    update();
}

pub fn update() {
    let Some(card) = dom::get_el("spotify-card") else {
        return;
    };
    let view = if ENTERING_KEY.get() {
        View::Form
    } else {
        View::Player
    };
    if SHOWN.replace(Some(view)) != Some(view) {
        // Only then, because building it again would throw away what someone is typing.
        player::stop();
        dom::clear(&card);
        match view {
            View::Form => setup::render(&card),
            View::Player => player::render(&card),
        }
    }
    if view == View::Player {
        player::update();
    }
}

fn enter_key(open: bool) {
    ENTERING_KEY.set(open);
    update();
    if let Some(card) = dom::get_el("spotify-card") {
        card.scroll_into_view();
    }
}

/// Something to press.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Do {
    EnterKey,
    Retry,
    TurnOn,
    TurnOff,
}

impl Do {
    fn go(self) {
        match self {
            Do::EnterKey => enter_key(true),
            Do::Retry => wasm_bindgen_futures::spawn_local(async {
                if let Err(why) = crate::api::send("POST", "/api/spotify/retry", None).await {
                    crate::components::toast::error(&why);
                }
            }),
            Do::TurnOn => settings::change(|c| c.spotify_enabled = true),
            Do::TurnOff => settings::change(|c| c.spotify_enabled = false),
        }
    }
}

/// What the page says when there is nothing playing to show.
#[derive(Debug, PartialEq)]
struct Prompt {
    title: String,
    text: String,
    /// How far the ring is filled.
    percent: u8,
    buttons: Vec<(&'static str, Do)>,
}

/// `None` when there is something playing to show instead.
fn prompt(setup: Option<&SpotifySetup>, status: Option<&SpotifyStatus>) -> Option<Prompt> {
    if status.is_some_and(|s| s.track.is_some()) {
        return None;
    }
    // An older speaker doesn't say how far it is, but it can be chosen in the app.
    let ready = SpotifySetup {
        stage: SpotifyStage::Ready,
        ..Default::default()
    };
    let setup = setup.unwrap_or(&ready);
    let name = match setup.name.as_str() {
        "" => "this speaker".to_string(),
        name => format!("\u{201c}{name}\u{201d}"),
    };
    let signed_in = status.is_some_and(|s| s.signed_in);
    let say = |title: &str, text: &str, buttons: &[(&'static str, Do)]| Prompt {
        title: title.to_string(),
        text: text.to_string(),
        percent: 0,
        buttons: buttons.to_vec(),
    };
    let again = [("Try again", Do::Retry)];
    Some(match setup.stage {
        SpotifyStage::Off => say(
            "Spotify is off",
            "Turn it on to see this speaker in the Spotify app.",
            &[("Turn on Spotify", Do::TurnOn)],
        ),
        SpotifyStage::NeedsKey => say(
            "Play Spotify on this speaker",
            "Set it up once with a key of your own. You need Spotify Premium and about two minutes.",
            &[
                ("Set up Spotify", Do::EnterKey),
                ("I don't use Spotify", Do::TurnOff),
            ],
        ),
        SpotifyStage::WaitingForInternet => say(
            "Waiting for the internet",
            "Spotify starts as soon as the speaker is online.",
            &[],
        ),
        SpotifyStage::Downloading if setup.trouble.is_some() => say(
            "Can't reach Spotify",
            "The speaker keeps trying by itself. If your internet works, it should only take a moment.",
            &[("Try now", Do::Retry)],
        ),
        SpotifyStage::Downloading => Prompt {
            percent: setup.percent,
            ..say(
                "Getting Spotify ready",
                "The speaker is loading Spotify's player into its memory. It does that each time it is switched on.",
                &[],
            )
        },
        SpotifyStage::Starting => Prompt {
            percent: 100,
            ..say("Almost ready", "Spotify's player is starting.", &[])
        },
        SpotifyStage::Ready if signed_in => say(
            "Ready to play",
            &format!("Choose {name} in the Spotify app, or press play to go on where you left off."),
            &[],
        ),
        SpotifyStage::Ready => say(
            &format!("Now choose {name} in Spotify"),
            "Open the Spotify app on the same Wi-Fi, play something, and tap the devices symbol. You only have to do this once.",
            &[],
        ),
        SpotifyStage::Stopped => match setup.trouble.unwrap_or(SpotifyTrouble::Other) {
            SpotifyTrouble::Key => say(
                "Spotify didn't accept the key",
                "Maybe it was replaced or not copied in full. Get a new one, it only takes a minute.",
                &[("Enter another key", Do::EnterKey), again[0]],
            ),
            SpotifyTrouble::Memory => say(
                "Not enough memory",
                "Something else on the speaker needs a lot of memory right now. Restarting it usually helps.",
                &again,
            ),
            SpotifyTrouble::Download => say(
                "Can't reach Spotify",
                "The speaker couldn't load Spotify's player.",
                &again,
            ),
            SpotifyTrouble::WontRun => say(
                "Encore needs an update",
                "Spotify has changed its player, and this version of Encore can't run the new one.",
                &again,
            ),
            SpotifyTrouble::NotIncluded => say(
                "Not part of this build",
                "Whoever built this version of Encore left Spotify out. The official releases have it.",
                &[],
            ),
            SpotifyTrouble::KeepsStopping => say(
                "Spotify's player keeps stopping",
                "The speaker has given up for now, and tries again in an hour. The log may say why.",
                &again,
            ),
            SpotifyTrouble::Other => say(
                "Spotify couldn't start",
                "The log may say why.",
                &again,
            ),
        },
    })
}

/// The page on Spotify that belongs to something with this URI, such as `spotify:track:...`.
fn page_on_spotify(uri: &str) -> String {
    let simple = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric());
    match uri.split(':').collect::<Vec<_>>()[..] {
        ["spotify", kind, id] if simple(kind) && simple(id) => {
            format!("https://open.spotify.com/{kind}/{id}")
        }
        _ => "https://open.spotify.com/".to_string(),
    }
}

/// A link that opens beside the dashboard.
fn link(class: &str, text: &str, to: &str) -> web_sys::Element {
    let a = dom::el("a", class, Some(text));
    dom::set_attr(&a, "href", to);
    dom::set_attr(&a, "target", "_blank");
    dom::set_attr(&a, "rel", "noopener noreferrer");
    a
}

/// Spotify's logo, in the version for the current background. The files are Spotify's own. If a
/// build doesn't have them, its name stands there instead.
pub fn logo(icon_only: bool) -> web_sys::Element {
    let wrap = dom::el("span", "spotify-logo", None);
    let kind = if icon_only { "icon" } else { "logo" };
    dom::add_class(&wrap, if icon_only { "icon" } else { "full" });
    for (theme, color) in [("on-dark", "white"), ("on-light", "black")] {
        let img = dom::el("img", theme, None);
        dom::set_attr(&img, "alt", "Spotify");
        let owner = wrap.clone();
        dom::on_error(&img, move || {
            dom::set_class(&owner, "spotify-name");
            dom::set_text(&owner, "Spotify");
        });
        dom::set_attr(
            &img,
            "src",
            &format!("/branding/spotify-{kind}-{color}.svg"),
        );
        dom::append(&wrap, &img);
    }
    wrap
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_common::protocol::TrackInfo;

    fn at(stage: SpotifyStage, trouble: Option<SpotifyTrouble>) -> SpotifySetup {
        SpotifySetup {
            stage,
            trouble,
            percent: 40,
            name: "Kitchen".into(),
            version: String::new(),
        }
    }

    #[test]
    fn every_stage_says_what_is_going_on() {
        use SpotifyStage::*;
        for stage in [
            Off,
            NeedsKey,
            WaitingForInternet,
            Downloading,
            Starting,
            Ready,
            Stopped,
        ] {
            let p = prompt(Some(&at(stage, None)), None).unwrap();
            assert!(!p.title.is_empty() && p.text.ends_with('.'), "{p:?}");
        }
    }

    #[test]
    fn every_problem_a_person_can_solve_has_a_button() {
        use SpotifyTrouble::*;
        for trouble in [Download, Memory, WontRun, Key, KeepsStopping, Other] {
            let p = prompt(Some(&at(SpotifyStage::Stopped, Some(trouble))), None).unwrap();
            assert!(!p.buttons.is_empty(), "{p:?}");
        }
        let key = prompt(Some(&at(SpotifyStage::Stopped, Some(Key))), None).unwrap();
        assert_eq!(key.buttons[0].1, Do::EnterKey);
    }

    #[test]
    fn the_ring_shows_the_download() {
        let percent = |stage, trouble| prompt(Some(&at(stage, trouble)), None).unwrap().percent;
        assert_eq!(percent(SpotifyStage::Downloading, None), 40);
        assert_eq!(percent(SpotifyStage::Starting, None), 100);
        assert_eq!(percent(SpotifyStage::Ready, None), 0);
    }

    #[test]
    fn the_speaker_is_called_by_its_name() {
        let ready = at(SpotifyStage::Ready, None);
        assert!(prompt(Some(&ready), None)
            .unwrap()
            .title
            .contains("\u{201c}Kitchen\u{201d}"));
        let known = SpotifyStatus {
            signed_in: true,
            ..Default::default()
        };
        assert!(prompt(Some(&ready), Some(&known))
            .unwrap()
            .text
            .contains("press play"));
        assert!(prompt(None, None).unwrap().title.contains("this speaker"));
    }

    #[test]
    fn music_goes_first() {
        let playing = SpotifyStatus {
            track: Some(TrackInfo {
                title: "T".into(),
                artist: String::new(),
                album: String::new(),
                duration_ms: 1,
                position_ms: 0,
                cover_url: String::new(),
                uri: String::new(),
                is_explicit: false,
            }),
            ..Default::default()
        };
        assert_eq!(
            prompt(Some(&at(SpotifyStage::Ready, None)), Some(&playing)),
            None
        );
    }

    #[test]
    fn links_only_ever_lead_to_spotify() {
        assert_eq!(
            page_on_spotify("spotify:track:2JRo0gjbX4GrCqBYdRohoo"),
            "https://open.spotify.com/track/2JRo0gjbX4GrCqBYdRohoo"
        );
        for odd in [
            "",
            "javascript:alert(1)",
            "spotify:track:../x",
            "spotify:user:a:b",
            "a:b:c",
        ] {
            assert_eq!(page_on_spotify(odd), "https://open.spotify.com/", "{odd}");
        }
    }
}
