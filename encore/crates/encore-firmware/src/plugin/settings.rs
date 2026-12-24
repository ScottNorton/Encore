//! The settings file, and everyone who has to know when it changes.

use super::lock;
use anyhow::{ensure, Context, Result};

use encore_common::config::{remove_private, EncoreConfigFile};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

type Listener = Box<dyn Fn(&EncoreConfigFile) + Send + Sync>;

pub struct SettingsFile {
    path: PathBuf,
    /// Reading, changing and saving is one step, or two changes at once could undo each other.
    /// Says whether the file has been erased.
    changing: Mutex<bool>,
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

    /// The settings, or the defaults if the file can't be read.
    pub fn read(&self) -> EncoreConfigFile {
        self.try_read().unwrap_or_default()
    }

    pub fn try_read(&self) -> Result<EncoreConfigFile> {
        EncoreConfigFile::load(&self.path)
    }

    /// Changes something, saves it, and tells everyone.
    ///
    /// This refuses if there is a file that can't be read, for example after a typo, because
    /// everything else in it would be lost.
    pub fn change(&self, how: impl FnOnce(&mut EncoreConfigFile)) -> Result<()> {
        self.save(|old| {
            let mut config = old.context("the settings can't be read")?;
            how(&mut config);
            Ok(config)
        })
    }

    /// The same for what has to be saved in any case. If the old settings can't be read, this
    /// starts over with the defaults, and the old file is kept under another name.
    pub fn replace(&self, how: impl FnOnce(&mut EncoreConfigFile)) -> Result<()> {
        self.save(|old| {
            let mut config = old.unwrap_or_default();
            how(&mut config);
            Ok(config)
        })
    }

    fn save(
        &self,
        make: impl FnOnce(Result<EncoreConfigFile>) -> Result<EncoreConfigFile>,
    ) -> Result<()> {
        let erased = lock(&self.changing);
        ensure!(!*erased, "the settings have been erased");
        let config = make(self.try_read())?;
        config.save(&self.path)?;
        for tell in lock(&self.listeners).iter() {
            tell(&config);
        }
        Ok(())
    }

    /// Removes the file, with everything in it, and damaged or unfinished ones. From then on nothing
    /// is saved until the speaker has restarted, because it only asks its next owner for
    /// everything if there is no file.
    pub fn erase(&self) {
        let mut erased = lock(&self.changing);
        *erased = true;
        self.remove();
    }

    fn remove(&self) {
        let _ = remove_private(&self.path);
        for copy in EncoreConfigFile::damaged_copies(&self.path) {
            let _ = std::fs::remove_file(copy);
        }
    }

    /// Calls `tell` whenever the settings are saved, whether they are different or not.
    pub fn on_change(&self, tell: impl Fn(&EncoreConfigFile) + Send + Sync + 'static) {
        lock(&self.listeners).push(Box::new(tell));
    }

    /// The part of the settings that `pick` returns, now and whenever it is different.
    pub fn follow<T>(&self, pick: fn(&EncoreConfigFile) -> T) -> watch::Receiver<T>
    where
        T: PartialEq + Send + Sync + 'static,
    {
        // Nothing may be saved between looking and listening.
        let _wait = lock(&self.changing);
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
            let file = SettingsFile::at(std::env::temp_dir().join(name));
            file.remove();
            Scratch(file)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            self.0.remove();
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
    fn a_damaged_file_only_makes_way_for_something_important() {
        let file = Scratch::new("damaged");
        let damaged = "[network]\nwifi_password = secret";
        std::fs::write(&file.0.path, damaged).unwrap();
        let refused = file.0.change(|c| c.spotify.enabled = false).unwrap_err();
        assert_eq!(std::fs::read_to_string(&file.0.path).unwrap(), damaged);
        let why = format!("{refused:#}");
        assert!(why.contains("line 2") && !why.contains("secret"), "{why}");
        file.0
            .replace(|c| c.device.name = "Kitchen".into())
            .unwrap();
        assert_eq!(file.0.read().device.name, "Kitchen");
        // Nothing in it is lost, until everything has to go.
        let [kept, ..] = EncoreConfigFile::damaged_copies(&file.0.path);
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), damaged);
        file.0.erase();
        assert_eq!(file.0.read().device.name, "Encore");
        assert!(!kept.exists());
    }

    #[test]
    fn a_reset_stays_a_reset() {
        let file = Scratch::new("reset");
        file.0.change(|c| c.device.name = "Kitchen".into()).unwrap();
        file.0.erase();
        assert_eq!(file.0.read().device.name, "Encore");
        // Whoever was about to save something is too late.
        assert!(file.0.change(|c| c.spotify.enabled = false).is_err());
        assert!(file.0.replace(|c| c.spotify.enabled = false).is_err());
        assert!(!file.0.path.exists());
    }

    #[test]
    fn changes_at_the_same_time_all_count() {
        let file = Scratch::new("race");
        let raise = || (0..20).for_each(|_| drop(file.0.change(|c| c.audio.volume_ring_step += 1)));
        let before = file.0.read().audio.volume_ring_step;
        std::thread::scope(|s| {
            s.spawn(raise);
            s.spawn(raise);
        });
        assert_eq!(file.0.read().audio.volume_ring_step, before + 40);
    }
}
