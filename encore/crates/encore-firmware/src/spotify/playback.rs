//! What is playing, put together from Soloist's events, and the volume the two sides share.

use super::api::{Entity, Event, Options, Position, Snapshot, Status};
use encore_common::service::{Can, Playing, Repeat, Track};
use std::time::Duration;

/// What an event means for the rest of Encore.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Effect {
    /// The status should be sent out again.
    pub changed: bool,
    /// Another track, episode or ad.
    pub new_item: bool,
    /// Something is missing. Ask Soloist for the whole picture.
    pub ask: bool,
    /// Someone moved the volume in a Spotify app.
    pub volume: Option<u8>,
}

/// Soloist also reports what the account does on other devices, down to the volume of a phone. That
/// is nobody's business here, so apart from signing in, events only count while this speaker is
/// the chosen one.
#[derive(Default)]
pub struct Playback {
    signed_in: bool,
    active: bool,
    status: Status,
    item: Option<Track>,
    /// To tell one from another.
    uri: String,
    options: Options,
    quality: &'static str,
    can: Can,
    position: Position,
}

impl Playback {
    pub fn is_signed_in(&self) -> bool {
        self.signed_in
    }

    pub fn is_playing(&self) -> bool {
        self.active && matches!(self.status, Status::Playing | Status::Buffering)
    }

    /// Whether sound has to be coming in. While Soloist waits for the internet, it doesn't.
    pub fn claims_sound(&self) -> bool {
        self.active && self.status == Status::Playing
    }

    pub fn track(&self) -> Option<&Track> {
        self.item.as_ref().filter(|_| self.active)
    }

    /// `now` is the wall clock in milliseconds, the same one Soloist uses.
    pub fn status(&self, now: f64) -> Playing {
        let mut playing = Playing::default();
        if self.active {
            playing.is_playing = self.is_playing();
            playing.shuffle = self.options.shuffle;
            playing.repeat = match self.options.repeat.as_str() {
                "context" => Repeat::All,
                "track" => Repeat::One,
                _ => Repeat::Off,
            };
            playing.position_ms = self.position_now(now);
            playing.track = self.item.clone();
            playing.note = self.quality.into();
            playing.can = self.can;
        }
        if playing.track.is_none() {
            // Goes on with whatever was playing last, on any device.
            playing.can.play = self.signed_in;
        }
        playing
    }

    fn position_now(&self, now: f64) -> u32 {
        let p = &self.position;
        // The clock may be set while music plays, so a jump of more than a few hours is ignored.
        let passed = (now - p.timestamp_ms).clamp(0.0, 6.0 * 3_600_000.0);
        let end = self
            .item
            .as_ref()
            .map_or(0, |t| t.duration_ms)
            .max(p.position_ms as u32);
        ((p.position_ms + passed * p.speed.max(0.0)) as u32).min(end)
    }

    pub fn apply(&mut self, event: Event) -> Effect {
        let before = self.is_playing();
        let mut effect = Effect::default();
        match event {
            Event::AuthState {
                logged_in,
                is_active,
            } => {
                effect.changed = self.signed_in != logged_in;
                self.signed_in = logged_in;
                self.set_active(is_active && logged_in, &mut effect);
            }
            Event::DeviceChanged { is_active } => self.set_active(is_active, &mut effect),
            Event::PlaybackState(s) => self.take(*s, &mut effect),
            _ if !self.active => {}
            Event::VolumeChanged { volume } => {
                effect.volume = Some(volume.clamp(0.0, 100.0).round() as u8);
            }
            Event::TrackChanged { item } => {
                self.set_item(item, &mut effect);
                effect.changed = true;
            }
            Event::PlaybackChanged { status } => {
                effect.changed = self.status != status;
                self.status = status;
            }
            Event::OptionsChanged { options } => {
                effect.changed = self.options != options;
                self.options = options;
            }
            Event::PositionSync { position } => {
                effect.changed = self.position != position;
                self.position = position;
            }
            Event::Error { .. } | Event::Other => {}
        }
        effect.changed |= before != self.is_playing();
        effect
    }

    /// Soloist is gone, and with it everything that was known.
    pub fn reset(&mut self) {
        *self = Playback::default();
    }

    fn set_active(&mut self, active: bool, effect: &mut Effect) {
        if self.active == active {
            return;
        }
        let signed_in = self.signed_in;
        *self = Playback {
            signed_in,
            active,
            ..Default::default()
        };
        effect.changed = true;
        // Music that moves here from another device comes without a snapshot.
        effect.ask = active;
    }

