//! The whole assistant with a pretend Home Assistant, over real connections on this computer.

use super::ring::Light;
use super::*;
use crate::audio::microphone::tests::sound;
use crate::audio::mixer::MixerSlot;
use crate::audio::PERIOD_FRAMES;
use crate::esphome::Esphome;
use crate::plugin::desk::tests::Room;
use crate::subsystem::{Subsystem, SubsystemContext, SubsystemHealth};
use crate::wyoming::protocol::{read_event, write_event, WyomingEvent};
use crate::wyoming::Wyoming;
use encore_common::protocol::ServerMsg;
use encore_common::service::{Change, Value as SettingValue};
use serde_json::{json, Value};
use tokio::io::BufReader;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::broadcast;
use tokio::time::{sleep, timeout};

pub const WAIT: Duration = Duration::from_secs(5);
const MAC: &str = "aa:bb:cc:dd:ee:ff";

pub struct Speaker {
    pub room: Room,
    pub sound: Arc<MixerSlot>,
    pub microphone: Microphone,
    pub muted: Arc<AtomicBool>,
    pub ring: Ring,
    /// Whether the ring works.
    pub draws: Arc<AtomicBool>,
    pub top: Top,
    pub port: Arc<Mutex<Option<u16>>>,
    pub allowed: watch::Sender<Allowed>,
    _stop: broadcast::Sender<()>,
}

pub async fn eventually(what: &str, is_so: impl Fn() -> bool) {
    let start = Instant::now();
    while !is_so() {
        assert!(start.elapsed() < WAIT, "waited in vain: {what}");
        sleep(Duration::from_millis(2)).await;
    }
}

impl Speaker {
    pub fn new(name: &str) -> Speaker {
        Speaker::with(name, |c| {
            c.voice_mut().enabled = true;
            c.voice_mut().allowed_ip = "127.0.0.1".into();
        })
    }

    pub fn with(name: &str, configure: impl FnOnce(&mut EncoreConfigFile)) -> Speaker {
        let room = Room::new(&format!("voice-{name}"));
        let configure = |c: &mut EncoreConfigFile| {
            c.voice_mut().port = 0; // any that is free
            c.voice_mut().esphome_port = 0;
            c.voice_mut().protocol = VoiceConfig::WYOMING.into();
            configure(c);
        };
        room.file.0.change(configure).unwrap();
        let sound = MixerSlot::new();
        let (top, touches) = Top::new();
        let (microphone, ring) = (Microphone::default(), Ring::default());
        let (muted, port) = (Arc::<AtomicBool>::default(), Arc::<Mutex<_>>::default());
        let announced = port.clone();
        let way = |assistant| {
            let announced = announced.clone();
            Way {
                assistant,
                announce: Arc::new(move |shown| *lock(&announced) = shown.map(|(_, port)| port)),
            }
        };
        let allowed = watch::Sender::new(Allowed {
            key: Some(Key::random().unwrap()),
            address: Some(Ipv4Addr::LOCALHOST),
        });
        let parts = Parts {
            microphone: microphone.clone(),
            muted: muted.clone(),
            ring: ring.clone(),
            touches,
            esphome: way(Arc::new(Esphome {
                mac: || Some(MAC.into()),
            })),
            wyoming: way(Arc::new(Wyoming)),
            allowed: allowed.subscribe(),
        };
        let plug = room.desk.join(&CARD, sound.clone());
        let mut runner = plug.runner(|plug| Voice::new(plug, &room.file.0, parts));
        let (stop, shutdown) = broadcast::channel(1);
        let ctx = SubsystemContext {
            name: "voice",
            shutdown,
            health: Arc::new(SubsystemHealth::new()),
        };
        tokio::spawn(async move { runner.run(ctx).await });

        let draws = Arc::new(AtomicBool::new(true));
        let (paper, works) = (ring.clone(), draws.clone());
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_millis(5)).await;
                if works.load(Ordering::Relaxed) {
                    paper.drawn(paper.look().0.light);
                }
            }
        });
        Speaker {
            room,
            sound,
            microphone,
            muted,
            ring,
            draws,
            top,
            port,
            allowed,
            _stop: stop,
        }
    }

    pub fn light(&self) -> Light {
        self.ring.look().0.light
    }

    pub async fn shines(&self, light: Light) {
        eventually(&format!("{light:?}"), || self.light() == light).await;
        if matches!(light, Light::Armed | Light::Listening) {
            eventually("lit", || self.ring.is_lit()).await;
        }
    }

    pub async fn connect(&self) -> Client {
        eventually("open", || lock(&self.port).is_some()).await;
        let port = lock(&self.port).unwrap();
        let stream = TcpStream::connect((HERE, port)).await.unwrap();
        let (read, write) = stream.into_split();
        Client {
            read: BufReader::new(read),
            write,
        }
    }

    /// Home Assistant is connected and waits for the wake word.
    pub async fn armed(&self) -> Client {
        let mut client = self.connect().await;
        client.send("run-satellite", json!({})).await;
        client.is_asked_to_run("wake").await;
        client.send("detect", json!({})).await;
        self.shines(Light::Armed).await;
        client
    }

    /// Somebody speaks for 100 ms.
    pub fn speak(&self, loudness: i16) {
        for _ in 0..5 {
            self.microphone.hear(sound(&[loudness; 320]));
        }
    }

    /// What dashboards get to know.
    pub fn shown(&self) -> String {
        let greeting = self.room.desk.greeting().into_iter();
        let mut messages = greeting.map(|m| serde_json::from_str(&m).unwrap());
        let prompt = messages.find_map(|m| match m {
            ServerMsg::Playing { service, playing } if service == CARD.id => Some(playing.prompt),
            _ => None,
        });
        prompt.unwrap().title
    }

    /// Somebody has pressed the button for this address, and for no other one.
    pub fn confirm(&self, address: Option<&str>) {
        let address = address.map(|text| text.parse().unwrap());
        self.allowed
            .send_modify(|allowed| allowed.address = address);
    }

    pub fn change(&self, key: &str, value: SettingValue) {
        let key = key.into();
        self.room
            .desk
            .change("voice", Change { key, value })
            .unwrap();
    }
}

