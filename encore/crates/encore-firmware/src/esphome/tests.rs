//! The whole assistant with a pretend Home Assistant that speaks ESPHome.

use super::noise::tests::connect;
use super::proto::tests::{event, message, Part};
use super::sound::tests::{serve, wav};
use super::*;
use crate::plugin::lock;
use crate::voice::key::Key;
use crate::voice::ring::Light;
use crate::voice::tests::{eventually, play, Speaker, WAIT};
use encore_common::config::{EncoreConfigFile, VoiceConfig};
use encore_common::service::Value;
use std::sync::atomic::Ordering;
use tokio::time::sleep;

fn speaker(name: &str) -> Speaker {
    with(name, |_| {})
}

fn with(name: &str, configure: impl FnOnce(&mut EncoreConfigFile)) -> Speaker {
    Speaker::with(&format!("esphome-{name}"), |c| {
        c.device.name = "Living Room".into();
        c.voice_mut().enabled = true;
        c.voice_mut().protocol = VoiceConfig::ESPHOME.into();
        configure(c);
    })
}

struct Client {
    reader: Reader,
    writer: Writer,
}

async fn knock(speaker: &Speaker) -> TcpStream {
    eventually("open", || lock(&speaker.port).is_some()).await;
    let port = lock(&speaker.port).unwrap();
    TcpStream::connect(("127.0.0.1", port)).await.unwrap()
}

fn key(speaker: &Speaker) -> [u8; 32] {
    *speaker.allowed.borrow().key.as_ref().unwrap().bytes()
}

/// Connects, and does what Home Assistant does until it talks.
async fn arrive(speaker: &Speaker) -> Client {
    let ends = connect(knock(speaker).await, &key(speaker)).await;
    let ((reader, writer), hello) = ends.unwrap();
    assert_eq!(hello, "\x01living-room\0aabbccddeeff\0");
    let mut client = Client { reader, writer };
    client.send(kind::HELLO, &[]).await;
    client.expect(kind::HELLO_ANSWER).await;
    client.send(kind::DEVICE_INFO, &[]).await;
    let info = client.expect(kind::DEVICE_INFO_ANSWER).await;
    let info = Message::read(&info).unwrap();
    assert_eq!(
        (info.text(2), info.text(13)),
        ("living-room", "Living Room")
    );
    assert_eq!(info.text(3), "AA:BB:CC:DD:EE:FF");
    client.send(kind::LIST_ENTITIES, &[]).await;
    client.expect(kind::PLAYER_ENTITY).await;
    client.expect(kind::LIST_ENTITIES_DONE).await;
    client
        .send(kind::SUBSCRIBE_VOICE, &message(&[Part::Number(1, 1)]))
        .await;
    client.send(kind::WAKE_WORDS, &[]).await;
    client.expect(kind::WAKE_WORDS_ANSWER).await;
    client
}

/// The same, and waits for the wake word.
async fn armed(speaker: &Speaker) -> Client {
    let mut client = arrive(speaker).await;
    client.begins(true).await;
    speaker.shines(Light::Armed).await;
    client
}

impl Client {
    async fn send(&mut self, kind: u16, message: &[u8]) {
        self.writer.send(kind, message).await.unwrap();
    }

    async fn next(&mut self) -> Option<(u16, Vec<u8>)> {
        let next = timeout(WAIT, self.reader.next()).await;
        next.expect("neither an answer nor the end").unwrap_or(None)
    }

    /// The next message of this kind. Only sound, pings and the player's state may come before it.
    async fn expect(&mut self, wanted: u16) -> Vec<u8> {
        loop {
            let (kind, message) = self.next().await.unwrap_or_else(|| panic!("no {wanted}"));
            if kind == wanted {
                return message;
            }
            let others = [
                kind::AUDIO,
                kind::PING,
                kind::PLAYER_STATE,
                kind::WAKE_WORDS_ANSWER,
            ];
            assert!(others.contains(&kind), "{kind} instead of {wanted}");
        }
    }

    async fn event(&mut self, what: u64, details: &[(&str, &str)]) {
        self.send(kind::EVENT, &event(what, details)).await;
    }

