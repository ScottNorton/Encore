//! The whole plugin with a pretend server, over real connections on this computer.

use super::host::{goes_first, BETWEEN_SAVES, MOST_AT_DOOR, MOST_FROM_ONE_ADDRESS};
use super::noise::{compute_psk_id, NoiseDecryptor, NoiseEncryptor, TestInitiator, SENTINEL_PSK};
use super::protocol::*;
use super::*;
use crate::audio::mixer::{mix, MixerSlot, Rhythm, PERIOD_TIME, TO_THE_EAR};
use crate::audio::PERIOD_FRAMES;
use crate::plugin::desk::tests::{Room, STREAM};
use crate::plugin::desk::{Asker, Referee};
use crate::subsystem::{Subsystem, SubsystemContext, SubsystemHealth};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use encore_common::protocol::ServerMsg;
use encore_common::service::{Change, Order, Playing, Repeat, Value as SettingValue};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::sync::Mutex;
use std::time::Duration;
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::{interval, sleep, timeout, Instant};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error, Message};
use tokio_tungstenite::{client_async, WebSocketStream};

mod interop;

/// What was heard since the beginning, as levels and when they began.
type Heard = Arc<Mutex<Vec<(i32, Instant)>>>;

/// The speaker, as far as Sendspin is concerned.
struct Speaker {
    room: Room,
    sound: Arc<MixerSlot>,
    heard: Heard,
    /// The name and the port that it is announced with.
    announced: Arc<Mutex<Option<(String, u16)>>>,
    stop: broadcast::Sender<()>,
    life: JoinHandle<()>,
    key: PathBuf,
}

async fn eventually<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let limit = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < limit, "waited in vain: {what}");
        sleep(Duration::from_millis(5)).await;
    }
}

impl Speaker {
    /// Switched on, and guests are welcome.
    fn new(name: &str) -> Speaker {
        Speaker::with(name, |c| {
            (c.sendspin.enabled, c.sendspin.unpaired_access) = (true, true);
        })
    }

    fn with(name: &str, configure: impl FnOnce(&mut EncoreConfigFile)) -> Speaker {
        let room = Room::new(&format!("sendspin-{name}"));
        let configure = |c: &mut EncoreConfigFile| {
            c.device.name = "Kitchen".into();
            c.sendspin.port = 0; // any that is free
            configure(c);
        };
        room.file.0.change(configure).unwrap();
        let sound = MixerSlot::new();
        let announced = Arc::<Mutex<_>>::default();
        let key = format!("encore-sendspin-{name}-{}", std::process::id());
        let key = std::env::temp_dir().join(key);
        let mut runner = room.desk.join(&CARD, sound.clone()).runner(|plug| {
            let announced = announced.clone();
            let announce: Announce = Arc::new(move |shown| {
                *announced.lock().unwrap() = shown.map(|(name, port)| (name.to_string(), port));
            });
            Sendspin::new(plug, room.file.0.clone(), key.clone(), announce)
        });
        let (stop, _) = broadcast::channel(1);
        let context = || SubsystemContext {
            name: "sendspin",
            shutdown: stop.subscribe(),
            health: Arc::new(SubsystemHealth::new()),
        };
        let (ctx, ctx_referee) = (context(), context());
        let life = tokio::spawn(async move { runner.run(ctx).await.unwrap() });
        let mut referee = Referee {
            desk: room.desk.clone(),
            voice: MixerSlot::new(),
        };
        tokio::spawn(async move { referee.run(ctx_referee).await });
        let heard = Heard::default();
        tokio::spawn(be_the_mixer(sound.clone(), heard.clone()));
        Speaker {
            room,
            sound,
            heard,
            announced,
            stop,
            life,
            key,
        }
    }

    async fn port(&self) -> u16 {
        let port = || {
            self.announced
                .lock()
                .unwrap()
                .as_ref()
                .map(|(_, port)| *port)
        };
        eventually("the speaker is announced", port).await
    }

    fn shown(&self) -> Playing {
        let greeting = self.room.desk.greeting().into_iter();
        let mut messages = greeting.map(|m| serde_json::from_str(&m).unwrap());
        messages
            .find_map(|m| match m {
                ServerMsg::Playing { service, playing } if service == CARD.id => Some(*playing),
                _ => None,
            })
            .unwrap()
    }

    /// Waits until it shows this.
    async fn shows(&self, what: &str, is_it: impl Fn(&Playing) -> bool) -> Playing {
        eventually(what, || Some(self.shown()).filter(&is_it)).await
    }

    fn switch(&self, key: &str, on: bool) {
        let (key, value) = (key.into(), SettingValue::Switch(on));
        self.room
            .desk
            .change(CARD.id, Change { key, value })
            .unwrap();
    }

    fn order(&self, order: Order) {
        self.room.desk.order(Some(CARD.id), order, Asker::Person);
    }

    fn setting<T>(&self, get: impl Fn(&EncoreConfigFile) -> T) -> T {
        get(&self.room.file.0.read())
    }

    /// Waits for sound of this level. Returns when it was heard for the first time.
    async fn hears(&self, level: i32) -> Instant {
        let first = || {
            let heard = self.heard.lock().unwrap();
            heard.iter().find(|(l, _)| *l == level).map(|(_, at)| *at)
        };
        eventually(&format!("sound of level {level}"), first).await
    }

    async fn leave(self) {
        self.stop.send(()).unwrap();
        let ended = timeout(Duration::from_secs(5), self.life).await;
        ended.expect("doesn't stop in time").unwrap();
        assert!(self.announced.lock().unwrap().is_none());
        assert!(!self.sound.is_active());
        std::fs::remove_file(&self.key).unwrap();
    }
}