    fn take(&mut self, s: Snapshot, effect: &mut Effect) {
        self.set_active(s.is_active, effect);
        effect.ask = false;
        if !self.active {
            return;
        }
        effect.changed = true;
        self.signed_in = true;
        self.status = s.status;
        self.options = s.options;
        self.position = s.position;
        self.quality = quality(&s.audio_quality.tier);
        let can = |action: &str| s.available_actions.contains_key(action);
        let step = |action: &str| {
            let ms = s.available_actions.get(action)?.get("step_ms")?.as_u64()?;
            u32::try_from(ms).ok()
        };
        self.can = Can {
            play: can("play"),
            pause: can("pause"),
            seek: can("seek"),
            next: can("skip_next"),
            previous: can("skip_prev"),
            shuffle: can("shuffle"),
            repeat: can("set_repeat"),
            step_ms: step("seek_forward").or(step("seek_backward")).unwrap_or(0),
        };
        self.set_item(s.item, effect);
    }

    fn set_item(&mut self, e: Entity, effect: &mut Effect) {
        effect.new_item = e.uri != self.uri;
        self.item = track(&e);
        self.uri = e.uri;
    }
}

/// What Spotify calls the quality, in words.
fn quality(tier: &str) -> &'static str {
    match tier {
        "lossless" => "Lossless",
        "very_high" => "Very high quality",
        "high" => "High quality",
        "normal" => "Normal quality",
        "low" => "Low quality",
        _ => "",
    }
}

/// The page on Spotify that belongs to something with this URI, such as `spotify:track:...`.
fn page(uri: &str) -> String {
    let simple = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric());
    match uri.split(':').collect::<Vec<_>>()[..] {
        ["spotify", kind, id] if simple(kind) && simple(id) => {
            format!("https://open.spotify.com/{kind}/{id}")
        }
        _ => "https://open.spotify.com/".to_string(),
    }
}

/// What the dashboard shows of a track or an episode.
fn track(e: &Entity) -> Option<Track> {
    let d = &e.decorations;
    if e.uri.is_empty() && d.identity.name.is_empty() {
        return None;
    }
    let parent = d
        .parent
        .as_ref()
        .map(|p| &p.entity.decorations.identity.name);
    let parent = parent.cloned().unwrap_or_default();
    let creators: Vec<&str> = d
        .creators
        .iter()
        .map(|c| c.entity.decorations.identity.name.as_str())
        .filter(|n| !n.is_empty())
        .collect();
    let mut artist = creators.join(", ");
    let mut album = parent;
    // An episode has a show, which is the name people look for.
    if e.entity_type == "episode" || artist.is_empty() {
        (artist, album) = if artist.is_empty() || artist == album {
            (album, String::new())
        } else {
            (album, artist)
        };
    }
    Some(Track {
        title: d.identity.name.clone(),
        artist,
        album,
        duration_ms: d.playback.duration_ms.max(0.0) as u32,
        cover: cover(e),
        link: page(&e.uri),
        is_explicit: d.playback.content_ratings.iter().any(|r| r == "explicit"),
    })
}

fn cover(e: &Entity) -> String {
    let covers = &e.decorations.visual_identity.cover;
    let size = |s: &str| covers.iter().find(|c| c.size == s);
    size("large")
        .or_else(|| size("default"))
        .or(covers.first())
        .map(|c| c.url.as_str())
        // It ends up in a web page.
        .filter(|url| url.starts_with("https://"))
        .unwrap_or_default()
        .to_string()
}

/// Keeps the speaker's volume and the slider in the Spotify app the same.
///
/// Spotify only knows 16 steps. When the ring goes to 50, Spotify answers with something like 47.
/// Taking that answer for a wish would make the volume jump, so answers are recognised.
pub struct Volume {
    speaker: u8,
    told: Option<(u8, Duration)>,
    pending: bool,
}

/// Turning the ring gives many values in a row. Spotify gets one at a time.
const TELL_EVERY: Duration = Duration::from_millis(200);
const ANSWER_WITHIN: Duration = Duration::from_secs(3);
/// A bit more than one of Spotify's steps.
const ROUNDING: u8 = 7;

impl Volume {
    pub fn new(speaker: u8) -> Volume {
        Volume {
            speaker,
            told: None,
            pending: false,
        }
    }

    pub fn speaker(&self) -> u8 {
        self.speaker
    }

    /// Someone changed the speaker's volume, on the ring, the dashboard or elsewhere.
    pub fn speaker_changed(&mut self, level: u8) -> bool {
        let new = level != self.speaker;
        self.speaker = level;
        self.pending |= new;
        new
    }

