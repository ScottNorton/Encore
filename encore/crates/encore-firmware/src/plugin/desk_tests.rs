use super::super::card::{Field, Kind, Power};
use super::super::settings::tests::Scratch;
use super::super::turns::Manners;
use super::*;
use encore_common::service::{Can, Control, Track, Value};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

/// A player like Spotify: never mixed, never controlled by voice, with a setting.
pub static STREAM: Card = Card {
    id: "stream",
    name: "Stream",
    about: "Plays from the internet.",
    has_logo: true,
    has_page: false,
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
        name: "Loudness",
        hint: "How loud.",
        kind: Kind::Choice {
            options: &[("auto", "Automatic"), ("quiet", "Quiet")],
            get: |c| c.spotify.loudness(),
            set: |c, value| c.spotify.loudness = value.into(),
        },
    }],
};

/// Something that only starts with the speaker.
static PHONE: Card = Card {
    id: "phone",
    name: "Phone",
    about: "Plays from a phone.",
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
    fields: &[],
};

/// Brings speakers together itself, and has a number to set.
static MULTIROOM: Card = Card {
    id: "multiroom",
    name: "Multiroom",
    about: "Plays the same everywhere.",
    has_logo: false,
    has_page: false,
    manners: Manners::Player,
    never_spoken: false,
    shared_in_group: false,
    power: Power {
        get: |c| c.sense.enabled,
        set: |c, on| c.sense.enabled = on,
        at_once: true,
    },
    fields: &[Field {
        key: "delay",
        name: "Delay",
        hint: "How late.",
        kind: Kind::Number {
            min: 1,
            max: 5,
            step: 1,
            unit: "ms",
            get: |c| c.audio.volume_ring_step.into(),
            set: |c, n| c.audio.volume_ring_step = n as u8,
        },
    }],
};

/// Everything around the desk.
pub struct Room {
    pub desk: Arc<Desk>,
    dashboard: broadcast::Receiver<String>,
    group: mpsc::Receiver<GroupCmd>,
    pub following: watch::Sender<bool>,
    pub volume: watch::Sender<u8>,
    pub file: Scratch,
}

static SPOKEN: AtomicBool = AtomicBool::new(false);

impl Room {
    pub fn new(name: &str) -> Room {
        Room::with(name, |_| false)
    }

    fn with(name: &str, spoken: fn(Duration) -> bool) -> Room {
        let file = Scratch::new(name);
        let (dashboards, dashboard) = broadcast::channel(64);
        let (group_tx, group) = mpsc::channel(64);
        let (following, following_rx) = watch::channel(false);
        let (volume, level) = watch::channel(30);
        let change = volume.clone();
        let volume_rx = Volume {
            level,
            here: Arc::new(move |level| {
                change.send_replace(level);
            }),
            elsewhere: Arc::new(|_| {}),
        };
        let settings = file.0.clone();
        Room {
            desk: Desk::open(
                settings,
                dashboards,
                group_tx,
                following_rx,
                volume_rx,
                spoken,
            ),
            dashboard,
            group,
            following,
            volume,
            file,
        }
    }

    /// What the dashboards were told since the last time.
    pub fn news(&mut self) -> Vec<ServerMsg> {
        let mut news = Vec::new();
        while let Ok(json) = self.dashboard.try_recv() {
            news.push(serde_json::from_str(&json).unwrap());
        }
        news
    }

    fn change(&self, id: &str, key: &str, value: Value) -> Result<(), Refused> {
        let key = key.into();
        self.desk.change(id, Change { key, value })
    }
}

fn plays(title: &str) -> Playing {
    let can = Can {
        play: true,
        pause: true,
        ..Default::default()
    };
    Playing {
        is_playing: true,
        track: Some(Track {
            title: title.into(),
            duration_ms: 200_000,
            ..Default::default()
        }),
        can,
        ..Default::default()
    }
}

fn paused(title: &str) -> Playing {
    Playing {
        is_playing: false,
        ..plays(title)
    }
}

fn orders(plug: &mut Plug) -> Vec<Order> {
    std::iter::from_fn(|| plug.orders.try_recv().ok()).collect()
}