/// Takes the sound as fast as it is heard.
async fn be_the_mixer(slot: Arc<MixerSlot>, heard: Heard) {
    let (mut every, mut rhythm) = (interval(PERIOD_TIME), Rhythm::default());
    let mut last = 0;
    loop {
        every.tick().await;
        // The sound card takes silence until it is full.
        let due = loop {
            if let Some(due) = rhythm.come(std::time::Instant::now()) {
                break due;
            }
        };
        let mut out = [0; PERIOD_FRAMES as usize * 2];
        mix(std::slice::from_ref(&slot), 0, &mut out);
        slot.mark(Some(due));
        for (i, sample) in out.iter().enumerate().step_by(2) {
            if last != sample >> 16 {
                last = sample >> 16;
                let after = TO_THE_EAR + PERIOD_TIME * i as u32 / out.len() as u32;
                heard.lock().unwrap().push((last, (due + after).into()));
            }
        }
    }
}

type Wire = WebSocketStream<TcpStream>;

async fn knock(port: u16, path: &str, origin: Option<&str>) -> Result<Wire, Error> {
    let stream = TcpStream::connect(("127.0.0.1", port)).await?;
    knock_with(stream, path, origin).await
}

async fn knock_with(stream: TcpStream, path: &str, origin: Option<&str>) -> Result<Wire, Error> {
    let mut request = format!("ws://speaker{path}").into_client_request()?;
    if let Some(origin) = origin {
        let headers = request.headers_mut();
        headers.insert("Origin", origin.parse().unwrap());
    }
    Ok(client_async(request, stream).await?.0)
}

/// Connects from another address of this computer, as if it were another one.
async fn come_from(last: u8, port: u16) -> TcpStream {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind(([127, 0, 0, last], 0).into()).unwrap();
    socket.connect(([127, 0, 0, 1], port).into()).await.unwrap()
}

/// How loud its sound is.
const LEVEL: i32 = 0x1234;

/// A pretend Music Assistant.
struct Server {
    wire: Wire,
    encryptor: NoiseEncryptor,
    decryptor: NoiseDecryptor,
    hash: [u8; 32],
    speaker_key: [u8; 32],
    identity: Identity,
    started: Instant,
    hello: Value,
}

impl Server {
    /// Goes as far as the speaker's hello.
    async fn connect(port: u16, identity: &Identity) -> Server {
        Server::connect_from(1, port, identity).await
    }

    async fn connect_from(last: u8, port: u16, identity: &Identity) -> Server {
        let stream = come_from(last, port).await;
        let mut wire = knock_with(stream, link::PATH, None).await.unwrap();
        let (init, speaker_key) = read_init(&mut wire).await;
        let answer = json!({ "type": "server/init",
            "payload": { "server_id": identity.client_id(), "version": 1 } });
        let answer = answer.to_string();
        wire.send(Message::text(answer.clone())).await.unwrap();
        let mut noise = initiator(identity, speaker_key, &[init, answer].concat().into_bytes());
        wire.send(Message::text(first_message(&mut noise).to_string()))
            .await
            .unwrap();
        let second: Value = serde_json::from_str(&read_text(&mut wire).await).unwrap();
        let (_, hash, encryptor, decryptor) = noise.read_message2(&bytes_in(&second)).unwrap();
        let mut server = Server {
            wire,
            encryptor,
            decryptor,
            hash,
            speaker_key,
            identity: identity.clone(),
            started: Instant::now(),
            hello: Value::Null,
        };
        server
            .say("server/hello", json!({ "name": "Living\nroom server" }))
            .await;
        server.hello = server.next().await.unwrap();
        server
    }

    /// The same, and says that it wants to play.
    async fn join(port: u16, identity: &Identity) -> Server {
        let mut server = Server::connect(port, identity).await;
        server.activate(&["playback"], &ROLES).await;
        server.expect("client/state").await;
        server
    }

    async fn activate(&mut self, activities: &[&str], roles: &[&str]) {
        let wants = json!({ "activities": activities, "active_roles": roles });
        self.say("server/activate", wants).await;
    }

    fn now(&self) -> i64 {
        50_000_000 + self.started.elapsed().as_micros() as i64
    }

    async fn say(&mut self, kind: &str, payload: Value) {
        let message = json!({ "type": kind, "payload": payload }).to_string();
        self.send(BIN_TYPE_JSON, message.as_bytes()).await;
    }

    async fn send(&mut self, kind: u8, data: &[u8]) {
        for frame in self.encryptor.seal(kind, data).unwrap() {
            // The speaker may have had enough of it.
            let _ = self.wire.send(Message::binary(frame)).await;
        }
    }

    /// The next thing that the speaker says. Tells it the time on the way.
    async fn next(&mut self) -> Option<Value> {
        loop {
            let frame = match self.wire.next().await? {
                Ok(Message::Binary(frame)) => frame,
                Ok(_) => continue, // which also says goodbye, if the speaker does
                Err(_) => return None,
            };
            let got = self.now();
            let plain = self.decryptor.open(&frame).unwrap().unwrap();
            assert_eq!(plain[0], BIN_TYPE_JSON);
            let message: Value = serde_json::from_slice(&plain[1..]).unwrap();
            if message["type"] != "client/time" {
                return Some(message);
            }
            sleep(Duration::from_millis(1)).await; // or the way there takes no time at all
            let time = json!({
                "client_transmitted": message["payload"]["client_transmitted"],
                "server_received": got, "server_transmitted": self.now(),
            });
            self.say("server/time", time).await;
        }
    }

