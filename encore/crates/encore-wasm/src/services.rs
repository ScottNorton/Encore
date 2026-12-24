//! What the speaker says about its services, and how to ask it for something.
//!
//! Spotify, Bluetooth and whatever comes next all look the same from here. The few places that have
//! a page of their own for one of them are listed in [`PAGES`].

use crate::components::toast;
use encore_common::protocol::ClientMsg;
use encore_common::service::{Change, Order, Playing, Prompt, Service, Track};
use std::collections::HashMap;

/// The pages for services that need more than a switch: whose it is, where it is, and what it
/// offers. A newer speaker may have services with pages that this dashboard doesn't know.
const PAGES: [(&str, &str, &str); 2] = [
    (
        "spotify",
        "settings/services/spotify",
        "Key, terms and privacy",
    ),
    ("bluetooth", "settings/devices", "Paired devices"),
];

/// Where the page of a service is and what to call it, if there is one.
pub fn page(service: &Service) -> Option<(&'static str, &'static str)> {
    let (_, place, text) = PAGES.iter().find(|(id, ..)| *id == service.id)?;
    service.has_page.then_some((place, text))
}

#[derive(Default)]
pub struct Services {
    /// `None` until the speaker has sent it.
    list: Option<Vec<Service>>,
    doing: HashMap<String, Doing>,
    in_front: String,
    /// The one that someone wants to see on the Stage instead of the one in front.
    picked: Option<String>,
    /// The speaker has answered, so the list should have come by now.
    pub greeted: bool,
}

/// What a service does, and when it said so.
#[derive(Default)]
struct Doing {
    playing: Playing,
    since: f64,
}

impl Doing {
    /// The speaker only reports jumps. In between, the time goes on by itself.
    fn position(&self, now: f64) -> u32 {
        let at = f64::from(self.playing.position_ms);
        if !self.playing.is_playing {
            return self.playing.position_ms;
        }
        let end = match duration(&self.playing) {
            0 => u32::MAX,
            ms => ms,
        };
        (at + (now - self.since).max(0.0)).min(f64::from(end)) as u32
    }
}

/// 0 if nobody knows, or if there is nothing to play.
pub fn duration(playing: &Playing) -> u32 {
    playing.track.as_ref().map_or(0, |t| t.duration_ms)
}

/// One service and what it does at this moment.
pub struct View<'a> {
    pub service: &'a Service,
    pub playing: &'a Playing,
    pub position_ms: u32,
}

static SILENCE: std::sync::LazyLock<Playing> = std::sync::LazyLock::new(Playing::default);

impl Services {
    pub fn set_list(&mut self, list: Vec<Service>) {
        self.list = Some(list);
    }

    /// `now` is in milliseconds, like everywhere here.
    pub fn set_playing(&mut self, id: String, playing: Playing, now: f64) {
        let since = now;
        self.doing.insert(id, Doing { playing, since });
    }

    /// Another service that comes to the front is what people want to see. The speaker also says
    /// who is in front after a lost connection, and then nothing has changed.
    pub fn set_front(&mut self, id: String) {
        if self.in_front != id {
            self.in_front = id;
            self.picked = None;
        }
    }

    pub fn pick(&mut self, id: &str) {
        self.picked = Some(id.to_string());
    }

    pub fn put_back(&mut self) {
        self.picked = None;
    }

    pub fn list(&self) -> Option<&[Service]> {
        self.list.as_deref()
    }

    fn find(&self, id: &str) -> Option<&Service> {
        self.list()?.iter().find(|s| s.id == id)
    }

    fn view<'a>(&'a self, service: &'a Service, now: f64) -> View<'a> {
        let doing = self.doing.get(&service.id);
        View {
            service,
            playing: doing.map_or(&*SILENCE, |d| &d.playing),
            position_ms: doing.map_or(0, |d| d.position(now)),
        }
    }

    /// The one that plays, or played last.
    pub fn in_front(&self) -> Option<&Service> {
        self.find(&self.in_front).or(self.list()?.first())
    }

    /// The one to show on the Stage.
    pub fn shown(&self) -> Option<&Service> {
        let picked = self.picked.as_deref().and_then(|id| self.find(id));
        picked.or_else(|| self.in_front())
    }

    pub fn view_front(&self, now: f64) -> Option<View<'_>> {
        Some(self.view(self.in_front()?, now))
    }

    pub fn view_shown(&self, now: f64) -> Option<View<'_>> {
        Some(self.view(self.shown()?, now))
    }

    pub fn playing(&self, id: &str) -> &Playing {
        self.doing.get(id).map_or(&*SILENCE, |d| &d.playing)
    }

    /// What to say while there is no list.
    pub fn absence(&self) -> Prompt {
        let (title, text) = if self.greeted {
            (
                "This speaker needs an update",
                "It runs an older version of Encore, which can\u{2019}t say yet what it plays. Its other settings still work.",
            )
        } else {
            (
                "Looking for your speaker",
                "What it plays shows up here as soon as it answers.",
            )
        };
        Prompt {
            title: title.into(),
            text: text.into(),
            ..Default::default()
        }
    }

    /// Shows a jump at once instead of waiting for the speaker to confirm it.
    fn jump(&mut self, position_ms: u32, now: f64) {
        let id = self.shown().map(|s| s.id.clone());
        if let Some(doing) = id.and_then(|id| self.doing.get_mut(&id)) {
            doing.playing.position_ms = position_ms;
            doing.since = now;
        }
    }
}