pub struct Client {
    read: BufReader<OwnedReadHalf>,
    write: OwnedWriteHalf,
}

impl Client {
    async fn send(&mut self, kind: &str, data: Value) {
        let event = WyomingEvent::new(kind, data);
        write_event(&mut self.write, &event).await.unwrap();
    }

    /// The next event, or `None` once the speaker has hung up.
    async fn next(&mut self) -> Option<WyomingEvent> {
        let next = timeout(WAIT, read_event(&mut self.read)).await;
        next.expect("neither an answer nor the end").unwrap_or(None)
    }

    /// The next event that isn't sound.
    async fn expect(&mut self, kind: &str) -> WyomingEvent {
        loop {
            let event = self.next().await;
            let event = event.unwrap_or_else(|| panic!("hung up instead of {kind}"));
            if event.event_type != "audio-chunk" {
                assert_eq!(event.event_type, kind);
                return event;
            }
        }
    }

    async fn is_asked_to_run(&mut self, stage: &str) {
        let mut event = self.expect_any().await;
        if event.event_type == "audio-stop" {
            event = self.expect_any().await; // the last run ends first
        }
        assert_eq!(event.event_type, "run-pipeline");
        assert_eq!(event.data["start_stage"], stage);
        assert_eq!(event.data["restart_on_end"], false);
        self.expect("audio-start").await;
    }

    async fn expect_any(&mut self) -> WyomingEvent {
        loop {
            let event = self.next().await.expect("hung up");
            if event.event_type != "audio-chunk" {
                return event;
            }
        }
    }

    /// The loudest sample of the next sound.
    async fn hears(&mut self) -> i16 {
        let event = self.next().await.unwrap();
        assert_eq!(event.event_type, "audio-chunk");
        let samples = event.payload.chunks_exact(2);
        samples
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .max()
            .unwrap()
    }

    /// Nothing comes for a moment.
    async fn hears_nothing(&mut self) {
        let next = timeout(Duration::from_millis(150), read_event(&mut self.read)).await;
        assert!(next.is_err(), "{next:?}");
    }