    /// Waits for a message of this kind.
    async fn expect(&mut self, kind: &str) -> Value {
        let wait = async {
            while let Some(message) = self.next().await {
                if message["type"] == kind {
                    return message["payload"].clone();
                }
            }
            panic!("it hung up instead of {kind}")
        };
        let answer = timeout(Duration::from_secs(10), wait).await;
        answer.unwrap_or_else(|_| panic!("waited in vain for {kind}"))
    }

    /// The command that the speaker sends to the group.
    async fn command(&mut self) -> Value {
        self.expect("client/command").await["controller"].clone()
    }

    /// The speaker hangs up, with this reason or without any.
    async fn is_sent_away(&mut self, reason: Option<&str>) {
        let mut said = None;
        let wait = async {
            while let Some(message) = self.next().await {
                if message["type"] == "client/goodbye" {
                    said = message["payload"]["reason"].as_str().map(String::from);
                }
            }
        };
        let over = timeout(Duration::from_secs(10), wait).await;
        assert!(over.is_ok(), "the speaker doesn't hang up");
        assert_eq!(said.as_deref(), reason);
    }

    async fn group(&mut self, id: char, state: &str) {
        let group = json!({ "playback_state": state, "group_name": "Downstairs",
            "group_id": id.to_string().repeat(43) });
        self.say("group/update", group).await;
    }

    /// Starts music in a group. Returns when it should be heard.
    async fn play(&mut self, group: char) -> Instant {
        self.group(group, "playing").await;
        let start = json!({ "server_transmitted": self.now(), "player":
            { "codec": "pcm", "sample_rate": 48000, "channels": 2, "bit_depth": 16 } });
        self.say("stream/start", start).await;
        self.tone(20).await
    }

    /// Waits until the speaker has done this, and with it everything before.
    async fn mute(&mut self, on: bool) {
        let mute = json!({ "player": { "command": "mute", "mute": on } });
        self.say("server/command", mute).await;
        assert_eq!(self.expect("client/state").await["player"]["muted"], on);
    }

    async fn end_stream(&mut self) {
        self.say("stream/end", json!({ "roles": ["player"] })).await;
    }

    /// Nothing comes for a while, not even a question for the time.
    async fn hears_nothing(&mut self) {
        let something = async {
            while let Some(Ok(message)) = self.wire.next().await {
                if message.is_binary() {
                    return;
                }
            }
        };
        let heard = timeout(Duration::from_millis(1_500), something).await;
        assert!(heard.is_err());
    }

    /// Sends pieces of 10 ms. Returns when they should be heard.
    async fn tone(&mut self, pieces: i64) -> Instant {
        let from = self.now() + 1_000_000; // more than a busy computer needs
        for i in 0..pieces {
            let mut piece = (from + i * 10_000).to_be_bytes().to_vec();
            piece.extend(100_000u32.to_be_bytes());
            piece.extend((LEVEL as i16).to_le_bytes().repeat(960));
            self.send(BIN_TYPE_AUDIO, &piece).await;
        }
        self.started + Duration::from_micros((from - 50_000_000) as u64)
    }

    async fn cover(&mut self, picture: &[u8]) {
        let format = json!({ "source": "album", "format": "jpeg", "width": 512, "height": 512 });
        let start = json!({ "server_transmitted": 1, "artwork": { "channels": [format] } });
        self.say("stream/start", start).await;
        let mut announcement = vec![0x02];
        announcement.extend(0i64.to_be_bytes());
        announcement.extend((picture.len() as u32).to_be_bytes());
        self.send(artwork::BIN_TYPE_ARTWORK_CH0, &announcement)
            .await;
        let part = [&[0x00], picture].concat();
        self.send(artwork::BIN_TYPE_ARTWORK_CH0, &part).await;
    }
}

async fn read_text(wire: &mut Wire) -> String {
    let message = timeout(Duration::from_secs(10), wire.next()).await;
    let message = message.expect("nothing comes").unwrap().unwrap();
    message.into_text().unwrap().to_string()
}

/// What a speaker says first, and its key.
async fn read_init(wire: &mut Wire) -> (String, [u8; 32]) {
    let init = read_text(wire).await;
    let id = serde_json::from_str::<Value>(&init).unwrap()["payload"]["client_id"].clone();
    let key = URL_SAFE_NO_PAD.decode(id.as_str().unwrap()).unwrap();
    (init, key.try_into().unwrap())
}

fn initiator(identity: &Identity, speaker_key: [u8; 32], so_far: &[u8]) -> TestInitiator {
    let mut once = [0u8; 32];
    getrandom::getrandom(&mut once).unwrap();
    TestInitiator::new(identity.clone(), once, speaker_key, so_far, SENTINEL_PSK)
}

fn first_message(noise: &mut TestInitiator) -> Value {
    let guest = json!({ "psk_id": compute_psk_id(&SENTINEL_PSK), "psk_category": "sn" });
    let first = noise.write_message1(guest.to_string().as_bytes()).unwrap();
    json!({ "type": "noise/handshake", "payload": { "data": URL_SAFE_NO_PAD.encode(first) } })
}

fn bytes_in(message: &Value) -> Vec<u8> {
    let data = message["payload"]["data"].as_str().unwrap();
    URL_SAFE_NO_PAD.decode(data).unwrap()
}

fn someone() -> Identity {
    Identity::generate().unwrap()
}

#[test]
fn the_card_is_in_order() {
    crate::plugin::card::check(&CARD);
}

