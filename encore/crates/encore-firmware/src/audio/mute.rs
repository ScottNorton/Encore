//! Whether the microphones are switched off, and who may switch them on again.
//!
//! Whoever presses the button on the speaker wants quiet in that room. So nothing that comes over the
//! network undoes that, and neither does a restart: anyone at home can start one. What was muted from
//! afar can be undone from everywhere.

use crate::plugin::lock;
use encore_common::config::{has_private, remove_private, write_private};
use std::io::Result;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use tracing::{info, warn};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mute {
    Off,
    FromAfar,
    AtTheSpeaker,
}

#[derive(Clone)]
pub struct MicMute(Arc<Inner>);

struct Inner {
    /// It is there while they are muted at the speaker. What is in it doesn't matter.
    file: PathBuf,
    /// Whoever changes the file holds this.
    saving: Mutex<()>,
    now: watch::Sender<Mute>,
    /// The same for whoever has no time to wait, such as the thread that listens.
    is_muted: Arc<AtomicBool>,
}

impl MicMute {
    pub fn open(file: PathBuf) -> MicMute {
        // If nobody can tell, they stay off. The folder is only missing if the storage is.
        let has_storage = file.parent().is_some_and(|folder| folder.is_dir());
        let was_pressed = !has_storage || has_private(&file).unwrap_or(true);
        let now = if was_pressed {
            info!("Microphones: still muted at the speaker");
            Mute::AtTheSpeaker
        } else {
            Mute::Off
        };
        MicMute(Arc::new(Inner {
            file,
            saving: Mutex::default(),
            now: watch::Sender::new(now),
            is_muted: Arc::new(AtomicBool::new(was_pressed)),
        }))
    }

    /// What it is now, and whenever somebody has tried to change it.
    pub fn follow(&self) -> watch::Receiver<Mute> {
        self.0.now.subscribe()
    }

    /// Everyone who listens gets silence as soon as this is true.
    pub fn is_muted(&self) -> Arc<AtomicBool> {
        self.0.is_muted.clone()
    }

    fn change(&self, how: impl FnOnce(Mute) -> Mute) -> Mute {
        // Also if it stays the same: whoever has asked for something else gets to know that.
        self.0.now.send_modify(|now| {
            *now = how(*now);
            self.0.is_muted.store(*now != Mute::Off, Ordering::Release);
        });
        *self.0.now.borrow()
    }

    /// Somebody wants this from afar.
    pub fn ask(&self, muted: bool) {
        let now = self.change(|now| match (now, muted) {
            (Mute::AtTheSpeaker, _) => Mute::AtTheSpeaker,
            (_, true) => Mute::FromAfar,
            (_, false) => Mute::Off,
        });
        if now == Mute::AtTheSpeaker && !muted {
            info!("Microphones: they stay off, because they were muted at the speaker");
        }
    }