    /// Spotify has to be told again, for example after it was restarted.
    pub fn repeat(&mut self) {
        self.told = None;
        self.pending = true;
    }

    /// What to tell Spotify now, if anything.
    pub fn due(&mut self, now: Duration) -> Option<u8> {
        let wait = self.told.is_some_and(|(_, at)| now < at + TELL_EVERY);
        if !self.pending || wait {
            return None;
        }
        self.pending = false;
        self.told = Some((self.speaker, now));
        Some(self.speaker)
    }

    /// Spotify reported a volume. Returns what the speaker should change to, if it was a wish.
    pub fn spotify_reported(&mut self, level: u8, now: Duration) -> Option<u8> {
        let answer = self
            .told
            .is_some_and(|(told, at)| now < at + ANSWER_WITHIN && level.abs_diff(told) <= ROUNDING);
        if self.pending || answer || level == self.speaker {
            return None;
        }
        self.speaker = level;
        self.told = None;
        Some(level)
    }
}

#[cfg(test)]
mod tests {
    use super::super::api::{parse, tests::SNAPSHOT};
    use super::*;

    const THEN: f64 = 1_747_654_321_000.0;

    fn event(text: &str) -> Event {
        parse(text).unwrap()
    }

    fn playing() -> Playback {
        let mut p = Playback::default();
        let e = p.apply(event(SNAPSHOT));
        assert!(e.changed && e.new_item && !e.ask);
        p
    }

    #[test]
    fn a_snapshot_fills_the_dashboard() {
        let s = playing().status(THEN + 2_000.0);
        let t = s.track.unwrap();
        assert_eq!(
            (t.title.as_str(), t.artist.as_str(), t.album.as_str()),
            ("My Song", "Artist One, Artist Two", "Album Name")
        );
        assert_eq!(t.cover, "https://i.scdn.co/image/large");
        let page = "https://open.spotify.com/track/2JRo0gjbX4GrCqBYdRohoo";
        assert_eq!((t.link.as_str(), s.note.as_str()), (page, "Lossless"));
        assert!(t.is_explicit && s.is_playing && s.shuffle);
        assert_eq!(s.repeat, Repeat::All);
        assert_eq!((s.position_ms, t.duration_ms), (47_000, 210_000));
        assert!(s.can.pause && s.can.seek && !s.can.next && !s.can.play);
        assert_eq!(s.can.step_ms, 15_000);
    }

    #[test]
    fn the_position_stops_at_the_end_and_while_paused() {
        let mut p = playing();
        assert_eq!(p.status(THEN + 1e9).position_ms, 210_000);
        assert_eq!(p.status(THEN - 5_000.0).position_ms, 45_000);
        p.apply(event(
            r#"{"type":"position_sync","position":{"position_ms":60000,"timestamp_ms":1747654336000,"speed":0.0}}"#,
        ));
        assert_eq!(p.status(THEN + 1e6).position_ms, 60_000);
    }

    #[test]
    fn small_events_update_the_picture() {
        let mut p = playing();
        let changed = |e: Effect| e.changed;
        assert!(changed(p.apply(event(
            r#"{"type":"playback_changed","status":"paused"}"#
        ))));
        assert!(!p.is_playing());
        assert!(!changed(p.apply(event(
            r#"{"type":"playback_changed","status":"paused"}"#
        ))));
        assert!(changed(p.apply(event(
            r#"{"type":"options_changed","options":{"shuffle":false,"repeat":"track"}}"#
        ))));
        let s = p.status(THEN);
        assert!(!s.shuffle && s.repeat == Repeat::One);
        let e = p.apply(event(
            r#"{"type":"track_changed","item":{"uri":"spotify:track:2","entity_type":"track","decorations":{"identity":{"name":"Next"}}}}"#,
        ));
        assert!(e.new_item && e.changed);
        assert_eq!(p.track().unwrap().title, "Next");
    }