#[test]
fn who_goes_first() {
    use Activity::{Pairing, Playback};
    let last = Some("last".to_string());
    let first = |new, here| goes_first(new, here, &last);
    assert!(first(("a", &[Playback]), ("b", &[])));
    assert!(
        first(("a", &[Playback]), ("b", &[Playback])),
        "the newer one"
    );
    assert!(first(("a", &[Pairing]), ("b", &[])));
    assert!(!first(("a", &[Pairing]), ("b", &[Playback])));
    assert!(!first(("a", &[]), ("b", &[])));
    assert!(first(("last", &[]), ("b", &[])));
    assert!(first(("b", &[]), ("b", &[Playback])), "it has come back");
}

#[tokio::test]
async fn a_server_plays_here() {
    let speaker = Speaker::new("plays");
    let mut server = Server::connect(speaker.port().await, &someone()).await;
    let hello = &server.hello["payload"];
    assert_eq!(hello["name"], "Kitchen");
    assert_eq!(hello["unpaired_access"]["enabled"], true);
    let methods = &hello["supported_pair_methods"];
    assert!(methods["pairing_psk"].is_object(), "strict servers want it");
    server.activate(&["playback"], &ROLES).await;
    let state = server.expect("client/state").await;
    assert_eq!(state["available"], true);
    assert_eq!(state["player"]["volume"], 30);
    let idle = speaker
        .shows("who is there", |p| {
            p.prompt.title == "Connected to Living room server"
        })
        .await;
    assert!(idle.track.is_none() && !idle.can.play);

    let commands = [
        "pause",
        "next",
        "seek",
        "shuffle",
        "unshuffle",
        "repeat_all",
    ];
    let now = server.now();
    let state = json!({
        "controller": { "supported_commands": commands, "volume": 30, "muted": false,
            "repeat": "all", "shuffle": true, "seek_max_ms": 60_000 },
        "metadata": { "timestamp": now, "title": "Encore", "artist": "The Players",
            "album": "Second Life",
            "progress": { "track_progress": 5_000, "track_duration": 200_000, "playback_speed": 1000 } },
    });
    server.say("server/state", state).await;
    server.play('a').await;
    server.cover(b"\xff\xd8\xff\xe0 and so on").await;
    let playing = speaker
        .shows("a cover", |p| {
            p.track.as_ref().is_some_and(|t| !t.cover.is_empty())
        })
        .await;
    assert!(playing.is_playing && playing.shuffle && playing.repeat == Repeat::All);
    assert!((5_000..15_000).contains(&playing.position_ms));
    assert!(playing.can.pause && playing.can.seek && !playing.can.previous);
    assert_eq!(playing.note, "48 kHz, 16 bit");
    let track = playing.track.unwrap();
    assert_eq!((&*track.title, &*track.artist), ("Encore", "The Players"));
    let cover = speaker.room.desk.cover(CARD.id).unwrap();
    assert_eq!(cover.kind, "image/jpeg");

    speaker.hears(LEVEL).await;

    speaker.order(Order::Pause);
    assert_eq!(server.command().await["command"], "pause");
    speaker.order(Order::Previous); // isn't offered
    speaker.order(Order::Seek {
        position_ms: 90_000,
    });
    let seek = server.command().await;
    assert_eq!(
        (&seek["command"], &seek["position_ms"]),
        (&json!("seek"), &json!(60_000))
    );
    speaker.order(Order::Repeat { mode: Repeat::All });
    assert_eq!(server.command().await["command"], "repeat_all");

    // Silence comes at once, no matter how much has been sent already.
    server.tone(100).await;
    server.end_stream().await;
    server.group('a', "stopped").await;
    speaker
        .shows("that it is paused", |p| !p.is_playing && p.track.is_some())
        .await;
    assert!(!speaker.sound.is_active() && speaker.sound.available() == 0);
    let hears_why = server.is_sent_away(Some("shutdown"));
    tokio::join!(speaker.leave(), hears_why);
}

#[tokio::test]
async fn the_volume_goes_both_ways() {
    let speaker = Speaker::new("volume");
    let mut server = Server::join(speaker.port().await, &someone()).await;
    let command = |command: &str, key: &str, value: Value| json!({ "player": { "command": command, key: value } });
    server
        .say("server/command", command("volume", "volume", json!(72)))
        .await;
    assert_eq!(server.expect("client/state").await["player"]["volume"], 72);
    assert_eq!(*speaker.room.volume.borrow(), 72);
    server
        .say("server/command", command("mute", "mute", json!(true)))
        .await;
    assert_eq!(server.expect("client/state").await["player"]["muted"], true);
    // Muted there, and set there: it stays muted.
    server
        .say("server/command", command("volume", "volume", json!(60)))
        .await;
    assert_eq!(server.expect("client/state").await["player"]["muted"], true);
    // But whoever turns the ring wants to hear something.
    speaker.room.volume.send_replace(40);
    let state = server.expect("client/state").await;
    assert_eq!(
        (&state["player"]["volume"], &state["player"]["muted"]),
        (&json!(40), &json!(false))
    );

    // Someone looks for the right delay, and only the last value is saved.
    for ms in [100, 200, 9_999] {
        let delay = command("set_output_delay", "output_delay_ms", json!(ms));
        server.say("server/command", delay).await;
        let state = server.expect("client/state").await;
        assert_eq!(state["player"]["output_delay_ms"], ms.min(5_000));
    }
    assert_eq!(
        speaker.setting(|c| c.sendspin.output_delay_ms),
        0,
        "not yet"
    );
    let saved = || (speaker.setting(|c| c.sendspin.output_delay_ms) == 5_000).then_some(());
    eventually("the delay is saved", saved).await;
    let id = Some(server.identity.client_id());
    assert_eq!(speaker.setting(|c| c.sendspin.last_server.clone()), id);
    // The other way round.
    let change = Change {
        key: "output_delay_ms".into(),
        value: SettingValue::Number(35),
    };
    speaker.room.desk.change(CARD.id, change).unwrap();
    assert_eq!(
        server.expect("client/state").await["player"]["output_delay_ms"],
        35
    );
    speaker.leave().await;
}