    /// Says something that takes this long.
    async fn answer(&mut self, ms: usize) {
        self.send(
            "audio-start",
            json!({ "rate": 16_000, "width": 2, "channels": 1 }),
        )
        .await;
        let sound = 9_000i16.to_le_bytes().repeat(16 * ms);
        for piece in sound.chunks(2_048) {
            let event = WyomingEvent::with_payload("audio-chunk", json!({}), piece.to_vec());
            write_event(&mut self.write, &event).await.unwrap();
        }
        self.send("audio-stop", json!({})).await;
    }
}

/// Plays what waits, faster than a real speaker.
pub fn play(sound: &Arc<MixerSlot>) -> Arc<AtomicBool> {
    let (sound, heard) = (sound.clone(), Arc::<AtomicBool>::default());
    let was_heard = heard.clone();
    tokio::spawn(async move {
        loop {
            sleep(Duration::from_millis(1)).await;
            let mut period = vec![0; PERIOD_FRAMES as usize * 2];
            if sound.is_active() && sound.available() >= period.len() {
                sound.read_add(&mut period);
                was_heard.fetch_or(period.contains(&(9_000 << 16)), Ordering::Relaxed);
            }
        }
    });
    heard
}

#[test]
fn the_card_is_in_order() {
    crate::plugin::card::check(&CARD);
    assert!(CARD.describe(&EncoreConfigFile::default()).is_assistant);
}

#[tokio::test]
async fn nothing_is_open_without_an_address() {
    for address in ["", "home.local", "0.0.0.0", "192.168.1.0/24"] {
        let speaker = Speaker::with("closed", |c| {
            c.voice_mut().enabled = true;
            c.voice_mut().allowed_ip = address.into();
        });
        eventually("a hint", || speaker.shown() == "One more step").await;
        assert!(lock(&speaker.port).is_none(), "{address:?}");
        speaker.change("allowed_ip", SettingValue::Choice("127.0.0.1".into()));
        speaker.armed().await;
    }
    let off = Speaker::with("off", |c| c.voice_mut().allowed_ip = "127.0.0.1".into());
    sleep(Duration::from_millis(100)).await;
    assert!(lock(&off.port).is_none() && !off.microphone.is_needed());
    assert_eq!(off.shown(), "Voice assistant is off");
}

/// Every way to change the settings, as somebody would use it who isn't at the speaker.
#[tokio::test]
async fn settings_alone_open_nothing() {
    let theirs = |config: &mut EncoreConfigFile, section: &str| {
        let voice =
            json!({ "enabled": true, "protocol": "wyoming", "port": 0, "allowed_ip": "127.0.0.1" });
        let mut new: EncoreConfigFile = serde_json::from_value(json!({ section: voice })).unwrap();
        new.keep_voice(config.voice_section.as_ref());
        *config = new;
    };
    let on_the_page = |speaker: &Speaker| {
        for (key, value) in [("protocol", "wyoming"), ("allowed_ip", "127.0.0.1")] {
            speaker.change(key, SettingValue::Choice(value.into()));
        }
        speaker.change(Change::POWER, SettingValue::Switch(true));
    };
    let ways: [&dyn Fn(&Speaker); 4] = [
        &on_the_page,
        &|speaker| (speaker.room.file.0.replace(|c| theirs(c, "voice"))).unwrap(),
        &|speaker| (speaker.room.file.0.replace(|c| theirs(c, "wyoming"))).unwrap(),
        &|speaker| (speaker.room.file.0.change(|c| theirs(c, "voice"))).unwrap(),
    ];
    for (i, way) in ways.into_iter().enumerate() {
        // Nobody has ever used voice here, or it is another address that may listen.
        for confirmed in [None, Some("192.168.1.10")] {
            let speaker = Speaker::with(&format!("theirs-{i}"), |c| {
                // The old section doesn't know the choice, so it can't switch away from ESPHome.
                if i != 2 {
                    c.voice_mut().protocol = VoiceConfig::ESPHOME.into();
                }
            });
            speaker.confirm(confirmed);
            way(&speaker);
            eventually("a hint", || speaker.shown() == "One more step").await;
            sleep(Duration::from_millis(50)).await;
            assert!(lock(&speaker.port).is_none(), "{i} {confirmed:?}");
            assert!(!speaker.microphone.is_needed());
            speaker.confirm(Some("127.0.0.1"));
            speaker.armed().await;
        }
    }
}