    #[test]
    fn what_plays_elsewhere_is_not_shown() {
        let mut p = Playback::default();
        let elsewhere = SNAPSHOT.replace("\"is_active\": true", "\"is_active\": false");
        p.apply(event(
            r#"{"type":"auth_state","logged_in":true,"is_active":false}"#,
        ));
        p.apply(event(&elsewhere));
        p.apply(event(r#"{"type":"track_changed","item":{"uri":"x"}}"#));
        p.apply(event(r#"{"type":"playback_changed","status":"playing"}"#));
        let phone = p.apply(event(r#"{"type":"volume_changed","volume":100}"#));
        assert_eq!(phone.volume, None, "a phone at full volume isn't a wish");
        let s = p.status(THEN);
        assert!(p.is_signed_in() && !s.is_playing && s.track.is_none());
        assert!(s.can.play && !s.can.pause, "it can go on with that here");

        let e = p.apply(event(r#"{"type":"device_changed","is_active":true}"#));
        assert!(e.ask && e.changed, "now it is this speaker's turn");
        p.apply(event(SNAPSHOT));
        assert!(p.is_playing() && p.claims_sound());
        let slider = p.apply(event(r#"{"type":"volume_changed","volume":41.6}"#));
        assert_eq!(slider.volume, Some(42));
        p.apply(event(r#"{"type":"playback_changed","status":"buffering"}"#));
        assert!(p.is_playing() && !p.claims_sound());
        assert!(
            p.apply(event(r#"{"type":"device_changed","is_active":false}"#))
                .changed
        );
        assert!(p.track().is_none() && !p.is_playing());
    }

    #[test]
    fn episodes_show_their_podcast() {
        let e = |creators: &str| {
            let text = format!(
                r#"{{"type":"track_changed","item":{{"uri":"spotify:episode:1","entity_type":"episode","decorations":{{
                "identity":{{"name":"Episode 5"}},
                "parent":{{"entity":{{"decorations":{{"identity":{{"name":"The Show"}}}}}}}},
                "creators":[{creators}]}}}}}}"#
            );
            let Event::TrackChanged { item } = event(&text) else {
                panic!()
            };
            let t = track(&item).unwrap();
            (t.artist, t.album)
        };
        assert_eq!(e(""), ("The Show".into(), "".into()));
        let publisher = r#"{"entity":{"decorations":{"identity":{"name":"Publisher"}}}}"#;
        assert_eq!(e(publisher), ("The Show".into(), "Publisher".into()));
    }

    #[test]
    fn only_web_addresses_reach_the_page() {
        let odd = SNAPSHOT.replace("https://i.scdn.co/image/large", "javascript:alert(1)");
        let mut p = Playback::default();
        p.apply(event(&odd));
        assert_eq!(p.track().unwrap().cover, "");
    }

    #[test]
    fn links_only_ever_lead_to_spotify() {
        for odd in [
            "",
            "javascript:alert(1)",
            "spotify:track:../x",
            "spotify:user:a:b",
            "a:b:c",
        ] {
            assert_eq!(page(odd), "https://open.spotify.com/", "{odd}");
        }
    }

    #[test]
    fn nothing_at_all_is_fine_too() {
        let mut p = Playback::default();
        p.apply(event(r#"{"type":"playback_state","is_active":true}"#));
        let s = p.status(f64::NAN);
        assert!(s.track.is_none() && s.position_ms == 0);
        p.reset();
        assert!(!p.is_signed_in());
    }

    fn at(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn the_ring_moves_the_slider_without_an_echo() {
        let mut v = Volume::new(30);
        assert_eq!(v.due(at(0)), None);
        for level in [35, 40, 45, 50] {
            v.speaker_changed(level);
        }
        assert_eq!(v.due(at(1_000)), Some(50), "only where it ended");
        assert_eq!(
            v.spotify_reported(47, at(1_300)),
            None,
            "the rounded answer"
        );
        v.speaker_changed(55);
        assert_eq!(v.due(at(1_100)), None, "not too often");
        assert_eq!(v.due(at(1_250)), Some(55));
        assert_eq!(v.speaker(), 55);
    }

    #[test]
    fn the_slider_moves_the_ring_without_an_echo() {
        let mut v = Volume::new(30);
        assert_eq!(v.spotify_reported(60, at(0)), Some(60));
        assert!(!v.speaker_changed(60), "the speaker following isn't news");
        assert_eq!(v.due(at(5_000)), None);
        assert_eq!(v.spotify_reported(60, at(5_000)), None);
        assert_eq!(
            v.spotify_reported(0, at(6_000)),
            Some(0),
            "silence is a volume"
        );
    }

    #[test]
    fn a_wish_right_after_a_turn_of_the_ring_counts() {
        let mut v = Volume::new(30);
        v.speaker_changed(50);
        v.due(at(0));
        assert_eq!(v.spotify_reported(20, at(500)), Some(20), "far from 50");
        v.speaker_changed(50);
        v.due(at(1_000));
        assert_eq!(v.spotify_reported(53, at(9_000)), Some(53), "long after");
    }

    #[test]
    fn a_new_start_is_told_the_volume() {
        let mut v = Volume::new(30);
        v.repeat();
        assert_eq!(
            v.spotify_reported(40, at(0)),
            None,
            "its own starting value"
        );
        assert_eq!(v.due(at(0)), Some(30));
    }
}