#[tokio::test]
async fn nobody_gets_in_unless_that_is_allowed() {
    let speaker = Speaker::with("guests", |c| c.sendspin.enabled = true);
    let port = speaker.port().await;
    speaker
        .shows("what is missing", |p| p.prompt.title == "One more step")
        .await;
    for (activities, roles) in [(&["playback"][..], &ROLES[..]), (&[], &[]), (&[], &ROLES)] {
        let mut server = Server::connect(port, &someone()).await;
        assert_eq!(server.hello["payload"]["unpaired_access"]["enabled"], false);
        server.activate(activities, roles).await;
        server.is_sent_away(Some("pairing_required")).await;
    }

    speaker.switch("unpaired_access", true);
    speaker
        .shows("that it waits", |p| p.prompt.title.starts_with("Waiting"))
        .await;
    let mut server = Server::join(port, &someone()).await;
    server.play('a').await;
    speaker.shows("music", |p| p.is_playing).await;
    // Someone else is just introducing themselves.
    let mut other = Server::connect(port, &someone()).await;
    speaker.switch("unpaired_access", false);
    server.is_sent_away(Some("pairing_required")).await;
    speaker.shows("that it is over", |p| !p.is_playing).await;
    other.activate(&["playback"], &ROLES).await;
    other.is_sent_away(Some("pairing_required")).await;
    assert_eq!(speaker.shown().prompt.title, "One more step");
    speaker.leave().await;
}

#[tokio::test]
async fn off_means_off() {
    let speaker = Speaker::new("off");
    let port = speaker.port().await;
    let mut server = Server::join(port, &someone()).await;
    server.play('a').await;
    let mut halfway = Server::connect(port, &someone()).await;
    let mut silent = knock(port, link::PATH, None).await.unwrap();
    speaker.switch(Change::POWER, false);
    server.is_sent_away(Some("shutdown")).await;
    halfway.activate(&["playback"], &ROLES).await;
    halfway.is_sent_away(None).await;
    let hung_up = async { while let Some(Ok(_)) = silent.next().await {} };
    timeout(Duration::from_secs(5), hung_up).await.unwrap();
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    assert!(speaker.announced.lock().unwrap().is_none() && !speaker.sound.is_active());
    assert_eq!(speaker.shown().prompt.title, "Music Assistant is off");

    let id = server.speaker_key;
    speaker.switch(Change::POWER, true);
    let server = Server::join(speaker.port().await, &someone()).await;
    assert_eq!(server.speaker_key, id, "it is still the same speaker");
    speaker.leave().await;
}

#[tokio::test]
async fn it_gives_way_and_the_others_play_on() {
    let speaker = Speaker::new("way");
    let mut server = Server::join(speaker.port().await, &someone()).await;
    server.play('a').await;
    speaker.shows("music", |p| p.is_playing).await;
    sleep(Duration::from_millis(500)).await;

    let stream = speaker.room.desk.join(&STREAM, MixerSlot::new());
    stream.show.playing(Playing {
        is_playing: true,
        ..Default::default()
    });
    server.expect("client/leave").await;
    speaker.shows("that it has left", |p| !p.is_playing).await;
    // The server didn't know yet.
    server.play('a').await;
    let old = json!({ "metadata": { "timestamp": 1, "title": "Old" } });
    server.say("server/state", old).await;
    server.mute(true).await;
    server.mute(false).await;
    assert!(!speaker.shown().is_playing && !speaker.sound.is_active());
    let mut orders = stream.orders;
    sleep(Duration::from_millis(300)).await; // whoever decides that looks ten times per second
    assert!(orders.try_recv().is_err(), "it takes the speaker back");

    // Now it does, and someone starts music here again.
    server.group('b', "stopped").await;
    server.play('b').await;
    speaker.shows("music again", |p| p.is_playing).await;
    let given = timeout(Duration::from_secs(5), orders.recv()).await;
    assert_eq!(given.unwrap(), Some(Order::GiveWay));
    speaker.leave().await;
}

#[tokio::test]
async fn a_speaker_that_follows_another_one_is_not_available() {
    let speaker = Speaker::new("follows");
    let mut server = Server::join(speaker.port().await, &someone()).await;
    server.play('a').await;
    speaker.shows("music", |p| p.is_playing).await;
    speaker.room.following.send_replace(true);
    assert_eq!(server.expect("client/state").await["available"], false);
    speaker.shows("nothing", |p| !p.is_playing).await;
    // The server didn't know yet.
    server.play('a').await;
    server.mute(true).await;
    assert!(!speaker.shown().is_playing && !speaker.sound.is_active());
    speaker.room.following.send_replace(false);
    assert_eq!(server.expect("client/state").await["available"], true);
    speaker.leave().await;
}