/// What a service does, in one line.
pub fn status(playing: &Playing) -> String {
    let what = |t: &Track| match (t.title.as_str(), t.artist.as_str()) {
        (title, "") => title.to_string(),
        (title, artist) => format!("{title} \u{00B7} {artist}"),
    };
    match (&playing.track, playing.is_playing) {
        (Some(track), true) => format!("Playing {}", what(track)),
        (Some(track), false) => format!("Paused: {}", what(track)),
        (None, _) => playing.prompt.title.clone(),
    }
}

/// Tells one service what to do.
pub fn order(id: &str, order: Order) {
    crate::ws::send_msg(&ClientMsg::Order {
        service: Some(id.to_string()),
        order,
    });
}

/// Tells the service on the Stage what to do.
pub fn order_shown(what: Order) {
    let id = crate::state::with_mut(|s| {
        if let Order::Seek { position_ms } = what {
            s.services.jump(position_ms, crate::dom::time_of_day());
        }
        s.services.shown().map(|s| s.id.clone())
    });
    if let Some(id) = id {
        order(&id, what);
    }
}

/// Changes a setting of a service, and says so if the speaker refuses. The new value comes back as
/// a message to every dashboard.
pub async fn change(id: &str, change: Change) -> bool {
    let body = serde_json::to_string(&change).unwrap_or_default();
    let result = crate::api::send("POST", &format!("/api/services/{id}"), Some(body)).await;
    if let Err(why) = &result {
        toast::error(why);
    }
    result.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some(ids: &[&str]) -> Services {
        let mut all = Services::default();
        let service = |id: &&str| Service {
            id: id.to_string(),
            on: true,
            ..Default::default()
        };
        all.set_list(ids.iter().map(service).collect());
        all
    }

    fn shown(all: &Services) -> &str {
        all.shown().map_or("", |s| &s.id)
    }

    fn song(duration_ms: u32) -> Playing {
        Playing {
            is_playing: true,
            position_ms: 1_000,
            track: Some(Track {
                title: "T".into(),
                duration_ms,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn the_stage_shows_what_is_in_front() {
        let mut all = some(&["a", "b", "c"]);
        assert_eq!(shown(&all), "a", "nothing has played yet");
        all.set_front("b".into());
        assert_eq!(shown(&all), "b");
        all.set_front("gone".into());
        assert_eq!(shown(&all), "a");
        assert!(Services::default().shown().is_none());
    }

    #[test]
    fn a_pick_lasts_until_something_else_comes_to_the_front() {
        let mut all = some(&["a", "b", "c"]);
        all.set_front("a".into());
        all.pick("c");
        assert_eq!(shown(&all), "c");
        all.set_front("a".into());
        assert_eq!(shown(&all), "c", "only said again after a reconnect");
        all.set_front("b".into());
        assert_eq!(shown(&all), "b");
        all.pick("c");
        all.put_back();
        assert_eq!(shown(&all), "b");
        all.pick("gone");
        assert_eq!(shown(&all), "b");
    }

    #[test]
    fn the_time_goes_on_by_itself_while_something_plays() {
        let mut all = some(&["a"]);
        let at = |all: &Services, now| all.view_shown(now).unwrap().position_ms;
        assert_eq!(at(&all, 5.0), 0, "it hasn't said anything yet");
        all.set_playing("a".into(), song(10_000), 100.0);
        assert_eq!(at(&all, 100.0), 1_000);
        assert_eq!(at(&all, 2_100.0), 3_000);
        assert_eq!(at(&all, 60_100.0), 10_000, "not beyond the end");
        assert_eq!(at(&all, 50.0), 1_000, "clocks can be set back");
        all.set_playing("a".into(), song(0), 100.0);
        assert_eq!(at(&all, 60_100.0), 61_000, "nobody knows the end");
        let paused = Playing {
            is_playing: false,
            ..song(10_000)
        };
        all.set_playing("a".into(), paused, 100.0);
        assert_eq!(at(&all, 60_100.0), 1_000);
    }

    #[test]
    fn a_jump_shows_at_once() {
        let mut all = some(&["a"]);
        all.set_playing("a".into(), song(10_000), 0.0);
        all.jump(7_000, 2_000.0);
        assert_eq!(all.view_shown(3_000.0).unwrap().position_ms, 8_000);
    }

    #[test]
    fn an_older_speaker_is_told_apart_from_a_slow_one() {
        let mut all = Services::default();
        assert!(all.absence().title.contains("Looking"));
        all.greeted = true;
        assert!(all.absence().title.contains("update"));
    }

    #[test]
    fn the_status_is_one_line() {
        let mut playing = song(0);
        assert_eq!(status(&playing), "Playing T");
        playing.track.as_mut().unwrap().artist = "A".into();
        playing.is_playing = false;
        assert_eq!(status(&playing), "Paused: T \u{00B7} A");
        playing.track = None;
        playing.prompt.title = "Ready".into();
        assert_eq!(status(&playing), "Ready");
    }

    #[test]
    fn only_known_pages_are_offered() {
        let service = |id: &str, has_page| Service {
            id: id.into(),
            has_page,
            ..Default::default()
        };
        assert!(page(&service("bluetooth", true)).is_some());
        assert_eq!(page(&service("bluetooth", false)), None);
        assert_eq!(page(&service("radio", true)), None);
    }
}