    async fn is_asked(&mut self, wake_word: bool) {
        let run = self.expect(kind::RUN).await;
        let run = Message::read(&run).unwrap();
        assert!(run.is(1));
        assert_eq!(run.number(3), if wake_word { 3 } else { 1 });
    }

    /// Does what it is asked for.
    async fn begins(&mut self, wake_word: bool) {
        self.is_asked(wake_word).await;
        self.has_begun(wake_word).await;
    }

    async fn has_begun(&mut self, wake_word: bool) {
        self.send(kind::RUN_ANSWER, &[]).await;
        self.event(event::RUN_START, &[]).await;
        if wake_word {
            self.event(event::WAKE_WORD_START, &[]).await;
        }
        self.has_read_all().await;
    }

    /// Waits until the speaker knows everything that was sent.
    async fn has_read_all(&mut self) {
        self.send(kind::PING, &[]).await;
        self.expect(kind::PING_ANSWER).await;
    }

    /// The loudest sample of the next sound.
    async fn hears(&mut self) -> i16 {
        let sound = self.expect(kind::AUDIO).await;
        // One field with all of it.
        let at = sound.len() - 1280;
        let samples = sound[at..].chunks_exact(2);
        samples
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .max()
            .unwrap()
    }

    async fn hears_nothing(&mut self) {
        let next = timeout(Duration::from_millis(150), self.reader.next()).await;
        assert!(next.is_err(), "{next:?}");
    }

    async fn finished(&mut self) -> bool {
        let finished = self.expect(kind::FINISHED).await;
        Message::read(&finished).unwrap().is(1)
    }
}

#[tokio::test]
async fn nothing_is_open_without_a_key_or_with_an_address_nobody_can_read() {
    let speaker = speaker("closed");
    let mut client = arrive(&speaker).await;
    speaker.allowed.send_modify(|allowed| allowed.key = None);
    while client.next().await.is_some() {}
    eventually("closed", || lock(&speaker.port).is_none()).await;
    assert_eq!(speaker.shown(), "One more step");

    // Whoever has the old key stays out.
    let old = key_of([7; 32], &speaker);
    let new = key_of([8; 32], &speaker);
    let refused = connect(knock(&speaker).await, &old).await;
    assert_eq!(refused.err().unwrap(), "Handshake MAC failure");
    assert!(connect(knock(&speaker).await, &new).await.is_ok());

    for bad in ["home.local", "0.0.0.0", "192.168.1.0/24"] {
        let speaker = with("bad", |c| c.voice_mut().allowed_ip = bad.into());
        eventually("a hint", || speaker.shown() == "One more step").await;
        assert!(lock(&speaker.port).is_none(), "{bad}");
    }
}

/// Gives the speaker this key.
fn key_of(bytes: [u8; 32], speaker: &Speaker) -> [u8; 32] {
    let key = Key::from_file(&bytes);
    speaker.allowed.send_modify(|allowed| allowed.key = key);
    bytes
}

#[tokio::test]
async fn who_has_no_key_neither_gets_in_nor_keeps_others_out() {
    let speaker = speaker("silent");
    let _silent = [knock(&speaker).await];
    let wrong = connect(knock(&speaker).await, &[1; 32]).await;
    assert_eq!(wrong.err().unwrap(), "Handshake MAC failure");
    armed(&speaker).await;
}

#[tokio::test]
async fn a_conversation_with_a_question_back() {
    let speaker = speaker("question");
    let heard = play(&speaker.sound);
    let (port, _asked) = serve(vec![("/answer", wav(200, true))]).await;
    let address = format!("http://home.example:{port}/answer");
    let mut client = armed(&speaker).await;
    speaker.speak(5_000);
    assert_eq!(client.hears().await, 5_000);

    let word = [("wake_word_phrase", "computer")];
    client.event(event::WAKE_WORD_END, &word).await;
    speaker.shines(Light::Listening).await;
    client.event(event::STT_VAD_END, &[]).await;
    client.event(event::STT_END, &[("text", "my secret")]).await;
    speaker.shines(Light::Thinking).await;
    let end = [("continue_conversation", "1"), ("speech", "my secret")];
    client.event(event::INTENT_END, &end).await;
    client.event(event::TTS_END, &[("url", &address)]).await;
    client.event(event::RUN_END, &[]).await;
    speaker.shines(Light::Speaking).await;
    assert!(client.finished().await);
    assert!(heard.load(Ordering::Relaxed));

    // It has asked something, so somebody may answer without the wake word.
    client.begins(false).await;
    speaker.shines(Light::Listening).await;
    speaker.speak(5_000);
    assert_eq!(client.hears().await, 5_000);
    client.event(event::STT_END, &[]).await;
    // This time, it has nothing to say, and says so.
    client
        .event(event::INTENT_END, &[("continue_conversation", "0")])
        .await;
    client.event(event::RUN_END, &[]).await;
    client.begins(true).await;
    speaker.shines(Light::Armed).await;
    for message in speaker.room.desk.greeting() {
        assert!(!message.contains("secret"), "{message}");
    }
}

