//! Two speakers and the library that Music Assistant is built on. It decides what is right here,
//! and it is told to be strict.
//!
//! `make test-sendspin` installs the library and runs this.

use super::*;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

struct Library {
    _process: Child,
    orders: ChildStdin,
    news: Lines<BufReader<ChildStdout>>,
    /// When its clock began to count.
    start: Instant,
}

impl Library {
    async fn new() -> Library {
        let python = std::env::var("PYTHON").unwrap_or("python3".into());
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/src/sendspin/tests/interop.py");
        let mut process = Command::new(python)
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut library = Library {
            orders: process.stdin.take().unwrap(),
            news: BufReader::new(process.stdout.take().unwrap()).lines(),
            _process: process,
            start: Instant::now(),
        };
        library.expect("ready").await;
        // The quickest answer is the best one.
        let mut quickest = Duration::MAX;
        for _ in 0..20 {
            let asked = Instant::now();
            let its = library.ask(json!({ "do": "time" }), "time").await;
            let took = asked.elapsed();
            if took < quickest {
                quickest = took;
                let its = Duration::from_micros(its["us"].as_u64().unwrap());
                library.start = asked + took / 2 - its;
            }
        }
        library
    }

    async fn tell(&mut self, order: Value) {
        println!("  ► {order}");
        let line = format!("{order}\n");
        self.orders.write_all(line.as_bytes()).await.unwrap();
    }

    /// Waits until this happens.
    async fn expect(&mut self, event: &str) -> Value {
        let wait = async {
            while let Some(line) = self.news.next_line().await.unwrap() {
                println!("  ◄ {line}");
                let news = serde_json::from_str::<Value>(&line).unwrap();
                if news["event"] == event {
                    return news;
                }
            }
            panic!("it ended before {event}")
        };
        let news = timeout(Duration::from_secs(15), wait).await;
        news.unwrap_or_else(|_| panic!("waited in vain for {event}"))
    }

    async fn ask(&mut self, order: Value, event: &str) -> Value {
        self.tell(order).await;
        self.expect(event).await
    }