#[tokio::test]
async fn another_address_ends_the_connection_until_it_is_confirmed() {
    let speaker = Speaker::new("another");
    let mut client = speaker.armed().await;
    // The same address again changes nothing.
    speaker.confirm(Some("127.0.0.1"));
    speaker.change("allowed_ip", SettingValue::Choice("192.0.2.1".into()));
    while client.next().await.is_some() {}
    eventually("closed", || speaker.shown() == "One more step").await;
    assert!(lock(&speaker.port).is_none() && !speaker.microphone.is_needed());

    // The one that was confirmed is still the right one.
    speaker.change("allowed_ip", SettingValue::Choice("127.0.0.1".into()));
    let mut client = speaker.armed().await;
    // A factory reset, or a new key.
    speaker.confirm(None);
    while client.next().await.is_some() {}
    eventually("closed", || lock(&speaker.port).is_none()).await;
}

#[tokio::test]
async fn a_press_confirms_what_it_was_asked_for_and_not_what_the_settings_say_by_then() {
    let access = access::tests::store("voice");
    let speaker = Speaker::with("press", |c| {
        c.voice_mut().enabled = true;
        c.voice_mut().allowed_ip = "192.168.1.10".into();
    });
    let (mut confirmed, tell) = (access.follow(), speaker.allowed.clone());
    speaker.confirm(None);
    tokio::spawn(async move {
        while confirmed.changed().await.is_ok() {
            tell.send_replace(confirmed.borrow_and_update().clone());
        }
    });
    let home = access::Wish::Address(access::tests::HOME);
    let id = access.ask(home).unwrap().unwrap();
    speaker.change("allowed_ip", SettingValue::Choice("127.0.0.1".into()));
    access::tests::press(&access);
    access::tests::done(&access, &id).await;
    eventually("confirmed", || {
        speaker.allowed.borrow().address == Some(access::tests::HOME)
    })
    .await;
    sleep(Duration::from_millis(50)).await;
    assert!(lock(&speaker.port).is_none(), "that isn't what was shown");
    speaker.change("allowed_ip", SettingValue::Choice("192.168.1.10".into()));
    eventually("open", || lock(&speaker.port).is_some()).await;
}

#[test]
fn the_card_asks_for_a_confirmation_only_if_it_helps() {
    let asks = |protocol: &str, address: &str| {
        let mut config = EncoreConfigFile::default();
        config.voice_mut().protocol = protocol.into();
        config.voice_mut().allowed_ip = address.into();
        let settings = CARD.describe(&config).settings.into_iter();
        let mut settings = settings.map(|setting| setting.control);
        settings.find_map(|control| match control {
            encore_common::service::Control::Confirm { address } => Some(address),
            _ => None,
        })
    };
    let home = Some("192.168.1.10".to_string());
    assert_eq!(asks(VoiceConfig::WYOMING, " 192.168.1.10 "), home);
    assert_eq!(asks(VoiceConfig::WYOMING, ""), None);
    assert_eq!(asks(VoiceConfig::WYOMING, "home.local"), None);
    assert_eq!(asks(VoiceConfig::ESPHOME, "192.168.1.10"), None);
}

#[tokio::test]
async fn others_get_no_answer() {
    let speaker = Speaker::with("others", |c| {
        c.voice_mut().enabled = true;
        c.voice_mut().allowed_ip = "192.0.2.1".into();
    });
    speaker.confirm(Some("192.0.2.1"));
    let mut client = speaker.connect().await;
    let describe = WyomingEvent::new("describe", json!({}));
    write_event(&mut client.write, &describe).await.ok();
    assert!(client.next().await.is_none());
}