#[tokio::test]
async fn an_answer_that_begins_before_all_of_it_is_known() {
    let speaker = speaker("early");
    let _heard = play(&speaker.sound);
    let (port, mut asked) = serve(vec![("/early", wav(300, true))]).await;
    let address = format!("http://home.example:{port}/early");
    let mut client = arrive(&speaker).await;
    client.is_asked(true).await;
    client.send(kind::RUN_ANSWER, &[]).await;
    client.event(event::RUN_START, &[("url", &address)]).await;
    client.event(event::WAKE_WORD_START, &[]).await;
    client.event(event::WAKE_WORD_END, &[]).await;
    client.event(event::STT_END, &[]).await;
    client
        .event(event::INTENT_PROGRESS, &[("tts_start_streaming", "1")])
        .await;
    speaker.shines(Light::Speaking).await;
    client
        .event(event::INTENT_END, &[("continue_conversation", "1")])
        .await;
    client.event(event::TTS_END, &[("url", &address)]).await;
    client.event(event::RUN_END, &[]).await;
    assert!(client.finished().await);
    client.begins(false).await;
    // It was only fetched once.
    assert!(asked.recv().await.is_some() && asked.try_recv().is_err());
}

#[tokio::test]
async fn what_is_said_about_the_last_run_doesnt_count() {
    let speaker = speaker("stale");
    let mut client = armed(&speaker).await;
    speaker.top.press();
    client.is_asked(false).await;
    // In this order, an older Home Assistant says that the first one is over.
    client.send(kind::RUN_ANSWER, &[]).await;
    client.event(event::RUN_END, &[]).await;
    client.event(event::RUN_START, &[]).await;
    client.has_read_all().await;
    speaker.shines(Light::Listening).await;
    speaker.speak(5_000);
    assert_eq!(client.hears().await, 5_000);
    sleep(Duration::from_millis(500)).await;
    assert_eq!(speaker.light(), Light::Listening);
}

#[tokio::test]
async fn it_never_listens_without_having_asked() {
    let speaker = speaker("unasked");
    let mut client = arrive(&speaker).await;
    client.is_asked(true).await;
    client.event(event::RUN_START, &[]).await;
    let code = [("code", "wake-engine-missing"), ("message", "my secret")];
    client.event(event::ERROR, &code).await;
    client.event(event::RUN_END, &[]).await;
    eventually("ready", || speaker.shown() == "Ready").await;
    client.send(kind::RUN_ANSWER, &[]).await;
    for what in [
        event::RUN_START,
        event::WAKE_WORD_START,
        event::WAKE_WORD_END,
        event::STT_END,
        event::RUN_END,
    ] {
        client.event(what, &[]).await;
    }
    client.has_read_all().await;
    assert!(!speaker.microphone.is_needed() && speaker.light() == Light::Dark);
    speaker.speak(9_999);
    client.hears_nothing().await;
}