fn front(news: &[ServerMsg]) -> Option<&str> {
    news.iter().rev().find_map(|m| match m {
        ServerMsg::InFront(id) => Some(id.as_str()),
        _ => None,
    })
}

#[test]
fn a_dashboard_that_connects_later_knows_everything() {
    let mut room = Room::new("greeting");
    let stream = room.desk.join(&STREAM, MixerSlot::new());
    let _phone = room.desk.join(&PHONE, MixerSlot::new());
    stream.show.playing(plays("Song"));
    stream.show.version("Streamer 3");
    room.news();
    std::thread::sleep(Duration::from_millis(50));
    let all: Vec<ServerMsg> = (room.desk.greeting().iter())
        .map(|json| serde_json::from_str(json).unwrap())
        .collect();
    let [ServerMsg::Services(services), ServerMsg::VolumeChanged { level: 30 }, ServerMsg::Playing { service, playing }, ServerMsg::Playing { .. }, ServerMsg::InFront(front)] =
        &all[..]
    else {
        panic!("{all:?}");
    };
    assert_eq!(services.len(), 2);
    assert_eq!(
        (services[0].version.as_str(), services[0].has_logo),
        ("Streamer 3", true)
    );
    assert_eq!((service.as_str(), front.as_str()), ("stream", "stream"));
    // The song has gone on since it was reported.
    assert!((50..5_000).contains(&playing.position_ms), "{playing:?}");
}

#[test]
fn only_news_is_sent() {
    let mut room = Room::new("news");
    let stream = room.desk.join(&STREAM, MixerSlot::new());
    let _ = room.news();
    stream.show.playing(plays("Song"));
    stream.show.playing(plays("Song"));
    let a_little_later = Playing {
        position_ms: 900,
        ..plays("Song")
    };
    stream.show.playing(a_little_later);
    assert_eq!(room.news().len(), 1);
    let a_jump = Playing {
        position_ms: 60_000,
        ..plays("Song")
    };
    stream.show.playing(a_jump);
    assert_eq!(room.news().len(), 1);
    // The group only wants to know whether something plays.
    room.desk.look(false, Duration::ZERO);
    let told: Vec<_> = std::iter::from_fn(|| room.group.try_recv().ok()).collect();
    assert!(matches!(&told[..], [GroupCmd::LocalAudioStarted { source }] if source == "stream"));
    stream.show.playing(paused("Song"));
    room.desk.look(false, Duration::ZERO);
    assert!(matches!(
        room.group.try_recv(),
        Ok(GroupCmd::LocalAudioStopped { .. })
    ));
}

#[test]
fn settings_are_checked_and_saved() {
    let mut room = Room::new("settings");
    let _stream = room.desk.join(&STREAM, MixerSlot::new());
    room.news();
    let quiet = || Value::Choice("quiet".into());
    room.change("stream", "loudness", quiet()).unwrap();
    let news = room.news();
    let [ServerMsg::Services(services)] = &news[..] else {
        panic!("{news:?}");
    };
    let control = &services[0].settings[0].control;
    assert!(matches!(control, Control::Choice { value, .. } if value == "quiet"));
    assert_eq!(room.desk.file.read().spotify.loudness, "quiet");
    for (id, key, value) in [
        ("stream", "loudness", Value::Choice("deafening".into())),
        ("stream", "loudness", Value::Switch(true)),
        ("stream", "wifi_password", quiet()),
        ("nobody", "loudness", quiet()),
        ("", "", quiet()),
    ] {
        assert_eq!(room.change(id, key, value), Err(Refused::Unknown));
    }
    assert!(room.news().is_empty());
}

#[test]
fn a_switch_that_needs_a_restart_says_so() {
    let mut room = Room::new("restart");
    room.desk
        .file
        .change(|c| c.bluetooth.enabled = false)
        .unwrap();
    let _stream = room.desk.join(&STREAM, MixerSlot::new());
    let _phone = room.desk.join(&PHONE, MixerSlot::new());
    room.news();
    room.change("phone", Change::POWER, Value::Switch(true))
        .unwrap();
    let news = room.news();
    let [ServerMsg::Services(services), ServerMsg::Playing { service, playing }] = &news[..] else {
        panic!("{news:?}");
    };
    assert!(services[1].on && services[1].needs_restart && !services[0].needs_restart);
    assert_eq!(service, "phone");
    assert!(playing.prompt.text.contains("Restart"), "{playing:?}");
    room.change("phone", Change::POWER, Value::Switch(false))
        .unwrap();
    let news = room.news();
    assert!(matches!(&news[0], ServerMsg::Services(s) if !s[1].needs_restart));
}