#[tokio::test]
async fn a_question_and_its_answer() {
    let speaker = Speaker::new("question");
    let heard = play(&speaker.sound);
    let mut client = speaker.connect().await;
    client.send("describe", json!({})).await;
    assert_eq!(
        client.expect("info").await.data["satellite"]["installed"],
        true
    );
    assert!(!speaker.microphone.is_needed(), "it only looks around");
    assert_eq!(speaker.shown(), "Waiting for Home Assistant");
    drop(client);

    let mut client = speaker.armed().await;
    assert_eq!(speaker.shown(), "Ready for the wake word");
    // Quiet stays here. The beginning of the first word isn't lost.
    speaker.speak(50);
    client.hears_nothing().await;
    speaker.speak(5_000);
    let first = client.next().await.unwrap().payload;
    assert_eq!(first[..2], 50i16.to_le_bytes());
    assert_eq!(first[first.len() - 2..], 5_000i16.to_le_bytes());

    client
        .send("detection", json!({ "name": "computer" }))
        .await;
    speaker.shines(Light::Listening).await;
    assert!(speaker.sound.is_duck_requested() && speaker.sound.is_active());
    assert!(was_used_within(WAIT));
    client
        .send("transcript", json!({ "text": "my secret" }))
        .await;
    speaker.shines(Light::Thinking).await;
    speaker.speak(5_000);
    client.answer(300).await;
    speaker.shines(Light::Speaking).await;
    assert!(!heard.load(Ordering::Relaxed) || speaker.sound.is_active());
    client.expect("played").await;
    assert!(heard.load(Ordering::Relaxed));
    client.is_asked_to_run("wake").await;
    assert!(!speaker.sound.is_active() && !speaker.sound.is_duck_requested());
    let all = speaker.room.desk.greeting().concat();
    assert!(!all.contains("secret") && !all.contains("computer"));
}

#[tokio::test]
async fn speech_only_leaves_while_the_ring_shows_it() {
    let speaker = Speaker::new("dark");
    let mut client = speaker.armed().await;
    speaker.draws.store(false, Ordering::Relaxed);
    eventually("dark", || !speaker.ring.is_lit()).await;
    speaker.speak(9_999);
    client.hears_nothing().await;
    speaker.draws.store(true, Ordering::Relaxed);
    eventually("lit", || speaker.ring.is_lit()).await;
    speaker.speak(5_000);
    assert_eq!(
        client.hears().await,
        5_000,
        "what was said in the dark is gone"
    );
}

#[tokio::test]
async fn what_is_said_while_it_thinks_or_speaks_never_goes_out() {
    let speaker = Speaker::new("meanwhile");
    let _heard = play(&speaker.sound);
    let mut client = speaker.armed().await;
    client.send("detection", json!({})).await;
    speaker.shines(Light::Listening).await;
    client.send("transcript", json!({ "text": "x" })).await;
    speaker.shines(Light::Thinking).await;
    speaker.speak(9_999);
    client.hears_nothing().await;

    client.answer(500).await;
    speaker.shines(Light::Speaking).await;
    speaker.speak(9_999);
    client.hears_nothing().await;

    client.expect("played").await;
    client.is_asked_to_run("wake").await;
    speaker.speak(9_999); // it isn't ready yet
    client.hears_nothing().await;
    client.send("detect", json!({})).await;
    speaker.shines(Light::Armed).await;
    for _ in 0..5 {
        speaker.speak(5_000);
        assert_eq!(client.hears().await, 5_000, "that was from before");
    }
}

#[tokio::test]
async fn it_is_quiet_while_the_microphones_are_off() {
    let speaker = Speaker::new("muted");
    let mut client = speaker.armed().await;
    assert!(speaker.microphone.is_needed());
    speaker.muted.store(true, Ordering::Release);
    eventually("off", || !speaker.microphone.is_needed()).await;
    speaker.shines(Light::Dark).await;
    assert_eq!(speaker.shown(), "The microphones are off");
    speaker.speak(9_999);
    client.hears_nothing().await;
    speaker.muted.store(false, Ordering::Release);
    speaker.shines(Light::Armed).await;
    speaker.speak(5_000);
    assert_eq!(client.hears().await, 5_000);
}