    /// Changes the sound, and checks that these speakers do it exactly when they should.
    async fn sounds(&mut self, order: &str, level: i32, speakers: &[&Speaker]) {
        let order = json!({ "do": order, "level": level });
        let sound = self.ask(order, "sound").await;
        assert_eq!(sound["level"], level);
        let due = self.start + Duration::from_micros(sound["us"].as_u64().unwrap());
        for speaker in speakers {
            let heard = speaker.hears(level).await;
            let off = heard.max(due) - heard.min(due);
            println!("  {level}: off by {off:?}");
            assert!(off < Duration::from_millis(3), "off by {off:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the library, see make test-sendspin"]
async fn it_works_with_the_library_of_music_assistant() {
    let (kitchen, bath) = (Speaker::new("real-kitchen"), Speaker::new("real-bath"));
    let mut library = Library::new().await;
    for speaker in [&kitchen, &bath] {
        let connect = json!({ "do": "connect", "port": speaker.port().await });
        let connected = library.ask(connect, "connected").await;
        assert_eq!(connected["name"], "Kitchen");
        speaker
            .shows("the server", |p| p.prompt.title == "Connected to Interop")
            .await;
    }

    // Both of them play in time, and show what it is.
    library
        .ask(json!({ "do": "bring_together" }), "together")
        .await;
    let both = [&kitchen, &bath];
    library.sounds("play", 1_000, &both).await;
    for speaker in both {
        let playing = speaker
            .shows("a cover", |p| {
                p.track.as_ref().is_some_and(|t| !t.cover.is_empty())
            })
            .await;
        let track = playing.track.unwrap();
        assert_eq!((&*track.title, &*track.artist), ("Interop", "The Testers"));
        assert!(playing.is_playing && playing.can.pause && playing.can.seek);
        assert!(!playing.can.next);
        assert_eq!(playing.note, "48 kHz, 24 bit");
    }

    // What happens to the sound on the way.
    library.sounds("change", 2_000, &both).await;
    library.sounds("jump", 3_000, &both).await;
    library.sounds("announce", 4_000, &both).await;

    // The volume, the mute and the delay, from both sides.
    library
        .tell(json!({ "do": "volume", "which": 0, "volume": 33 }))
        .await;
    let changed = library.expect("VolumeChangedEvent").await;
    assert_eq!(
        (&changed["volume"], *kitchen.room.volume.borrow()),
        (&json!(33), 33)
    );
    bath.room.volume.send_replace(44);
    assert_eq!(library.expect("VolumeChangedEvent").await["volume"], 44);
    library
        .tell(json!({ "do": "mute", "which": 0, "muted": true }))
        .await;
    assert_eq!(library.expect("VolumeChangedEvent").await["muted"], true);
    kitchen.hears(0).await;
    library
        .tell(json!({ "do": "mute", "which": 0, "muted": false }))
        .await;
    library
        .tell(json!({ "do": "delay", "which": 0, "ms": 120 }))
        .await;
    let delay = library.expect("OutputDelayChangedEvent").await;
    assert_eq!(delay["output_delay_ms"], 120);
    let saved = || (kitchen.setting(|c| c.sendspin.output_delay_ms) == 120).then_some(());
    eventually("the delay is saved", saved).await;
    library
        .tell(json!({ "do": "delay", "which": 0, "ms": 0 }))
        .await;
    library.expect("OutputDelayChangedEvent").await;

    // The buttons on the speaker.
    kitchen.order(Order::Seek {
        position_ms: 30_000,
    });
    let seek = library.expect("ControllerSeekEvent").await;
    assert_eq!(seek["position_ms"], 30_000);
    bath.order(Order::Pause);
    library.expect("ControllerPauseEvent").await;
    library.tell(json!({ "do": "stop" })).await;
    for speaker in both {
        speaker.shows("the pause", |p| !p.is_playing).await;
        assert!(!speaker.sound.is_active());
    }
    bath.order(Order::Play);
    library.expect("ControllerPlayEvent").await;
    library.sounds("play", 5_000, &both).await;

    // Something else starts in the bath, and the kitchen plays on.
    let other = bath.room.desk.join(&STREAM, MixerSlot::new());
    other.show.playing(Playing {
        is_playing: true,
        ..Default::default()
    });
    library.expect("ClientLeftGroupEvent").await;
    bath.shows("nothing", |p| !p.is_playing).await;
    assert!(!bath.sound.is_active());
    library.sounds("change", 6_000, &[&kitchen]).await;

    // It wants to pair the speaker, which isn't possible yet. After that, everything is as before.
    let pair = json!({ "do": "pair", "which": 0 });
    let refused = library.ask(pair, "not paired").await;
    assert_eq!(refused["error"], "HandshakeAbortedError");
    let gone = library.expect("ClientDisconnectedEvent").await;
    assert!(gone["goodbye_reason"].is_null());
    let connect = json!({ "do": "connect", "port": kitchen.port().await });
    library.ask(connect.clone(), "connected").await;
    library.sounds("play", 7_000, &[&kitchen]).await;

    // The same if nobody may play without pairing for a while.
    kitchen.switch("unpaired_access", false);
    let gone = library.expect("ClientDisconnectedEvent").await;
    assert_eq!(gone["goodbye_reason"], "GoodbyeReason.PAIRING_REQUIRED");
    kitchen.switch("unpaired_access", true);
    library.ask(connect, "connected").await;
    library.sounds("play", 8_000, &[&kitchen]).await;

    // Another speaker of an Encore group decides for a while what plays here. The server ends the
    // music then, and doesn't start it again by itself.
    kitchen.room.following.send_replace(true);
    library.expect("ClientAvailabilityChangedEvent").await;
    kitchen.shows("silence", |p| !p.is_playing).await;
    kitchen.room.following.send_replace(false);
    library.expect("ClientAvailabilityChangedEvent").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let shown = kitchen.shown();
    assert!(!shown.is_playing && shown.can.play);
    library.sounds("play", 9_000, &[&kitchen]).await;

    kitchen.leave().await;
    let gone = library.expect("ClientDisconnectedEvent").await;
    assert_eq!(gone["goodbye_reason"], "GoodbyeReason.SHUTDOWN");
    bath.leave().await;
}
