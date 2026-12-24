//! What the dashboard shows about Spotify: what plays, or else how far it is and what to do next.

use crate::plugin::Show;
use encore_common::service::{Button, Playing, Press, Prompt};
use std::sync::{Arc, Mutex, PoisonError};

/// How far Spotify has got on this speaker, from the first setup to being ready to play.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Stage {
    /// Nobody has entered a key on this speaker.
    NeedsKey,
    /// The key is there, but not the internet or the time of day.
    WaitingForInternet,
    Downloading,
    #[default]
    Starting,
    /// Can be chosen in the Spotify app.
    Ready,
    /// Not running. The trouble says why.
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trouble {
    /// Spotify can't be reached.
    Download,
    Memory,
    /// This version of Encore can't run what Spotify offers now.
    WontRun,
    /// Encore was built without the libraries.
    NotIncluded,
    /// Spotify doesn't accept the key.
    Key,
    KeepsStopping,
    Other,
}

#[derive(Debug, Clone, Default)]
pub struct Shown {
    pub stage: Stage,
    pub trouble: Option<Trouble>,
    /// Of the download, while that is the stage.
    pub percent: u8,
    /// What this speaker is called in the Spotify app.
    pub name: String,
    /// Someone has chosen this speaker in a Spotify app at some point, and it is signed in.
    pub signed_in: bool,
    pub playing: Playing,
}

pub struct Screen {
    show: Show,
    now: Mutex<Shown>,
}

impl Screen {
    pub fn new(show: Show) -> Arc<Screen> {
        Arc::new(Screen {
            show,
            now: Mutex::default(),
        })
    }

    pub fn change(&self, how: impl FnOnce(&mut Shown)) {
        let mut now = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        how(&mut now);
        let mut playing = now.playing.clone();
        if playing.track.is_none() {
            playing.prompt = prompt(&now);
        }
        self.show.playing(playing);
    }

    #[cfg(test)]
    pub fn shown(&self) -> Shown {
        self.now.lock().unwrap().clone()
    }
}

/// What to say while nothing plays.
fn prompt(now: &Shown) -> Prompt {
    let name = match now.name.as_str() {
        "" => "this speaker".to_string(),
        name => format!("\u{201c}{name}\u{201d}"),
    };
    let say = |title: &str, text: &str, buttons: &[(&str, Press)]| Prompt {
        title: title.to_string(),
        text: text.to_string(),
        percent: 0,
        buttons: (buttons.iter())
            .map(|(text, press)| Button {
                text: text.to_string(),
                press: *press,
            })
            .collect(),
    };
    let again = [("Try again", Press::Retry)];
    match now.stage {
        Stage::NeedsKey => say(
            "Play Spotify on this speaker",
            "Set it up once with a key of your own. You need Spotify Premium and about two minutes.",
            &[
                ("Set up Spotify", Press::OpenPage),
                ("I don't use Spotify", Press::TurnOff),
            ],
        ),
        Stage::WaitingForInternet => say(
            "Waiting for the internet",
            "Spotify starts as soon as the speaker is online.",
            &[],
        ),
        Stage::Downloading if now.trouble.is_some() => say(
            "Can't reach Spotify",
            "The speaker keeps trying by itself. If your internet works, it should only take a moment.",
            &[("Try now", Press::Retry)],
        ),
        Stage::Downloading => Prompt {
            percent: now.percent,
            ..say(
                "Getting Spotify ready",
                "The speaker is loading Spotify's player into its memory. It does that each time it is switched on.",
                &[],
            )
        },
        Stage::Starting => Prompt {
            percent: 100,
            ..say("Almost ready", "Spotify's player is starting.", &[])
        },
        Stage::Ready if now.signed_in => say(
            "Ready to play",
            &format!("Choose {name} in the Spotify app, or press play to go on where you left off."),
            &[],
        ),
        Stage::Ready => say(
            &format!("Now choose {name} in Spotify"),
            "Open the Spotify app on the same Wi-Fi, play something, and tap the devices symbol. You only have to do this once.",
            &[],
        ),
        Stage::Stopped => match now.trouble.unwrap_or(Trouble::Other) {
            Trouble::Key => say(
                "Spotify didn't accept the key",
                "Maybe it was replaced or not copied in full. Get a new one, it only takes a minute.",
                &[("Enter another key", Press::OpenPage), again[0]],
            ),
            Trouble::Memory => say(
                "Not enough memory",
                "Something else on the speaker needs a lot of memory right now. Restarting it usually helps.",
                &again,
            ),
            Trouble::Download => say(
                "Can't reach Spotify",
                "The speaker couldn't load Spotify's player.",
                &again,
            ),
            Trouble::WontRun => say(
                "Encore needs an update",
                "Spotify has changed its player, and this version of Encore can't run the new one.",
                &again,
            ),
            Trouble::NotIncluded => say(
                "Not part of this build",
                "Whoever built this version of Encore left Spotify out. The official releases have it.",
                &[],
            ),
            Trouble::KeepsStopping => say(
                "Spotify's player keeps stopping",
                "The speaker has given up for now, and tries again in an hour. The log may say why.",
                &again,
            ),
            Trouble::Other => say("Spotify couldn't start", "The log may say why.", &again),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(stage: Stage, trouble: Option<Trouble>) -> Prompt {
        prompt(&Shown {
            stage,
            trouble,
            percent: 40,
            name: "Kitchen".into(),
            ..Default::default()
        })
    }

    #[test]
    fn every_stage_says_what_is_going_on() {
        use Stage::*;
        for stage in [
            NeedsKey,
            WaitingForInternet,
            Downloading,
            Starting,
            Ready,
            Stopped,
        ] {
            let p = at(stage, None);
            assert!(!p.title.is_empty() && p.text.ends_with('.'), "{p:?}");
        }
    }

    #[test]
    fn every_problem_a_person_can_solve_has_a_button() {
        use Trouble::*;
        for trouble in [Download, Memory, WontRun, Key, KeepsStopping, Other] {
            let p = at(Stage::Stopped, Some(trouble));
            assert!(!p.buttons.is_empty(), "{p:?}");
        }
        let key = at(Stage::Stopped, Some(Key));
        assert_eq!(key.buttons[0].press, Press::OpenPage);
    }

    #[test]
    fn the_ring_shows_the_download() {
        assert_eq!(at(Stage::Downloading, None).percent, 40);
        assert_eq!(at(Stage::Starting, None).percent, 100);
        assert_eq!(at(Stage::Ready, None).percent, 0);
    }

    #[test]
    fn the_speaker_is_called_by_its_name() {
        let title = at(Stage::Ready, None).title;
        assert!(title.contains("\u{201c}Kitchen\u{201d}"), "{title}");
        let ready = Shown {
            stage: Stage::Ready,
            ..Default::default()
        };
        assert!(prompt(&ready).title.contains("this speaker"));
        let signed_in = true;
        let known = Shown { signed_in, ..ready };
        assert!(prompt(&known).text.contains("press play"));
    }
}