#[test]
fn what_waited_for_too_long_stays_here() {
    let open = Arc::new(AtomicBool::new(true));
    let speech = |open: &Arc<AtomicBool>| Speech {
        bytes: vec![1],
        open: open.clone(),
    };
    let (first, second) = (speech(&open), speech(&open));
    assert_eq!(first.take(), Some(vec![1]));
    open.store(false, Ordering::Release);
    assert_eq!(second.take(), None);
}

#[tokio::test]
async fn a_run_that_has_ended_in_secret_begins_anew() {
    let speaker = Speaker::new("renewed");
    let mut client = speaker.armed().await;
    for _ in 0..2 {
        client.is_asked_to_run("wake").await;
        assert_eq!(speaker.light(), Light::Armed, "nobody notices");
        client.send("detect", json!({})).await;
    }
    speaker.speak(5_000);
    assert_eq!(client.hears().await, 5_000);
    assert_eq!(client.hears().await, 5_000);
    client.send("detection", json!({})).await;
    speaker.shines(Light::Listening).await;
    client.hears_nothing().await;
    sleep(Duration::from_millis(1_500)).await;
    client.hears_nothing().await; // not while somebody talks to it
}

#[tokio::test]
async fn an_answer_that_breaks_off_isnt_waited_for() {
    let speaker = Speaker::new("broken-off");
    let _heard = play(&speaker.sound);
    let mut client = speaker.armed().await;
    let format = json!({ "rate": 16_000, "width": 2, "channels": 1 });
    client.send("audio-start", format).await;
    let some = WyomingEvent::with_payload("audio-chunk", json!({}), vec![9; 2_048]);
    write_event(&mut client.write, &some).await.unwrap();
    speaker.shines(Light::Speaking).await;
    client.expect("played").await;
    client.is_asked_to_run("wake").await;
}

#[tokio::test]
async fn the_button_starts_and_stops_it() {
    let speaker = Speaker::new("button");
    let heard = play(&speaker.sound);
    let mut client = speaker.armed().await;
    assert!(
        !speaker.top.tap(),
        "it isn't busy, so that is for the music"
    );
    speaker.top.press();
    client.is_asked_to_run("asr").await;
    speaker.shines(Light::Listening).await;
    // Everything goes out now, however quiet.
    speaker.speak(50);
    assert_eq!(client.hears().await, 50);

    client.answer(60_000).await;
    speaker.shines(Light::Speaking).await;
    eventually("heard", || heard.load(Ordering::Relaxed)).await;
    assert!(speaker.top.tap());
    client.expect("played").await;
    client.is_asked_to_run("wake").await;
    client.send("detect", json!({})).await;
    speaker.shines(Light::Armed).await;

    // What was said already can only be stopped by hanging up.
    speaker.top.press();
    client.is_asked_to_run("asr").await;
    client.send("voice-stopped", json!({})).await;
    speaker.shines(Light::Thinking).await;
    assert!(speaker.top.tap());
    while client.next().await.is_some() {}
    speaker.armed().await;
}

#[tokio::test]
async fn without_a_wake_word_only_the_button_listens() {
    let speaker = Speaker::new("no-wake-word");
    let mut client = speaker.connect().await;
    client.send("run-satellite", json!({})).await;
    client.is_asked_to_run("wake").await;
    let error = json!({ "code": "wake-engine-missing", "text": "No wake word engine" });
    client.send("error", error).await;
    eventually("ready", || speaker.shown() == "Ready").await;
    // Home Assistant can't change that by itself.
    for kind in ["detection", "transcribe", "voice-stopped", "transcript"] {
        client.send(kind, json!({})).await;
    }
    client.send("ping", json!({ "text": "x" })).await;
    assert_eq!(client.expect("pong").await.data["text"], "x");
    assert!(!speaker.microphone.is_needed() && speaker.light() == Light::Dark);
    speaker.top.press();
    client.is_asked_to_run("asr").await;
    eventually("on", || speaker.microphone.is_needed()).await;
}

