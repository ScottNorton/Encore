//! The key that Home Assistant and the speaker share, if the protocol can encrypt.
//!
//! Whoever has it hears what is said near the speaker, and the dashboard has no login. So:
//!
//! - The speaker only makes one, or a new one, once somebody presses the button on it. See
//!   [`crate::press`].
//! - Only the page that has asked for it gets to see it, once, and soon. After that, there is no way
//!   to get it out of here. Whoever has lost it makes a new one.
//! - It is in a file of its own that only root can read. It isn't in the settings, in the log, or in
//!   anything that is sent to dashboards.

use crate::plugin::lock;
use crate::press::{new_id, Id, Press, Progress, Refusal};
use anyhow::{ensure, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use encore_common::config::{remove_private, write_private};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tracing::{info, warn};

pub const FILE: &str = "/lsync/encore/esphome_key";
/// How long the page may take to fetch a new key. It asks once a second.
const FRESH: Duration = Duration::from_secs(30);

/// Without `Debug` that would show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Key(Arc<[u8; 32]>);

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key")
    }
}

impl Key {
    pub fn random() -> Result<Key> {
        Ok(Key(Arc::new(crate::noise::random_key32()?)))
    }

    /// Home Assistant's library takes a key of zeros for "no key yet", so that isn't one.
    pub fn from_file(bytes: &[u8]) -> Option<Key> {
        let bytes: [u8; 32] = bytes.try_into().ok()?;
        (bytes != [0; 32]).then(|| Key(Arc::new(bytes)))
    }

    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// The way people enter it in Home Assistant.
    pub fn text(&self) -> String {
        STANDARD.encode(self.bytes())
    }
}

/// A new key that is waiting for the page that has asked for it.
struct Fresh {
    id: Id,
    key: Key,
    until: Instant,
}

pub struct KeyStore {
    file: PathBuf,
    press: &'static Press,
    key: watch::Sender<Option<Key>>,
    /// Whoever changes the file holds this.
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    fresh: Option<Fresh>,
    /// After a factory reset, no key is made until the speaker has started again.
    erased: bool,
}

impl KeyStore {
    pub fn open(file: PathBuf, press: &'static Press) -> Arc<KeyStore> {
        let key = std::fs::read(&file).ok();
        let key = key.and_then(|bytes| Key::from_file(&bytes));
        Arc::new(KeyStore {
            file,
            press,
            key: watch::Sender::new(key),
            state: Mutex::default(),
        })
    }

    /// The key as it is now, and whenever it changes.
    pub fn follow(&self) -> watch::Receiver<Option<Key>> {
        self.key.subscribe()
    }

    /// Somebody wants a new key. It is made once the button is pressed, or not at all.
    pub fn ask(self: &Arc<Self>) -> Result<Result<Id, Refusal>> {
        let id = new_id()?;
        let pressed = match self.press.begin(Instant::now(), id.clone()) {
            Ok(pressed) => pressed,
            Err(refusal) => return Ok(Err(refusal)),
        };
        info!("Voice: asked for a new key, waiting for a long press of the Bluetooth button");
        let (me, whose) = (self.clone(), id.clone());
        tokio::spawn(async move {
            if pressed.await.is_err() {
                info!("Voice: no press, the key stays as it is");
                return;
            }
            let store = me.clone();
            let made = tokio::task::spawn_blocking(move || store.replace(whose)).await;
            let result = match made.map_err(anyhow::Error::from).and_then(|made| made) {
                Ok(()) => {
                    info!("Voice: button pressed, there is a new key");
                    Ok(())
                }
                Err(e) => {
                    warn!("Voice: could not make a new key: {e:#}");
                    Err("Could not save, nothing changed".to_string())
                }
            };
            me.press.finish(Instant::now(), result);
            tokio::time::sleep(FRESH).await;
            lock(&me.state)
                .fresh
                .take_if(|fresh| Instant::now() >= fresh.until);
        });
        Ok(Ok(id))
    }