#[tokio::test]
async fn one_server_at_a_time() {
    let speaker = Speaker::new("one");
    let port = speaker.port().await;
    let (a, b) = (someone(), someone());
    let mut first = Server::join(port, &a).await;
    // One that only wants to look has to wait.
    let mut other = Server::connect(port, &b).await;
    other.activate(&[], &ROLES).await;
    other.is_sent_away(Some("concurrent_attempt")).await;
    // One that has lost its connection doesn't.
    let mut again = Server::join(port, &a).await;
    first.is_sent_away(Some("another_server")).await;
    let mut other = Server::join(port, &b).await;
    again.is_sent_away(Some("another_server")).await;

    // It wants to pair, which doesn't work yet, and nothing else changes.
    for attempt in 1..=2 {
        other.activate(&["pairing"], &[]).await;
        let answer = json!({ "pairing_index": attempt, "reason": "method_not_supported" });
        assert_eq!(other.expect("pair/abort").await, answer);
    }
    other.activate(&["playback"], &["player@v1"]).await;
    other.play('a').await;
    speaker.shows("music", |p| p.is_playing).await;
    other.activate(&[], &[]).await;
    speaker
        .shows("silence", |p| !p.is_playing && p.note.is_empty())
        .await;
    assert!(!speaker.sound.is_active());
    speaker.leave().await;
}

#[tokio::test]
async fn new_keys_on_the_way() {
    let speaker = Speaker::new("keys");
    let mut server = Server::join(speaker.port().await, &someone()).await;
    let mut noise = initiator(&server.identity, server.speaker_key, &server.hash);
    let first = first_message(&mut noise);
    server
        .say("noise/handshake", first["payload"].clone())
        .await;
    let second = json!({ "payload": server.expect("noise/handshake").await });
    let (_, _, encryptor, decryptor) = noise.read_message2(&bytes_in(&second)).unwrap();
    (server.encryptor, server.decryptor) = (encryptor, decryptor);
    // Until the server goes on, the speaker keeps everything to itself.
    speaker.room.volume.send_replace(55);
    server.hears_nothing().await;
    server.activate(&["playback"], &ROLES).await;
    assert_eq!(server.expect("client/state").await["player"]["volume"], 55);
    server.play('a').await;
    speaker
        .shows("music", |p| p.is_playing && !p.note.is_empty())
        .await;
    speaker.leave().await;
}

#[tokio::test]
async fn a_new_name_waits_for_the_music() {
    let speaker = Speaker::new("name");
    let port = speaker.port().await;
    let mut server = Server::join(port, &someone()).await;
    server.play('a').await;
    speaker.shows("music", |p| p.is_playing).await;
    let rename = |c: &mut EncoreConfigFile| c.device.name = "Bath".into();
    speaker.room.file.0.change(rename).unwrap();
    sleep(Duration::from_millis(300)).await;
    let name = || {
        speaker
            .announced
            .lock()
            .unwrap()
            .clone()
            .map(|(name, _)| name)
    };
    assert_eq!(name().as_deref(), Some("Kitchen"));
    server.end_stream().await;
    server.group('a', "stopped").await;
    server.is_sent_away(Some("restart")).await;
    eventually("the new name", || name().filter(|n| n == "Bath")).await;
    speaker.leave().await;
}

#[tokio::test]
async fn strangers_are_kept_short() {
    let speaker = Speaker::new("strangers");
    let port = speaker.port().await;
    let status = |knocked: Result<Wire, Error>| match knocked {
        Err(Error::Http(response)) => response.status().as_u16(),
        other => panic!("{other:?}"),
    };
    let page = knock(port, link::PATH, Some("http://example.com")).await;
    assert_eq!(status(page), 403);
    assert_eq!(status(knock(port, "/other", None).await), 404);

    // Everything about these is right, except that they are too long.
    let mut wire = knock(port, link::PATH, None).await.unwrap();
    read_init(&mut wire).await;
    let init = json!({ "type": "server/init", "payload":
        { "server_id": someone().client_id(), "version": 1, "more": "x".repeat(20_000) } });
    wire.send(Message::text(init.to_string())).await.unwrap();
    let hung_up = async { while let Some(Ok(_)) = wire.next().await {} };
    let soon = Duration::from_millis(500);
    timeout(soon, hung_up).await.expect("it waits for more");
    let mut server = Server::connect(port, &someone()).await;
    let big = json!({ "activities": [], "active_roles": [], "more": "x".repeat(70_000) });
    server.say("server/activate", big).await;
    server.is_sent_away(None).await;
    // And this is too early.
    let mut server = Server::connect(port, &someone()).await;
    server.send(BIN_TYPE_AUDIO, &[0; 100]).await;
    server.is_sent_away(None).await;

    // One device that says nothing can't keep the others out,
    let mut silent = Vec::new();
    for _ in 0..MOST_FROM_ONE_ADDRESS {
        let stream = come_from(2, port).await;
        silent.push(knock_with(stream, link::PATH, None).await.unwrap());
    }
    assert!(is_turned_away(2, port).await);
    drop(Server::connect(port, &someone()).await);
    // and many devices can't for long.
    for last in 3..3 + (MOST_AT_DOOR - silent.len()) as u8 {
        let stream = come_from(last, port).await;
        silent.push(knock_with(stream, link::PATH, None).await.unwrap());
    }
    let turned_away = timeout(Duration::from_millis(200), knock(port, link::PATH, None)).await;
    assert!(turned_away.is_err(), "nobody should have answered");
    let mut server = Server::join(port, &someone()).await;
    server.play('a').await;
    speaker.shows("music", |p| p.is_playing).await;
    speaker.leave().await;
}

async fn is_turned_away(last: u8, port: u16) -> bool {
    let stream = come_from(last, port).await;
    knock_with(stream, link::PATH, None).await.is_err()
}

#[tokio::test]
async fn nobody_can_stand_in_the_door() {
    // Whether they are let in one after the other or not at all, they don't go away.
    for guests in [true, false] {
        let speaker = Speaker::with("door", |c| {
            (c.sendspin.enabled, c.sendspin.unpaired_access) = (true, guests);
        });
        let port = speaker.port().await;
        let mut stay = Vec::new();
        for _ in 0..MOST_FROM_ONE_ADDRESS {
            let mut server = Server::connect_from(2, port, &someone()).await;
            server.activate(&["playback"], &ROLES).await;
            server.next().await.unwrap(); // the state, or a goodbye
            stay.push(server);
        }
        assert!(is_turned_away(2, port).await, "guests: {guests}");
        assert!(!is_turned_away(3, port).await);
        speaker.leave().await;
    }
}

