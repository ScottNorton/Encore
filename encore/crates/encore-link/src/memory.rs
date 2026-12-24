//! The speakers the app remembers, in one small file.

use crate::address::Address;
use crate::identity::Identity;
use base64::{engine::general_purpose::STANDARD, Engine};
use encore_common::app_link::LinkError;
use std::collections::BTreeMap;
use std::fmt::Display;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// Address to certificate, the latter as base64.
type Speakers = BTreeMap<String, String>;

pub struct Memory {
    file: PathBuf,
    /// Held while the file is read, changed and written back.
    lock: Mutex<()>,
}

impl Memory {
    pub fn new(file: PathBuf) -> Self {
        Self {
            file,
            lock: Mutex::new(()),
        }
    }

    /// Who is expected at this address.
    pub fn expected_at(&self, address: &Address) -> Result<Option<Identity>, LinkError> {
        let _lock = self.lock();
        match self.read()?.get(&address.to_string()) {
            Some(text) => {
                let der = STANDARD.decode(text).map_err(|e| self.problem(e))?;
                Ok(Some(Identity::new(der.into())))
            }
            None => Ok(None),
        }
    }

    pub fn is_empty(&self) -> Result<bool, LinkError> {
        let _lock = self.lock();
        Ok(self.read()?.is_empty())
    }

    /// Is this a speaker the app has been connected to, at whatever address?
    pub fn knows(&self, identity: &Identity) -> Result<bool, LinkError> {
        let _lock = self.lock();
        let text = STANDARD.encode(identity.der());
        Ok(self.read()?.values().any(|known| *known == text))
    }

    /// Remembers a speaker at an address that has none yet. Never replaces one.
    pub fn add(&self, address: &Address, identity: &Identity) -> Result<(), LinkError> {
        let _lock = self.lock();
        let mut speakers = self.read()?;
        let text = STANDARD.encode(identity.der());
        let there = speakers
            .entry(address.to_string())
            .or_insert_with(|| text.clone());
        if *there != text {
            return Err(self.problem("another connection remembered a different speaker"));
        }
        self.write(&speakers)
    }

    /// Expects this speaker at this address from now on. Only the owner may decide that.
    ///
    /// If the app has not used it at an address of its own yet, it takes the place of the one
    /// expected here before. That one is forgotten everywhere, or whoever has a copy of its key
    /// could go on using it. The worst that can happen is that the app asks once more.
    ///
    /// This doesn't hold for the addresses that all speakers share. There, the one before is
    /// most likely another speaker that is still in use.
    pub fn replace(&self, address: &Address, identity: &Identity) -> Result<(), LinkError> {
        let _lock = self.lock();
        let mut speakers = self.read()?;
        let new = STANDARD.encode(identity.der());
        let is_in_use = speakers.iter().any(|(at, known)| {
            let is_shared = Address::parse(at).is_ok_and(|at| at.is_shared());
            *known == new && !is_shared
        });
        let old = speakers.insert(address.to_string(), new.clone());
        let gone = old.filter(|old| *old != new && !is_in_use && !address.is_shared());
        if let Some(gone) = gone {
            speakers.retain(|_, known| *known != gone);
        }
        self.write(&speakers)
    }

    fn lock(&self) -> MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A damaged file is an error. Taking it for an empty one would make the app accept
    /// anybody as new.
    fn read(&self) -> Result<Speakers, LinkError> {
        match fs::read(&self.file) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| self.problem(e)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Speakers::new()),
            Err(e) => Err(self.problem(e)),
        }
    }

    /// Writes a new file and moves it over the old one, so that a crash leaves one of the two.
    fn write(&self, speakers: &Speakers) -> Result<(), LinkError> {
        let write = || -> std::io::Result<()> {
            if let Some(folder) = self.file.parent() {
                fs::create_dir_all(folder)?;
            }
            let new: &Path = &self.file.with_extension("new");
            let mut file = fs::File::create(new)?;
            file.write_all(&serde_json::to_vec_pretty(speakers)?)?;
            file.sync_all()?;
            drop(file);
            fs::rename(new, &self.file)
        };
        write().map_err(|e| self.problem(e))
    }

    fn problem(&self, what: impl Display) -> LinkError {
        LinkError::Memory {
            detail: format!("{} ({what})", self.file.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "192.168.1.5";
    const HOME_BY_NAME: &str = "kitchen.local";
    const SETUP: &str = "192.168.43.1";

    struct Folder(PathBuf);

    impl Drop for Folder {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn memory(name: &str) -> (Memory, Folder) {
        let folder = format!("encore-memory-{}-{name}", std::process::id());
        let folder = std::env::temp_dir().join(folder);
        (Memory::new(folder.join("speakers.json")), Folder(folder))
    }

    fn at(address: &str) -> Address {
        Address::parse(address).unwrap()
    }

    fn speaker(name: &'static str) -> Identity {
        Identity::new(name.as_bytes().into())
    }

    #[test]
    fn a_replaced_certificate_is_forgotten_everywhere() {
        let (memory, _folder) = memory("replaced");
        let (old, new, other) = (speaker("old"), speaker("new"), speaker("other"));
        for address in [HOME, HOME_BY_NAME, SETUP] {
            memory.add(&at(address), &old).unwrap();
        }
        memory.add(&at("192.168.1.6"), &other).unwrap();

        memory.replace(&at(HOME), &new).unwrap();
        assert!(!memory.knows(&old).unwrap());
        assert_eq!(memory.expected_at(&at(HOME)).unwrap(), Some(new));
        assert_eq!(memory.expected_at(&at(HOME_BY_NAME)).unwrap(), None);
        assert!(memory.knows(&other).unwrap());
    }

    #[test]
    fn also_after_the_speaker_was_set_up_again() {
        let (memory, _folder) = memory("set-up-again");
        let (old, new) = (speaker("old"), speaker("new"));
        for address in [HOME, HOME_BY_NAME, SETUP] {
            memory.add(&at(address), &old).unwrap();
        }
        // On its own Wi-Fi it may be another speaker, so the old one stays for now.
        memory.replace(&at(SETUP), &new).unwrap();
        assert_eq!(memory.expected_at(&at(HOME)).unwrap(), Some(old.clone()));

        memory.replace(&at(HOME), &new).unwrap();
        assert!(!memory.knows(&old).unwrap());
    }

    #[test]
    fn two_speakers_can_change_places() {
        let (memory, _folder) = memory("change-places");
        let (one, two) = (speaker("one"), speaker("two"));
        let (here, there) = (at(HOME), at("192.168.1.6"));
        memory.add(&here, &one).unwrap();
        memory.add(&at(HOME_BY_NAME), &one).unwrap();
        memory.add(&there, &two).unwrap();
        memory.replace(&here, &two).unwrap();
        assert!(memory.knows(&one).unwrap(), "it is still in use");
        assert_eq!(memory.expected_at(&here).unwrap(), Some(two));
    }

    #[test]
    fn accepting_the_same_one_again_changes_nothing() {
        let (memory, _folder) = memory("same");
        let one = speaker("one");
        memory.add(&at(HOME), &one).unwrap();
        memory.replace(&at(HOME), &one).unwrap();
        assert_eq!(memory.expected_at(&at(HOME)).unwrap(), Some(one));
    }
}
