//! The settings file, and everyone who has to know when it changes.

use anyhow::Result;
use encore_common::config::EncoreConfigFile;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::watch;

type Listener = Box<dyn Fn(&EncoreConfigFile) + Send + Sync>;

pub struct SettingsFile {
    path: PathBuf,
    /// Reading, changing and saving is one step, or two changes at once could undo each other.
    changing: Mutex<()>,
    listeners: Mutex<Vec<Listener>>,
}

impl SettingsFile {
    pub fn at(path: impl Into<PathBuf>) -> Arc<SettingsFile> {
        Arc::new(SettingsFile {
            path: path.into(),
            changing: Mutex::default(),
            listeners: Mutex::default(),
        })
    }

    pub fn read(&self) -> EncoreConfigFile {
        EncoreConfigFile::load(&self.path).unwrap_or_default()
    }

    /// Changes something, saves it, and tells everyone.
    pub fn change(&self, how: impl FnOnce(&mut EncoreConfigFile)) -> Result<EncoreConfigFile> {
        let _one_at_a_time = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        let mut config = self.read();
        how(&mut config);
        config.save(&self.path)?;
        for tell in self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
        {
            tell(&config);
        }
        Ok(config)
    }

    /// Calls `tell` whenever the settings are saved, whether they are different or not.
    pub fn on_change(&self, tell: impl Fn(&EncoreConfigFile) + Send + Sync + 'static) {
        let mut listeners = self
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        listeners.push(Box::new(tell));
    }

    /// The part of the settings that `pick` returns, now and whenever it is different.
    pub fn follow<T>(&self, pick: fn(&EncoreConfigFile) -> T) -> watch::Receiver<T>
    where
        T: PartialEq + Send + Sync + 'static,
    {
        let (tx, rx) = watch::channel(pick(&self.read()));
        self.on_change(move |config| {
            let new = pick(config);
            tx.send_if_modified(|old| {
                let changed = *old != new;
                *old = new;
                changed
            });
        });
        rx
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A settings file of its own for each test, gone when the test is over.
    pub struct Scratch(pub Arc<SettingsFile>);

    impl Scratch {
        pub fn new(name: &str) -> Scratch {
            let name = format!("encore-settings-{name}-{}.toml", std::process::id());
            let path = std::env::temp_dir().join(name);
            let _ = std::fs::remove_file(&path);
            Scratch(SettingsFile::at(path))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0.path);
        }
    }

    #[test]
    fn only_those_who_care_hear_about_a_change() {
        let file = Scratch::new("follow");
        let mut name = file.0.follow(|c| c.device.name.clone());
        let loudness = file.0.follow(|c| c.spotify.loudness.clone());
        assert_eq!(*name.borrow(), "Encore");
        file.0.change(|c| c.device.name = "Kitchen".into()).unwrap();
        assert!(name.has_changed().unwrap());
        assert_eq!(*name.borrow_and_update(), "Kitchen");
        assert!(!loudness.has_changed().unwrap());
        assert_eq!(file.0.read().device.name, "Kitchen");
        // Whoever comes later starts with what is saved.
        assert_eq!(
            *file.0.follow(|c| c.device.name.clone()).borrow(),
            "Kitchen"
        );
    }

    #[test]
    fn changes_at_the_same_time_all_count() {
        let file = Scratch::new("race");
        let raise = || (0..20).for_each(|_| drop(file.0.change(|c| c.audio.master_volume += 1)));
        let before = file.0.read().audio.master_volume;
        std::thread::scope(|s| {
            s.spawn(raise);
            s.spawn(raise);
        });
        assert_eq!(file.0.read().audio.master_volume, before + 40);
    }
}