#[tokio::test]
async fn a_server_can_not_wear_out_the_flash() {
    let speaker = Speaker::new("flash");
    let saves = Arc::new(AtomicU32::new(0));
    let (count, start) = (saves.clone(), Instant::now());
    speaker.room.file.0.on_change(move |_| {
        count.fetch_add(1, SeqCst);
    });
    let mut server = Server::join(speaker.port().await, &someone()).await;
    for ms in 1..=5 {
        let delay = json!({ "command": "set_output_delay", "output_delay_ms": ms });
        let delay = json!({ "player": delay });
        server.say("server/command", delay).await;
        server.expect("client/state").await;
        sleep(Duration::from_millis(350)).await; // just long enough to be saved
    }
    let most = 1 + start.elapsed().as_secs() / BETWEEN_SAVES.as_secs();
    let saves = u64::from(saves.load(SeqCst));
    assert!((1..=most).contains(&saves), "{saves} times, not {most}");
    speaker.leave().await;
}

#[tokio::test]
async fn a_delay_that_is_not_saved_yet_is_not_lost() {
    let speaker = Speaker::new("delay");
    let (port, id) = (speaker.port().await, someone());
    let mut server = Server::join(port, &id).await;
    let delay = json!({ "command": "set_output_delay", "output_delay_ms": 120 });
    server
        .say("server/command", json!({ "player": delay }))
        .await;
    let state = server.expect("client/state").await;
    assert_eq!(state["player"]["output_delay_ms"], 120);
    drop(server);
    let mut server = Server::connect(port, &id).await;
    server.activate(&["playback"], &ROLES).await;
    let state = server.expect("client/state").await;
    assert_eq!(state["player"]["output_delay_ms"], 120);
    // Even if the speaker is switched off before it is saved.
    speaker.switch(Change::POWER, false);
    server.is_sent_away(Some("shutdown")).await;
    let saved = || (speaker.setting(|c| c.sendspin.output_delay_ms) == 120).then_some(());
    eventually("the delay is saved", saved).await;
    speaker.leave().await;
}

#[tokio::test]
async fn sound_is_heard_when_the_server_wants_it() {
    let speaker = Speaker::with("time", |c| {
        (c.sendspin.enabled, c.sendspin.unpaired_access) = (true, true);
        c.sendspin.output_delay_ms = 40;
    });
    let mut server = Server::join(speaker.port().await, &someone()).await;
    let due = server.play('a').await - Duration::from_millis(40);
    let heard = speaker.hears(LEVEL).await;
    let off = heard.max(due) - heard.min(due);
    // Much less, really. The simulation in player.rs and the test with the library are exact.
    assert!(off < Duration::from_millis(20), "off by {off:?}");
    speaker.leave().await;
}

#[tokio::test]
async fn a_mute_lasts_until_someone_ends_it() {
    let speaker = Speaker::new("mute");
    let (port, id) = (speaker.port().await, someone());
    let mut server = Server::join(port, &id).await;
    server.mute(true).await;
    drop(server);
    // The connection was lost for a moment, and nobody wants to be woken up by that.
    let is_muted = async || {
        let mut server = Server::connect(port, &id).await;
        server.activate(&["playback"], &ROLES).await;
        server.expect("client/state").await["player"]["muted"] == true
    };
    assert!(is_muted().await);
    speaker
        .shows("nobody", |p| p.prompt.title.starts_with("Waiting"))
        .await;
    // Someone turns the ring while there is no server.
    speaker.room.volume.send_replace(35);
    sleep(Duration::from_millis(50)).await;
    assert!(!is_muted().await);
    speaker.leave().await;
}

#[tokio::test]
async fn pause_is_silent_even_if_the_server_does_not_listen() {
    let speaker = Speaker::new("pause");
    let mut server = Server::join(speaker.port().await, &someone()).await;
    let controls = json!({ "controller": { "supported_commands": ["pause", "play"] } });
    server.say("server/state", controls).await;
    server.play('a').await;
    speaker
        .shows("music", |p| p.is_playing && p.can.pause)
        .await;
    let heard = || speaker.sound.is_active().then_some(());
    eventually("the tone", heard).await;

    speaker.order(Order::Pause);
    assert_eq!(server.command().await["command"], "pause");
    assert!(!speaker.sound.is_active(), "silence can't wait");
    server.tone(50).await;
    // It hasn't heard of the pause yet, and goes on with the next track.
    server.play('a').await;
    server.mute(false).await;
    assert!(!speaker.shown().is_playing && !speaker.sound.is_active());
    server.expect("client/leave").await;
    speaker.shows("that it is over", |p| !p.is_playing).await;
    assert!(!speaker.sound.is_active());

    // One that listens isn't left, not even if the music soon goes on.
    server.group('b', "stopped").await;
    server.play('b').await;
    speaker.shows("music", |p| p.is_playing).await;
    speaker.order(Order::Pause);
    assert_eq!(server.command().await["command"], "pause");
    server.end_stream().await;
    server.group('b', "stopped").await;
    server.play('b').await;
    let leaves = timeout(Duration::from_millis(2_500), server.expect("client/leave"));
    assert!(leaves.await.is_err());
    assert!(speaker.shown().is_playing);
    speaker.leave().await;
}