#[tokio::test]
async fn somebody_has_heard_enough() {
    let speaker = speaker("enough");
    let heard = play(&speaker.sound);
    let (port, _asked) = serve(vec![("/long", wav(60_000, true))]).await;
    let address = format!("http://home.example:{port}/long");
    let mut client = armed(&speaker).await;
    client.event(event::WAKE_WORD_END, &[]).await;
    client.event(event::TTS_END, &[("url", &address)]).await;
    speaker.shines(Light::Speaking).await;
    eventually("heard", || heard.load(Ordering::Relaxed)).await;
    // It is still arriving, but doesn't have to be waited for.
    let start = Instant::now();
    assert!(speaker.top.tap());
    assert!(client.finished().await);
    client.begins(true).await;
    assert!(start.elapsed() < Duration::from_secs(2));

    // While somebody speaks, it is told to forget about it.
    client.event(event::WAKE_WORD_END, &[]).await;
    speaker.shines(Light::Listening).await;
    let start = Instant::now();
    assert!(speaker.top.tap());
    let run = client.expect(kind::RUN).await;
    assert!(!Message::read(&run).unwrap().is(1));
    client.begins(true).await;
    assert!(start.elapsed() >= ENDING, "it would end the new one");
    speaker.shines(Light::Armed).await;
}

#[tokio::test]
async fn announcements_and_questions_from_home_assistant() {
    let speaker = speaker("announce");
    let _heard = play(&speaker.sound);
    let files = vec![("/chime", wav(100, false)), ("/news", wav(200, false))];
    let (port, mut asked) = serve(files).await;
    let at = |path: &str| format!("http://home.example:{port}{path}");
    let announce = |chime: &str, news: &str, asks: u64| {
        let (chime, news) = (at(chime), at(news));
        message(&[
            Part::Text(1, &news),
            Part::Text(2, "my secret"),
            Part::Text(3, &chime),
            Part::Number(4, asks),
        ])
    };
    let mut client = armed(&speaker).await;
    // Home Assistant ends the run first. The next one has to wait for the announcement.
    client.event(event::RUN_END, &[]).await;
    client
        .send(kind::ANNOUNCE, &announce("/chime", "/news", 0))
        .await;
    speaker.shines(Light::Speaking).await;
    assert!(client.finished().await);
    client.begins(true).await;
    speaker.shines(Light::Armed).await;
    assert!(asked.recv().await.unwrap().starts_with("GET /chime "));
    assert!(asked.recv().await.unwrap().starts_with("GET /news "));

    client.event(event::RUN_END, &[]).await;
    client
        .send(kind::ANNOUNCE, &announce("/missing", "/news", 1))
        .await;
    assert!(client.finished().await);
    client.begins(false).await;
    speaker.shines(Light::Listening).await;

    // Whatever goes wrong, Home Assistant doesn't wait for it.
    client
        .send(kind::ANNOUNCE, &announce("/missing", "/missing", 1))
        .await;
    assert!(!client.finished().await);
    speaker.shines(Light::Failed).await;
    client.begins(true).await;
}

#[tokio::test]
async fn an_announcement_comes_instead_of_an_answer() {
    let speaker = speaker("instead");
    let _heard = play(&speaker.sound);
    let files = vec![("/answer", wav(400, false)), ("/news", wav(200, false))];
    let (port, mut asked) = serve(files).await;
    let at = |path: &str| format!("http://home.example:{port}{path}");
    let mut client = armed(&speaker).await;
    client.event(event::WAKE_WORD_END, &[]).await;
    client
        .event(event::TTS_END, &[("url", &at("/answer"))])
        .await;
    client.event(event::RUN_END, &[]).await;
    speaker.shines(Light::Speaking).await;
    let news = message(&[Part::Text(1, &at("/news"))]);
    client.send(kind::ANNOUNCE, &news).await;
    // "It is over" comes once, when the announcement has been heard, and not for the answer.
    for path in ["/answer", "/news"] {
        assert!(asked.recv().await.unwrap().contains(path));
    }
    speaker.shines(Light::Speaking).await;
    assert!(client.finished().await);
    client.begins(true).await;
    speaker.shines(Light::Armed).await;
    client.has_read_all().await;

    // If an order about the last one is still on its way, it isn't about this one.
    for _ in 0..5 {
        client.event(event::RUN_END, &[]).await;
        client.send(kind::ANNOUNCE, &news).await;
        speaker.shines(Light::Speaking).await;
        client.send(kind::ANNOUNCE, &news).await;
        speaker.top.tap();
        // If the touch comes first, it ends the first one, and the second one plays.
        let mut finished = 0;
        while let Some((kind, _)) = client.next().await.filter(|(kind, _)| *kind != kind::RUN) {
            finished += usize::from(kind == kind::FINISHED);
        }
        assert!((1..=2).contains(&finished), "{finished}");
        client.has_begun(true).await;
        speaker.shines(Light::Armed).await;
    }
}