#[test]
fn the_button_stops_what_plays_and_goes_on_with_what_played_last() {
    let room = Room::new("button");
    let mut stream = room.desk.join(&STREAM, MixerSlot::new());
    let mut phone = room.desk.join(&PHONE, MixerSlot::new());
    let look = |ms| room.desk.look(false, Duration::from_millis(ms));
    let press = || room.desk.press();

    // Nobody has played yet, so it is whoever can.
    phone.show.playing(paused("Song"));
    press();
    assert_eq!(
        (orders(&mut stream), orders(&mut phone)),
        (vec![], vec![Order::Play])
    );
    stream.show.playing(paused("Tune"));
    press();
    assert_eq!(
        (orders(&mut stream), orders(&mut phone)),
        (vec![Order::Play], vec![])
    );

    phone.show.playing(plays("Song"));
    look(0);
    look(5_000);
    press();
    assert_eq!(
        (orders(&mut stream), orders(&mut phone)),
        (vec![], vec![Order::Pause])
    );
    // Someone may be quicker than the next look.
    phone.show.playing(paused("Song"));
    press();
    assert_eq!(
        (orders(&mut stream), orders(&mut phone)),
        (vec![], vec![Order::Play])
    );
    // The phone has gone.
    phone.show.playing(Playing::default());
    press();
    assert_eq!(
        (orders(&mut stream), orders(&mut phone)),
        (vec![Order::Play], vec![])
    );
}

#[test]
fn a_phone_is_on_the_stage_at_once_unless_something_else_plays() {
    let mut room = Room::new("stage");
    let mut stream = room.desk.join(&STREAM, MixerSlot::new());
    let phone = room.desk.join(&PHONE, MixerSlot::new());
    let look = |room: &mut Room, ms| {
        room.desk.look(false, Duration::from_millis(ms));
        front(&room.news()).map(String::from)
    };
    stream.show.playing(plays("Tune"));
    look(&mut room, 0);
    phone.show.playing(plays("Ding"));
    assert_eq!(look(&mut room, 100), None, "it may only be a notification");
    phone.show.playing(paused("Ding"));
    stream.show.playing(paused("Tune"));
    look(&mut room, 200);
    phone.show.playing(plays("Song"));
    assert_eq!(look(&mut room, 300).as_deref(), Some("phone"));
    // The button still belongs to the other one if that was all.
    phone.show.playing(paused("Song"));
    assert_eq!(look(&mut room, 400).as_deref(), Some("stream"));
    room.desk.press();
    assert_eq!(orders(&mut stream), [Order::Play]);
}

#[test]
fn a_second_press_starts_a_phone_that_is_still_stopping() {
    let room = Room::new("second-press");
    let mut phone = room.desk.join(&PHONE, MixerSlot::new());
    let look = |ms| room.desk.look(false, Duration::from_millis(ms));
    // Android keeps the stream open for a while, whatever it is told.
    phone.show.playing(plays("Song"));
    look(0);
    room.desk.press();
    look(100);
    room.desk.press();
    assert_eq!(orders(&mut phone), [Order::Pause, Order::Play]);
    room.desk.press();
    assert_eq!(orders(&mut phone), [Order::Pause]);
    // Someone has started it at the phone in the meantime.
    look(200);
    look(6_000);
    room.desk.press();
    assert_eq!(orders(&mut phone), [Order::Pause]);
}

