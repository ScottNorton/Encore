//! A plugin's life, with one that does as it is told, or not.

use super::desk::tests::{Room, STREAM};
use super::*;
use crate::subsystem::SubsystemHealth;
use encore_common::protocol::ServerMsg;
use encore_common::service::{Change, Press};
use std::sync::atomic::{AtomicU8, Ordering::SeqCst};
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

const OBEYS: u8 = 0;
const RETURNS: u8 = 1;
const FAILS: u8 = 2;
const PANICS: u8 = 3;
const IGNORES: u8 = 4;

struct Player {
    plug: Plug,
    does: Arc<AtomicU8>,
    diary: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait::async_trait]
impl Plugin for Player {
    fn card(&self) -> &'static Card {
        &STREAM
    }

    async fn run(&mut self, stop: &mut Stop) -> Result<()> {
        self.diary.lock().unwrap().push("runs");
        self.plug.sound.set_active(true);
        self.plug.show.playing(Playing {
            is_playing: true,
            ..Default::default()
        });
        match self.does.load(SeqCst) {
            RETURNS => return Ok(()),
            FAILS => bail!("no luck"),
            PANICS => panic!("on purpose"),
            IGNORES => std::future::pending().await,
            _ => stop.wait().await,
        }
        // Waiting once more doesn't take any longer.
        stop.wait().await;
        self.diary.lock().unwrap().push("ends");
        Ok(())
    }

    async fn rest(&mut self, stop: &mut Stop) {
        self.diary.lock().unwrap().push("rests");
        stop.wait().await;
    }
}

struct Life {
    room: Room,
    sound: Arc<MixerSlot>,
    does: Arc<AtomicU8>,
    diary: Arc<Mutex<Vec<&'static str>>>,
    shutdown: broadcast::Sender<()>,
    health: Arc<SubsystemHealth>,
    runner: Arc<tokio::sync::Mutex<Runner<Player>>>,
}

impl Life {
    fn new(name: &str) -> Life {
        let room = Room::new(name);
        let sound = MixerSlot::new();
        let (does, diary) = (Arc::new(AtomicU8::new(OBEYS)), Arc::default());
        let plug = room.desk.join(&STREAM, sound.clone());
        let runner = plug.runner(|plug| Player {
            plug,
            does: does.clone(),
            diary: Arc::clone(&diary),
        });
        Life {
            room,
            sound,
            does,
            diary,
            shutdown: broadcast::channel(1).0,
            health: Arc::new(SubsystemHealth::new()),
            runner: Arc::new(tokio::sync::Mutex::new(runner)),
        }
    }

    /// Starts it the way the manager does.
    fn start(&self) -> JoinHandle<Result<()>> {
        let runner = self.runner.clone();
        let ctx = SubsystemContext {
            name: "stream",
            shutdown: self.shutdown.subscribe(),
            health: self.health.clone(),
        };
        tokio::spawn(async move { runner.lock().await.run(ctx).await })
    }

    fn switch(&self, on: bool) {
        self.room.desk.change("stream", Change::power(on)).unwrap();
    }

    async fn wrote(&self, expected: &[&str]) {
        for _ in 0..200 {
            if *self.diary.lock().unwrap() == expected {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(*self.diary.lock().unwrap(), expected);
    }

    /// What it showed last.
    fn shown(&mut self) -> Playing {
        let news = self.room.news();
        let last = news.into_iter().rev().find_map(|m| match m {
            ServerMsg::Playing { playing, .. } => Some(*playing),
            _ => None,
        });
        last.expect("it showed nothing")
    }
}

#[tokio::test]
async fn the_switch_works_at_once() {
    let mut life = Life::new("switch");
    let task = life.start();
    life.wrote(&["runs"]).await;
    assert!(life.shown().is_playing);

    life.switch(false);
    life.wrote(&["runs", "ends", "rests"]).await;
    let off = life.shown();
    assert!(!off.is_playing && !life.sound.is_active(), "it is silent");
    assert_eq!(off.prompt.title, "Stream is off");
    assert_eq!(off.prompt.buttons[0].press, Press::TurnOn);
    let state = SubsystemState::from_u8(life.health.state.load(SeqCst));
    assert_eq!(state, SubsystemState::Stopped);

    life.switch(true);
    life.wrote(&["runs", "ends", "rests", "runs"]).await;
    life.shutdown.send(()).unwrap();
    let end = timeout(Duration::from_secs(1), task).await;
    assert!(end.unwrap().unwrap().is_ok());
    assert!(!life.sound.is_active());
}

#[tokio::test]
async fn one_that_does_not_stop_is_stopped() {
    let life = Life::new("ignores");
    life.does.store(IGNORES, SeqCst);
    let task = life.start();
    life.wrote(&["runs"]).await;
    life.switch(false);
    life.wrote(&["runs", "rests"]).await;
    assert!(!life.sound.is_active());
    life.switch(true);
    life.wrote(&["runs", "rests", "runs"]).await;
    life.shutdown.send(()).unwrap();
    let end = timeout(Duration::from_secs(4), task).await;
    assert!(end.unwrap().unwrap().is_ok());
}

#[tokio::test]
async fn something_that_is_off_never_runs() {
    let mut life = Life::new("off");
    life.switch(false);
    let task = life.start();
    life.wrote(&["rests"]).await;
    assert!(!life.shown().is_playing);
    life.shutdown.send(()).unwrap();
    assert!(timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap()
        .is_ok());
    life.wrote(&["rests"]).await;
}

#[tokio::test]
async fn whatever_goes_wrong_it_is_silent_and_starts_again() {
    for (what, name) in [(RETURNS, "returns"), (FAILS, "fails"), (PANICS, "panics")] {
        let mut life = Life::new(name);
        life.does.store(what, SeqCst);
        let end = life.start().await;
        // The manager starts it again after an error or a panic, but not after a clean end.
        assert!(!matches!(end, Ok(Ok(()))), "{name}");
        assert!(!life.sound.is_active(), "{name}");
        let broken = life.shown();
        assert!(!broken.is_playing, "{name}");
        assert_eq!(broken.prompt.title, "Stream has stopped", "{name}");

        life.does.store(OBEYS, SeqCst);
        let task = life.start();
        life.wrote(&["runs", "runs"]).await;
        life.shutdown.send(()).unwrap();
        assert!(task.await.unwrap().is_ok());
    }
}