#[tokio::test]
async fn an_older_home_assistant_without_a_wake_word_says_nothing() {
    let speaker = speaker("older");
    let mut client = arrive(&speaker).await;
    client.is_asked(true).await;
    client.send(kind::RUN_ANSWER, &[]).await;
    eventually("ready", || speaker.shown() == "Ready").await;
    // The button still works on the same connection.
    speaker.top.press();
    client.begins(false).await;
    speaker.shines(Light::Listening).await;
    speaker.speak(5_000);
    assert_eq!(client.hears().await, 5_000);
}

#[tokio::test]
async fn the_player_also_works_without_voice() {
    let speaker = speaker("no-voice");
    let ends = connect(knock(&speaker).await, &key(&speaker)).await;
    let ((reader, writer), _) = ends.unwrap();
    let mut client = Client { reader, writer };
    client.send(kind::SUBSCRIBE_STATES, &[]).await;
    client.expect(kind::PLAYER_STATE).await;
    eventually("ready", || speaker.shown() == "Ready").await;
    speaker.top.press();
    speaker.shines(Light::Failed).await;
    assert!(!speaker.microphone.is_needed());

    // Somebody switches voice on there, and off again.
    let voice = |on| message(&[Part::Number(1, on)]);
    eventually("dark", || speaker.light() == Light::Dark).await;
    client.send(kind::SUBSCRIBE_VOICE, &voice(1)).await;
    client.begins(true).await;
    speaker.shines(Light::Armed).await;
    client.send(kind::SUBSCRIBE_VOICE, &voice(0)).await;
    speaker.shines(Light::Dark).await;
    eventually("off", || !speaker.microphone.is_needed()).await;
    client.has_read_all().await;
}

#[tokio::test]
async fn the_player_only_sets_the_volume_and_announces() {
    let speaker = speaker("player");
    let _heard = play(&speaker.sound);
    let (port, mut asked) = serve(vec![("/news", wav(100, false))]).await;
    let mut client = armed(&speaker).await;
    // This is the last thing that Home Assistant subscribes to.
    client.has_read_all().await;
    client.send(kind::SUBSCRIBE_STATES, &[]).await;
    assert_eq!(client.next().await.unwrap().0, kind::PLAYER_STATE);
    let command = |parts: &[Part]| {
        let mut all = vec![Part::Bits(1, PLAYER)];
        all.extend(parts.iter().cloned());
        message(&all)
    };
    let volume = |level: f32| command(&[Part::Number(4, 1), Part::Bits(5, level.to_bits())]);
    let state = async |client: &mut Client, volume: f32, muted: bool| loop {
        let state = client.expect(kind::PLAYER_STATE).await;
        let state = Message::read(&state).unwrap();
        let level = f32::from_bits(state.bits(3));
        if (level - volume).abs() < 0.001 && state.is(4) == muted {
            return;
        }
    };
    client.send(kind::PLAYER_COMMAND, &volume(0.42)).await;
    state(&mut client, 0.42, false).await;
    let mute = |how| command(&[Part::Number(2, 1), Part::Number(3, how)]);
    client
        .send(kind::PLAYER_COMMAND, &mute(command::MUTE))
        .await;
    state(&mut client, 0.0, true).await;
    client
        .send(kind::PLAYER_COMMAND, &mute(command::UNMUTE))
        .await;
    state(&mut client, 0.42, false).await;
    client.send(kind::PLAYER_COMMAND, &volume(f32::NAN)).await;
    state(&mut client, 0.0, false).await;

    let address = format!("http://home.example:{port}/news");
    let music = command(&[Part::Number(6, 1), Part::Text(7, &address)]);
    client.send(kind::PLAYER_COMMAND, &music).await;
    sleep(Duration::from_millis(100)).await;
    assert!(asked.try_recv().is_err());
    let announcement = command(&[
        Part::Number(6, 1),
        Part::Text(7, &address),
        Part::Number(8, 1),
        Part::Number(9, 1),
    ]);
    client.send(kind::PLAYER_COMMAND, &announcement).await;
    speaker.shines(Light::Speaking).await;
    // Nobody waits for this one, so the next message is about the next run.
    client.begins(true).await;
    speaker.shines(Light::Armed).await;
}

