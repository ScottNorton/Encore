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
    /// The one expected here before stays remembered at its other addresses. All speakers
    /// share one address on their own Wi-Fi, so it may well be a different, healthy one.
    pub fn replace(&self, address: &Address, identity: &Identity) -> Result<(), LinkError> {
        let _lock = self.lock();
        let mut speakers = self.read()?;
        speakers.insert(address.to_string(), STANDARD.encode(identity.der()));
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