    /// The button on the speaker was pressed. If something else could have made it look like that, it
    /// `is_certain` no more, and then it only mutes.
    pub fn press(&self, is_certain: bool) {
        let now = self.change(|now| match now {
            Mute::Off => Mute::AtTheSpeaker,
            _ if is_certain => Mute::Off,
            _ => Mute::AtTheSpeaker,
        });
        info!("Button: microphones {now:?}, certain: {is_certain}");
        let me = self.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(e) = me.save() {
                warn!("Microphones: a restart won't know about the button: {e}");
            }
        });
    }

    /// Writes down what it is by now, so that the last press wins.
    fn save(&self) -> Result<()> {
        let _only_one = lock(&self.0.saving);
        let now = *self.0.now.borrow();
        match now {
            Mute::AtTheSpeaker => write_private(&self.0.file, b"muted\n"),
            _ => remove_private(&self.0.file),
        }
    }

    /// For a factory reset: after the restart, they are on again.
    pub fn forget(&self) -> Result<()> {
        let _only_one = lock(&self.0.saving);
        remove_private(&self.0.file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn mute(name: &str) -> MicMute {
        let folder = format!("encore-mute-{name}-{}", std::process::id());
        let folder = std::env::temp_dir().join(folder);
        std::fs::remove_dir_all(&folder).ok();
        std::fs::create_dir_all(&folder).unwrap();
        MicMute::open(folder.join("muted"))
    }

    fn now(mute: &MicMute) -> Mute {
        let now = *mute.follow().borrow();
        assert_eq!(
            mute.is_muted().load(Ordering::Acquire),
            now != Mute::Off,
            "whoever listens knows the same"
        );
        now
    }

    fn after_restart(mute: &MicMute) -> Mute {
        now(&MicMute::open(mute.0.file.clone()))
    }

    async fn saved(mute: &MicMute, wanted: Mute) {
        let start = Instant::now();
        while after_restart(mute) != wanted {
            assert!(start.elapsed() < Duration::from_secs(5), "{wanted:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn only_the_button_undoes_the_button() {
        let mute = mute("button");
        assert_eq!(now(&mute), Mute::Off);
        mute.press(true);
        assert_eq!(now(&mute), Mute::AtTheSpeaker);
        // Whatever they try, and in whatever order.
        for muted in [false, true, false, false] {
            let mut follow = mute.follow();
            mute.ask(muted);
            assert_eq!(now(&mute), Mute::AtTheSpeaker);
            assert!(follow.has_changed().unwrap(), "the page gets an answer");
            follow.borrow_and_update();
        }
        saved(&mute, Mute::AtTheSpeaker).await;
        let again = MicMute::open(mute.0.file.clone());
        again.ask(false);
        assert_eq!(now(&again), Mute::AtTheSpeaker);
        again.press(true);
        assert_eq!(now(&again), Mute::Off);
        saved(&again, Mute::Off).await;
    }

    #[tokio::test]
    async fn from_afar_it_works_as_before() {
        let mute = mute("afar");
        mute.ask(true);
        assert_eq!(now(&mute), Mute::FromAfar);
        assert_eq!(after_restart(&mute), Mute::Off);
        mute.ask(false);
        assert_eq!(now(&mute), Mute::Off);
        // The button works the other way round then, too.
        mute.ask(true);
        mute.press(true);
        assert_eq!(now(&mute), Mute::Off);
    }

    #[tokio::test]
    async fn a_press_that_isnt_certain_only_mutes() {
        let mute = mute("certain");
        mute.press(false);
        mute.press(false);
        assert_eq!(now(&mute), Mute::AtTheSpeaker);
        saved(&mute, Mute::AtTheSpeaker).await;
        mute.press(true);
        assert_eq!(now(&mute), Mute::Off);
        // Somebody at the speaker wants it, too.
        mute.ask(true);
        mute.press(false);
        assert_eq!(now(&mute), Mute::AtTheSpeaker);
    }

    #[tokio::test]
    async fn if_nobody_can_tell_they_stay_off() {
        let mute = mute("unclear");
        assert_eq!(after_restart(&mute), Mute::Off);
        // The power was cut while it was saved.
        std::fs::write(mute.0.file.with_extension("tmp"), "").unwrap();
        assert_eq!(after_restart(&mute), Mute::AtTheSpeaker);
        mute.forget().unwrap();
        assert_eq!(after_restart(&mute), Mute::Off);
        // The storage is missing.
        std::fs::remove_dir_all(mute.0.file.parent().unwrap()).unwrap();
        assert_eq!(after_restart(&mute), Mute::AtTheSpeaker);
    }

    #[tokio::test]
    async fn the_last_press_is_saved() {
        let mute = mute("last");
        for _ in 0..21 {
            mute.press(true);
        }
        saved(&mute, Mute::AtTheSpeaker).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(after_restart(&mute), Mute::AtTheSpeaker);
    }

    #[tokio::test]
    async fn it_holds_without_storage() {
        // A folder can't be in a file.
        let file = std::env::temp_dir().join(format!("encore-mute-full-{}", std::process::id()));
        std::fs::write(&file, "").unwrap();
        let mute = MicMute::open(file.join("muted"));
        assert_eq!(now(&mute), Mute::AtTheSpeaker);
        assert!(mute.save().is_err());
        mute.ask(false);
        assert_eq!(now(&mute), Mute::AtTheSpeaker);
        std::fs::remove_file(&file).ok();
    }

    #[tokio::test]
    async fn a_factory_reset_lifts_it_with_the_restart() {
        let mute = mute("reset");
        mute.press(true);
        saved(&mute, Mute::AtTheSpeaker).await;
        mute.forget().unwrap();
        assert_eq!(now(&mute), Mute::AtTheSpeaker);
        assert_eq!(after_restart(&mute), Mute::Off);
    }
}