#[tokio::test]
async fn a_timer_rings_also_after_an_answer() {
    let speaker = speaker("timer");
    let _heard = play(&speaker.sound);
    let (port, _asked) = serve(vec![("/answer", wav(200, false))]).await;
    let address = format!("http://home.example:{port}/answer");
    let timer = |what, id| message(&[Part::Number(1, what), Part::Text(2, id)]);
    let mut client = armed(&speaker).await;
    client.event(event::WAKE_WORD_END, &[]).await;
    client.event(event::TTS_END, &[("url", &address)]).await;
    speaker.shines(Light::Speaking).await;
    client
        .send(kind::TIMER, &timer(timer::FINISHED, "tea"))
        .await;
    assert!(client.finished().await);
    speaker.shines(Light::Ringing).await;
    client
        .send(kind::TIMER, &timer(timer::CANCELLED, "pizza"))
        .await;
    client.has_read_all().await;
    assert_eq!(speaker.light(), Light::Ringing);
    client
        .send(kind::TIMER, &timer(timer::CANCELLED, "tea"))
        .await;
    // And then it listens for the wake word again.
    client.begins(true).await;
    speaker.shines(Light::Armed).await;
}

#[tokio::test]
async fn only_one_way_is_open_at_a_time() {
    let speaker = speaker("choice");
    // With a key, it doesn't matter which address was confirmed.
    speaker.confirm(None);
    let mut client = armed(&speaker).await;
    let wyoming = Value::Choice(VoiceConfig::WYOMING.into());
    speaker.change("protocol", wyoming);
    while client.next().await.is_some() {}
    // Without an address, Wyoming stays closed, although there is a key.
    eventually("closed", || lock(&speaker.port).is_none()).await;
    assert!(!speaker.microphone.is_needed());
    speaker.change("allowed_ip", Value::Choice("127.0.0.1".into()));
    sleep(Duration::from_millis(50)).await;
    assert!(lock(&speaker.port).is_none(), "nobody has confirmed it");
    speaker.confirm(Some("127.0.0.1"));
    eventually("open", || lock(&speaker.port).is_some()).await;
    let esphome = Value::Choice(VoiceConfig::ESPHOME.into());
    speaker.change("protocol", esphome);
    sleep(Duration::from_millis(50)).await;
    armed(&speaker).await;
}

/// Home Assistant's own library decides what is right here.
///
/// `make test-voice` installs it and runs this.
#[tokio::test]
#[ignore = "needs Python with the library"]
async fn interop_with_the_library_of_home_assistant() {
    let speaker = speaker("interop");
    let _heard = play(&speaker.sound);
    let files = vec![("/answer", wav(300, true)), ("/chime", wav(100, false))];
    let (web, _asked) = serve(files).await;
    let key = speaker.allowed.borrow().key.as_ref().unwrap().text();
    let microphone = speaker.microphone.clone();
    eventually("open", || lock(&speaker.port).is_some()).await;
    let port = lock(&speaker.port).unwrap();
    tokio::spawn(async move {
        loop {
            microphone.hear(crate::audio::microphone::tests::sound(&[5_000; 320]));
            sleep(Duration::from_millis(20)).await;
        }
    });
    let python = std::env::var("PYTHON").unwrap_or("python3".into());
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/src/esphome/tests/interop.py");
    let talk = tokio::process::Command::new(python)
        .args([script, &port.to_string(), &web.to_string(), &key])
        .kill_on_drop(true)
        .output();
    let talk = timeout(Duration::from_secs(60), talk).await;
    let talk = talk.expect("it takes too long").unwrap();
    let (out, err) = (talk.stdout, String::from_utf8_lossy(&talk.stderr));
    assert!(talk.status.success() && out.starts_with(b"done"), "{err}");
}