#[test]
fn whoever_starts_gets_the_speaker_and_the_others_make_way() {
    let mut room = Room::new("turns");
    let mut stream = room.desk.join(&STREAM, MixerSlot::new());
    let phone = room.desk.join(&PHONE, MixerSlot::new());
    let look = |voice, ms| room.desk.look(voice, Duration::from_millis(ms));
    phone.show.playing(plays("Song"));
    look(false, 0);
    look(false, 5_000);
    stream.show.playing(plays("Tune"));
    look(false, 5_100);
    // The assistant interrupts, and the stream carries on afterwards.
    look(true, 6_000);
    look(true, 6_400);
    assert_eq!(orders(&mut stream), [Order::GiveWay]);
    stream.show.playing(paused("Tune"));
    look(true, 6_500);
    look(false, 6_600);
    assert_eq!(orders(&mut stream), [Order::Play]);
    let news = room.news();
    let fronts: Vec<_> = (news.iter())
        .filter_map(|m| match m {
            ServerMsg::InFront(id) => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(fronts, ["phone", "stream"]);
}

#[test]
fn what_was_spoken_does_not_reach_everyone() {
    let room = Room::with("spoken", |_| SPOKEN.load(SeqCst));
    let mut stream = room.desk.join(&STREAM, MixerSlot::new());
    let mut phone = room.desk.join(&PHONE, MixerSlot::new());
    for spoken in [false, true] {
        SPOKEN.store(spoken, SeqCst);
        for id in ["stream", "phone"] {
            room.desk.order(Some(id), Order::Next, Asker::HomeAssistant);
        }
        let heard = orders(&mut stream) == [Order::Next];
        assert_eq!(heard, !spoken, "that is a rule of the service");
        assert_eq!(orders(&mut phone), [Order::Next]);
        room.desk.order(Some("stream"), Order::Next, Asker::Person);
        assert_eq!(orders(&mut stream), [Order::Next], "a button is a button");
    }
}

#[test]
fn a_follower_leaves_the_music_to_its_leader() {
    let mut room = Room::new("group");
    let mut stream = room.desk.join(&STREAM, MixerSlot::new());
    stream.show.playing(plays("Tune"));
    room.desk.look(false, Duration::ZERO);
    room.group.try_recv().unwrap();
    room.following.send(true).unwrap();
    room.desk.press();
    room.desk.order(None, Order::Next, Asker::Person);
    room.desk.order(Some("stream"), Order::Pause, Asker::Person);
    let words = std::iter::from_fn(|| match room.group.try_recv() {
        Ok(GroupCmd::AskLeader(word, Asker::Person)) => Some(word),
        _ => None,
    });
    assert_eq!(words.collect::<Vec<_>>(), ["playpause", "next", "pause"]);
    // It isn't a leader itself, so nobody else is asked on their behalf.
    room.desk.asked_by_follower("b", "playpause", Asker::Person);
    assert!(room.group.try_recv().is_err());
    assert_eq!(orders(&mut stream), []);

    // The other side of it.
    room.following.send(false).unwrap();
    for (word, order) in [
        ("playpause", Order::Pause),
        ("play", Order::Play),
        ("pause", Order::Pause),
        ("next", Order::Next),
        ("prev", Order::Previous),
    ] {
        room.desk.look(false, Duration::ZERO);
        room.desk.asked_by_follower("b", word, Asker::Person);
        assert_eq!(orders(&mut stream), [order], "{word}");
    }
    room.desk.asked_by_follower("b", "dance", Asker::Person);
    assert_eq!(orders(&mut stream), []);
}

#[test]
fn home_assistant_may_be_connected_to_any_speaker_of_a_group() {
    // Whether its "next" gets to a service of the leader by way of a follower.
    let arrives = |card: &'static Card, spoken| {
        let room = Room::new(&format!("ha-{}-{spoken}", card.id));
        let mut plug = room.desk.join(card, MixerSlot::new());
        if spoken {
            room.desk.asked_by_follower("b", "spoken", Asker::Person);
        }
        room.desk
            .asked_by_follower("b", "next", Asker::HomeAssistant);
        orders(&mut plug) == [Order::Next]
    };
    assert!(arrives(&STREAM, false) && arrives(&PHONE, false));
    assert!(!arrives(&STREAM, true), "that is a rule of the service");
    assert!(arrives(&PHONE, true));
}

#[test]
fn home_assistant_may_be_connected_to_all_speakers_of_a_group() {
    let room = Room::new("ha-all");
    let mut phone = room.desk.join(&PHONE, MixerSlot::new());
    let mut results = |heard: &[(&str, Order)], from| {
        for (by_way_of, order) in heard {
            match *by_way_of {
                "" => room.desk.order(None, *order, from),
                who => {
                    let word = leader_word(*order).unwrap();
                    room.desk.asked_by_follower(who, word, from);
                }
            }
        }
        orders(&mut phone)
    };
    let (ha, next) = (Asker::HomeAssistant, Order::Next);
    let once = [("", next), ("b", next), ("c", next)];
    assert_eq!(results(&once, ha), [next], "once, whoever hears it");
    let twice = [("b", next), ("", next), ("c", next)];
    assert_eq!(results(&twice, ha), [next], "and once more");
    let (play, pause) = (Order::Play, Order::Pause);
    let late = [("", play), ("", pause), ("b", play), ("b", pause)];
    assert_eq!(results(&late, ha), [play, pause]);
    assert_eq!(results(&once, Asker::Person), [next; 3], "three people");
}

#[test]
fn the_leader_hears_that_someone_has_spoken() {
    let asked = |room: &mut Room| {
        std::iter::from_fn(|| match room.group.try_recv() {
            Ok(GroupCmd::AskLeader(word, from)) => Some((word, from)),
            _ => None,
        })
        .collect::<Vec<_>>()
    };
    let (note, order) = (("spoken", Asker::Person), ("next", Asker::HomeAssistant));

    let mut quiet = Room::new("ha-quiet");
    quiet.following.send(true).unwrap();
    quiet.desk.look(false, Duration::ZERO);
    quiet.desk.order(None, Order::Next, Asker::HomeAssistant);
    assert_eq!(asked(&mut quiet), [order]);

    let mut spoken = Room::with("ha-speech", |_| true);
    spoken.desk.look(false, Duration::ZERO);
    assert_eq!(asked(&mut spoken), [], "it leads itself");
    spoken.following.send(true).unwrap();
    spoken.desk.look(false, Duration::ZERO);
    assert_eq!(asked(&mut spoken), [note], "Home Assistant may be there");
    spoken.desk.order(None, Order::Next, Asker::HomeAssistant);
    assert_eq!(asked(&mut spoken), [note, order], "in this order");
}

#[test]
fn a_service_with_its_own_speakers_stays_out_of_the_group() {
    crate::plugin::card::check(&MULTIROOM);
    let mut room = Room::new("alone");
    let multiroom = room.desk.join(&MULTIROOM, MixerSlot::new());
    room.change("multiroom", Change::POWER, Value::Switch(true))
        .unwrap();
    for playing in [plays("Song"), paused("Song")] {
        multiroom.show.playing(playing);
        room.desk.look(false, Duration::ZERO);
    }
    for expected in [true, false] {
        let told = room.group.try_recv();
        assert!(matches!(told, Ok(GroupCmd::PlaysAlone(on)) if on == expected));
    }
}

/// What the group was told since the last time: what starts, and what stops.
fn told(room: &mut Room) -> Vec<(String, bool)> {
    std::iter::from_fn(|| room.group.try_recv().ok())
        .filter_map(|told| match told {
            GroupCmd::LocalAudioStarted { source } => Some((source, true)),
            GroupCmd::LocalAudioStopped { source } => Some((source, false)),
            GroupCmd::PlaysAlone(on) => Some(("alone".into(), on)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_phone_that_had_to_make_way_no_longer_leads_the_group() {
    let mut room = Room::new("group-way");
    let phone = room.desk.join(&PHONE, MixerSlot::new());
    let multiroom = room.desk.join(&MULTIROOM, MixerSlot::new());
    room.change("multiroom", Change::POWER, Value::Switch(true))
        .unwrap();
    let look = |room: &mut Room, ms| {
        room.desk.look(false, Duration::from_millis(ms));
        told(room)
    };
    phone.show.playing(plays("Song"));
    look(&mut room, 0);
    look(&mut room, 5_000);
    // It takes a while to stop, or never does.
    multiroom.show.playing(plays("Tune"));
    let expected = [("phone".into(), false), ("alone".into(), true)];
    assert_eq!(look(&mut room, 5_100), expected);
    multiroom.show.playing(paused("Tune"));
    let expected = [("phone".into(), true), ("alone".into(), false)];
    assert_eq!(look(&mut room, 5_200), expected, "it is heard again");
}

#[test]
fn a_notification_does_not_stop_the_music_in_other_rooms() {
    // While another speaker leads, and while nobody does because each one plays for itself.
    for following in [true, false] {
        let mut room = Room::new(if following {
            "group-ding"
        } else {
            "group-ding-alone"
        });
        let phone = room.desk.join(&PHONE, MixerSlot::new());
        let look = |room: &mut Room, ms| {
            room.desk.look(false, Duration::from_millis(ms));
            told(room)
        };
        let brief = |title| Playing {
            may_be_brief: true,
            ..plays(title)
        };
        let starts = [("phone".to_string(), true)];
        let stops = [("phone".to_string(), false)];
        room.following.send(following).unwrap();
        phone.show.playing(brief("Ding"));
        assert_eq!(look(&mut room, 0), []);
        assert_eq!(look(&mut room, 4_900), []);
        phone.show.playing(paused("Ding"));
        assert_eq!(look(&mut room, 5_000), []);
        // It says that it plays, so nobody has to wait.
        phone.show.playing(plays("Song"));
        assert_eq!(look(&mut room, 5_100), starts);
        phone.show.playing(brief("Game"));
        assert_eq!(look(&mut room, 5_200), [], "it goes on");
        phone.show.playing(paused("Game"));
        assert_eq!(look(&mut room, 5_300), stops);
        // It says nothing, but it goes on for longer than any notification.
        phone.show.playing(brief("Film"));
        assert_eq!(look(&mut room, 6_000), []);
        assert_eq!(look(&mut room, 11_000), starts);
    }
}

#[test]
fn a_cover_that_is_no_picture_is_refused() {
    let png = b"\x89PNG\r\n\x1a\n and so on".to_vec();
    for odd in [&b""[..], b"\xff\xd8", b"<svg onload=alert(1)>", b"GIF89a"] {
        assert!(Cover::new(odd.to_vec()).is_none());
    }
    let mut huge = png.clone();
    huge.resize(Cover::LARGEST + 1, 0);
    assert!(Cover::new(huge).is_none());

    let room = Room::new("cover");
    let phone = room.desk.join(&PHONE, MixerSlot::new());
    assert!(room.desk.cover("phone").is_none() && room.desk.cover("nobody").is_none());
    let first = phone.show.cover(Cover::new(png.clone()));
    let kept = room.desk.cover("phone").unwrap();
    assert_eq!((kept.kind, &kept.bytes[..]), ("image/png", &png[..]));
    assert_ne!(
        phone.show.cover(Cover::new(png)),
        first,
        "or it isn't loaded"
    );
    assert_eq!(phone.show.cover(None), "");
    assert!(room.desk.cover("phone").is_none());
}

#[test]
fn nobody_can_fill_the_memory_with_names() {
    let mut room = Room::new("long");
    let phone = room.desk.join(&PHONE, MixerSlot::new());
    room.news();
    phone.show.playing(plays(&"la".repeat(500_000)));
    let news = serde_json::to_string(&room.news()).unwrap();
    assert!(news.len() < 5_000, "{}", news.len());
}

#[test]
fn pause_means_silence() {
    // Whether someone says what to pause or not, the phone must not come back.
    for (name, service) in [("pause", None), ("pause-front", Some("stream"))] {
        let room = Room::new(name);
        let mut stream = room.desk.join(&STREAM, MixerSlot::new());
        let mut phone = room.desk.join(&PHONE, MixerSlot::new());
        let look = |ms| room.desk.look(false, Duration::from_millis(ms));
        phone.show.playing(plays("Song"));
        look(0);
        look(5_000);
        stream.show.playing(plays("Tune"));
        look(6_000);
        look(10_900);
        room.desk.order(service, Order::Pause, Asker::Person);
        look(11_000); // neither has obeyed yet
        assert_eq!(orders(&mut phone), [Order::Pause], "asked only once");
        assert_eq!(orders(&mut stream), [Order::Pause]);
    }
}

#[test]
fn nothing_carries_on_that_should_not() {
    let interrupted = |name: &str| {
        let room = Room::new(name);
        let stream = room.desk.join(&STREAM, MixerSlot::new());
        stream.show.playing(plays("Tune"));
        room.desk.look(false, Duration::ZERO);
        room.desk.look(true, Duration::from_millis(1_000));
        room.desk.look(true, Duration::from_millis(1_400));
        (room, stream)
    };
    let done = |room: &Room, stream: &mut Plug| {
        stream.show.playing(paused("Tune"));
        room.desk.look(true, Duration::from_millis(1_500));
        room.desk.look(false, Duration::from_millis(1_600));
        orders(stream)
    };
    let (room, mut stream) = interrupted("carries-on");
    assert_eq!(done(&room, &mut stream), [Order::GiveWay, Order::Play]);

    let (room, mut stream) = interrupted("follows");
    room.following.send(true).unwrap();
    assert_eq!(done(&room, &mut stream), [Order::GiveWay]);

    let (room, mut stream) = interrupted("switched-off");
    room.change("stream", Change::POWER, Value::Switch(false))
        .unwrap();
    assert_eq!(done(&room, &mut stream), [Order::GiveWay]);

    let (room, mut stream) = interrupted("stopped");
    room.desk.press();
    assert_eq!(done(&room, &mut stream), [Order::GiveWay, Order::Pause]);
}

#[test]
fn what_runs_until_the_restart_can_still_be_paused() {
    let room = Room::new("until-restart");
    let mut phone = room.desk.join(&PHONE, MixerSlot::new());
    phone.show.playing(plays("Song"));
    room.change("phone", Change::POWER, Value::Switch(false))
        .unwrap();
    room.desk.order(None, Order::Pause, Asker::Person);
    assert_eq!(orders(&mut phone), [Order::Pause]);
}

#[test]
fn a_position_that_is_repeated_is_no_jump() {
    let mut room = Room::new("repeat");
    let phone = room.desk.join(&PHONE, MixerSlot::new());
    let mut nameless = plays("Phone");
    nameless.track.as_mut().unwrap().duration_ms = 0;
    phone.show.playing(nameless.clone());
    room.news();
    room.desk.now().seats[0].since -= Duration::from_secs(5);
    phone.show.playing(nameless);
    assert!(room.news().is_empty(), "nobody knows how long it is");
}

#[test]
fn what_is_switched_off_has_nothing_more_to_say() {
    let mut room = Room::new("off-at-once");
    let stream = room.desk.join(&STREAM, MixerSlot::new());
    stream.show.playing(plays("Tune"));
    room.news();
    room.change("stream", Change::POWER, Value::Switch(false))
        .unwrap();
    let said = |news: Vec<ServerMsg>| {
        let playing = news.into_iter().find_map(|m| match m {
            ServerMsg::Playing { playing, .. } => Some(*playing),
            _ => None,
        });
        playing.map(|p| p.prompt.title)
    };
    assert_eq!(said(room.news()).as_deref(), Some("Stream is off"));
    // It takes a moment to end.
    stream.show.playing(plays("Tune"));
    assert_eq!(said(room.news()), None);
    room.change("stream", Change::POWER, Value::Switch(true))
        .unwrap();
    stream.show.playing(plays("Tune"));
    assert_eq!(said(room.news()).as_deref(), Some(""));
}

#[test]
fn a_service_that_is_switched_off_is_not_in_front() {
    let mut room = Room::new("front");
    let _stream = room.desk.join(&STREAM, MixerSlot::new());
    let _phone = room.desk.join(&PHONE, MixerSlot::new());
    room.news();
    room.change("stream", Change::POWER, Value::Switch(false))
        .unwrap();
    assert_eq!(front(&room.news()), Some("phone"));
    room.change("stream", Change::POWER, Value::Switch(true))
        .unwrap();
    assert_eq!(front(&room.news()), Some("stream"));
}

#[test]
fn nothing_breaks_without_any_service() {
    let room = Room::new("empty");
    room.desk.press();
    room.desk.order(None, Order::Play, Asker::HomeAssistant);
    room.desk.order(Some("nobody"), Order::Play, Asker::Person);
    room.desk.look(true, Duration::ZERO);
    assert_eq!(room.desk.greeting().len(), 2);
}