#[tokio::test]
async fn a_timer_rings_until_someone_touches_it() {
    let speaker = Speaker::new("timer");
    let mut client = speaker.armed().await;
    client
        .send("timer-cancelled", json!({ "id": "other" }))
        .await;
    client.send("timer-finished", json!({ "id": "tea" })).await;
    speaker.shines(Light::Ringing).await;
    eventually("the bell", || speaker.sound.available() > 0).await;
    assert!(speaker.top.tap());
    speaker.shines(Light::Armed).await;
    client.send("timer-finished", json!({ "id": "eggs" })).await;
    speaker.shines(Light::Ringing).await;
    client
        .send("timer-cancelled", json!({ "id": "eggs" }))
        .await;
    speaker.shines(Light::Armed).await;
    // It still waits for the wake word, so nobody has to ask for that again.
    speaker.speak(5_000);
    assert_eq!(client.hears().await, 5_000);
}

#[tokio::test]
async fn silent_devices_keep_nobody_out() {
    let speaker = Speaker::new("silent");
    let mut silent = [speaker.connect().await, speaker.connect().await];
    let mut client = speaker.armed().await;
    for one in &mut silent {
        assert!(one.next().await.is_none(), "it had time enough");
    }
    // Home Assistant has lost its connection, but nobody has noticed.
    let mut again = speaker.armed().await;
    while client.next().await.is_some() {}
    speaker.speak(5_000);
    assert_eq!(again.hears().await, 5_000);
    // Now it is gone without a word.
    again.send("ping", json!({})).await;
    eventually("gone", || !speaker.microphone.is_needed()).await;
    assert_eq!(
        (speaker.light(), &*speaker.shown()),
        (Light::Dark, "Waiting for Home Assistant")
    );
}

#[tokio::test]
async fn settings_take_effect_at_once() {
    let speaker = Speaker::new("settings");
    let mut client = speaker.armed().await;
    speaker.change("ring", SettingValue::Choice("classic".into()));
    eventually("classic", || speaker.ring.look().0.classic).await;
    speaker.change("only_speech", SettingValue::Switch(false));
    let start = Instant::now();
    while timeout(Duration::from_millis(20), read_event(&mut client.read))
        .await
        .is_err()
    {
        assert!(start.elapsed() < WAIT, "quiet sound still stays here");
        speaker.speak(50);
    }

    speaker.change("allowed_ip", SettingValue::Choice(String::new()));
    while client.next().await.is_some() {}
    eventually("closed", || lock(&speaker.port).is_none()).await;
    assert!(!speaker.microphone.is_needed() && speaker.light() == Light::Dark);

    speaker.change("allowed_ip", SettingValue::Choice("127.0.0.1".into()));
    let mut client = speaker.armed().await;
    speaker.change(Change::POWER, SettingValue::Switch(false));
    while client.next().await.is_some() {}
    eventually("off", || speaker.shown() == "Voice assistant is off").await;
    assert!(lock(&speaker.port).is_none() && !speaker.microphone.is_needed());
}

/// Home Assistant's own library decides what is right here.
///
/// `make test-voice` installs it and runs this.
#[tokio::test]
#[ignore = "needs Python with the library"]
async fn interop_with_the_library_of_home_assistant() {
    let speaker = Speaker::with("interop", |c| {
        c.device.name = "Kitchen".into();
        c.voice_mut().enabled = true;
        c.voice_mut().allowed_ip = "127.0.0.1".into();
    });
    let _heard = play(&speaker.sound);
    eventually("open", || lock(&speaker.port).is_some()).await;
    let port = lock(&speaker.port).unwrap();
    let microphone = speaker.microphone.clone();
    tokio::spawn(async move {
        loop {
            microphone.hear(sound(&[5_000; 320]));
            sleep(Duration::from_millis(20)).await;
        }
    });
    let python = std::env::var("PYTHON").unwrap_or("python3".into());
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/src/voice/tests/interop.py");
    let talk = tokio::process::Command::new(python)
        .args([script, &port.to_string()])
        .kill_on_drop(true)
        .output();
    let talk = timeout(Duration::from_secs(60), talk).await;
    let talk = talk.expect("it takes too long").unwrap();
    let (out, err) = (talk.stdout, String::from_utf8_lossy(&talk.stderr));
    assert!(talk.status.success() && out.starts_with(b"done"), "{err}");
}