#[test]
fn the_log_never_says_what_is_played() {
    let track = json!({ "timestamp": "Secret Song", "title": "Secret Song" });
    let messages = [
        json!({ "type": "server/state", "payload": { "metadata": track } }).to_string(),
        json!({ "type": "group/update", "payload": { "playback_state": "Secret Song" } })
            .to_string(),
        json!({ "type": "Secret Song", "payload": "Secret Song" }).to_string(),
        "\"Secret Song".to_string(),
    ];
    for message in messages {
        let error = parse_incoming_json(message.as_bytes()).unwrap_err();
        let why = End::from(error).why;
        assert!(!why.contains("Secret") && !why.is_empty(), "{why}");
    }
    // Whatever else goes wrong stays short, and on one line.
    let why = End::from(anyhow::anyhow!("x\nyesterday ERROR {}", "y".repeat(70_000))).why;
    assert!(!why.contains('\n') && why.len() <= 200);
}

#[tokio::test]
async fn a_server_that_breaks_the_rules_has_to_start_again() {
    let speaker = Speaker::new("rules");
    let port = speaker.port().await;
    let opus = json!({ "player":
        { "codec": "opus", "sample_rate": 48000, "channels": 2, "bit_depth": 16 } });
    let group = json!({ "playback_state": "playing", "group_id": "short" });
    let rules = [
        ("stream/start", opus),
        ("group/update", group),
        ("server/state", json!({ "metadata": {} })),
        ("server/time", json!({ "client_transmitted": -1 })),
    ];
    for (kind, broken) in rules {
        let mut server = Server::join(port, &someone()).await;
        server.play('a').await;
        speaker.shows("music", |p| p.is_playing).await;
        server.say(kind, broken).await;
        server.is_sent_away(None).await;
        speaker.shows("that it is over", |p| !p.is_playing).await;
        assert!(!speaker.sound.is_active(), "after {kind}");
    }
    // Something that later versions may know is fine, and so is an empty message of any kind.
    let mut server = Server::join(port, &someone()).await;
    server.say("server/dance", json!({ "steps": 3 })).await;
    server.send(200, &[]).await;
    server.play('a').await;
    speaker.shows("music", |p| p.is_playing).await;
    speaker.leave().await;
}

#[tokio::test]
async fn a_server_that_has_vanished_is_noticed() {
    let speaker = Speaker::new("vanished");
    let port = speaker.port().await;
    let mut server = Server::connect(port, &someone()).await;
    server.activate(&[], &[]).await;
    let is_here = |p: &Playing| p.prompt.title.starts_with("Connected");
    speaker.shows("who is there", is_here).await;
    // While it answers, it may stay as long as it likes, even if it has nothing to do.
    let answers = async { while let Some(Ok(_)) = server.wire.next().await {} };
    assert!(timeout(link::SILENT * 3 / 2, answers).await.is_err());
    assert!(is_here(&speaker.shown()));
    // From here on, nobody answers.
    let is_empty = |p: &Playing| p.prompt.title.starts_with("Waiting");
    speaker.shows("that it is gone", is_empty).await;
    speaker.leave().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_sends_too_much_has_to_wait() {
    let speaker = Speaker::new("busy");
    let mut server = Server::join(speaker.port().await, &someone()).await;
    let start = Instant::now();
    // This is sent as fast as it goes. The title says how much of it has been read.
    let flood = tokio::spawn(async move {
        for i in 1..200_000 {
            let metadata = json!({ "timestamp": 1, "title": i.to_string() });
            let state = json!({ "type": "server/state", "payload": { "metadata": metadata } });
            let frames = server
                .encryptor
                .seal(BIN_TYPE_JSON, state.to_string().as_bytes());
            for frame in frames.unwrap() {
                if server.wire.feed(Message::binary(frame)).await.is_err() {
                    return;
                }
            }
        }
    });
    let read = || {
        speaker
            .shown()
            .track
            .and_then(|t| t.title.parse::<u32>().ok())
    };
    let most = |time: Duration| (time.as_millis() / link::MESSAGE.as_millis()) as u32;
    let much_at_once = || read().filter(|n| *n >= most(link::AT_ONCE) * 9 / 10);
    eventually("the first ones", much_at_once).await;
    sleep(Duration::from_millis(500)).await;
    let (n, most) = (read().unwrap(), most(link::AT_ONCE + start.elapsed()));
    assert!(n <= most, "{n} messages, not {most}");
    // Meanwhile, the speaker still listens to others.
    speaker.switch("unpaired_access", false);
    let is_over = |p: &Playing| p.prompt.title == "One more step";
    speaker.shows("that guests have to go", is_over).await;
    flood.await.unwrap();
    speaker.leave().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_stops_reading_is_dropped() {
    let speaker = Speaker::new("deaf");
    let mut server = Server::join(speaker.port().await, &someone()).await;
    server.play('a').await;
    speaker.shows("music", |p| p.is_playing).await;
    let flood = async {
        // Each one is answered, and nobody reads the answers.
        for i in 0.. {
            let mute = json!({ "player": { "command": "mute", "mute": i % 2 == 0 } });
            let message = json!({ "type": "server/command", "payload": mute }).to_string();
            for frame in server
                .encryptor
                .seal(BIN_TYPE_JSON, message.as_bytes())
                .unwrap()
            {
                if server.wire.send(Message::binary(frame)).await.is_err() {
                    return;
                }
            }
        }
    };
    let dropped = timeout(Duration::from_secs(60), flood).await;
    assert!(dropped.is_ok(), "it is still there");
    speaker
        .shows("nobody", |p| p.prompt.title.starts_with("Waiting"))
        .await;
    speaker.leave().await;
}