    fn replace(&self, id: Id) -> Result<()> {
        let key = Key::random()?;
        let mut state = lock(&self.state);
        ensure!(!state.erased, "the speaker is being reset");
        write_private(&self.file, key.bytes())?;
        self.key.send_replace(Some(key.clone()));
        let until = Instant::now() + FRESH;
        state.fresh = Some(Fresh { id, key, until });
        Ok(())
    }

    pub fn progress(&self, id: &str) -> Progress {
        self.press.progress(Instant::now(), id)
    }

    /// The new key, for the page that has asked for it. It works only once.
    pub fn collect(&self, id: &str) -> Option<Key> {
        let mine = |fresh: &mut Fresh| fresh.id == id && Instant::now() < fresh.until;
        lock(&self.state).fresh.take_if(mine).map(|fresh| fresh.key)
    }

    pub fn cancel(&self, id: &str) {
        self.press.cancel(Instant::now(), id);
    }

    /// For a factory reset: the last owner's Home Assistant must not hear the next one.
    pub fn forget(&self) -> std::io::Result<()> {
        let mut state = lock(&self.state);
        state.erased = true;
        state.fresh = None;
        self.key.send_replace(None);
        remove_private(&self.file)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A store of its own, with a button of its own that has been read for a while.
    pub fn store(name: &str) -> Arc<KeyStore> {
        let folder = std::env::temp_dir().join(format!("encore-key-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let press: &'static Press = Box::leak(Box::new(Press::new()));
        press.no_event(Instant::now() - Duration::from_secs(20));
        press.no_event(Instant::now());
        KeyStore::open(folder.join("key"), press)
    }

    /// Somebody presses the button.
    pub fn press(store: &KeyStore) {
        store.press.no_event(Instant::now());
        assert!(store.press.pressed(Instant::now()));
    }

    async fn done(store: &KeyStore, id: &str) {
        while store.progress(id) != Progress::Done {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn only_a_press_makes_a_key_and_only_who_asked_gets_it_once() {
        let store = store("press");
        let mut follow = store.follow();
        assert!(follow.borrow().is_none());
        let id = store.ask().unwrap().unwrap();
        // Nobody else can slip in.
        assert_eq!(store.ask().unwrap(), Err(Refusal::Busy));
        assert!(store.collect(&id).is_none() && !store.file.exists());

        press(&store);
        done(&store, &id).await;
        for wrong in ["", "x"] {
            assert!(store.collect(wrong).is_none());
        }
        let key = store.collect(&id).unwrap();
        assert!(store.collect(&id).is_none(), "only once");
        assert_eq!(follow.borrow_and_update().as_ref(), Some(&key));
        assert_eq!(STANDARD.decode(key.text()).unwrap(), key.bytes());
        assert_eq!(format!("{key:?}"), "Key");

        // It is still there after a restart, and gone after a factory reset.
        let again = KeyStore::open(store.file.clone(), store.press);
        assert_eq!(again.follow().borrow().as_ref(), Some(&key));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&store.file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        store.forget().unwrap();
        assert!(!store.file.exists() && follow.borrow_and_update().is_none());
        // Somebody presses the button just then.
        assert!(store.replace("late".into()).is_err());
        assert!(!store.file.exists() && store.collect("late").is_none());
    }

    #[tokio::test]
    async fn without_a_press_nothing_changes() {
        let store = store("no-press");
        let id = store.ask().unwrap().unwrap();
        store.cancel("someone else");
        assert!(matches!(store.progress(&id), Progress::Waiting { .. }));
        store.cancel(&id);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(store.follow().borrow().is_none() && !store.file.exists());
        assert!(store.collect(&id).is_none());
    }

    #[test]
    fn whoever_comes_too_late_gets_nothing() {
        let store = store("late");
        store.replace("id".into()).unwrap();
        lock(&store.state).fresh.as_mut().unwrap().until = Instant::now();
        assert!(store.collect("id").is_none());
    }

    #[test]
    fn a_broken_file_is_no_key() {
        for bytes in [vec![], vec![1; 31], vec![1; 33], vec![0; 32]] {
            assert!(Key::from_file(&bytes).is_none());
        }
    }
}
