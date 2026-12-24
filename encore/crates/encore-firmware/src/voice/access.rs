//! Who may hear the microphones: whoever has the key, or, with a protocol that has none, a single
//! address.
//!
//! The dashboard has no login, so everyone at home can change the settings. That mustn't be enough to
//! listen in. So:
//!
//! - Nobody may, until somebody has pressed the button on the speaker for it. See [`crate::press`].
//! - What was confirmed is in files of its own that only root can read. It isn't in the settings, so
//!   it doesn't matter who writes those, or how. [`super::Settings::door`] compares the two.
//! - Only the page that has asked for a key gets to see it, once, and soon. After that, there is no
//!   way to get it out of here. Whoever has lost it makes a new one.
//! - Whoever makes a key wants an encrypted connection. An address that was confirmed before that
//!   doesn't count any more, or everyone could go back to it.

use super::key::Key;
use crate::plugin::lock;
use crate::press::{new_id, Id, Press, Progress, Refusal};
use anyhow::{ensure, Result};
use encore_common::config::{parse_client_ip, remove_private, write_private};
use std::fmt;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tracing::{info, warn};

/// How long the page may take to fetch a new key. It asks once a second.
const FRESH: Duration = Duration::from_secs(30);

/// What somebody has confirmed at the speaker.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Allowed {
    pub key: Option<Key>,
    pub address: Option<Ipv4Addr>,
}

/// What somebody at the speaker has to confirm.
#[derive(Clone, Copy)]
pub enum Wish {
    NewKey,
    Address(Ipv4Addr),
}

impl fmt::Display for Wish {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Wish::NewKey => f.write_str("make a new key"),
            Wish::Address(address) => write!(f, "let {address} listen"),
        }
    }
}

/// A new key that is waiting for the page that has asked for it.
struct Fresh {
    id: Id,
    key: Key,
    until: Instant,
}

pub struct Access {
    key_file: PathBuf,
    address_file: PathBuf,
    press: &'static Press,
    allowed: watch::Sender<Allowed>,
    /// Whoever changes the files holds this.
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    fresh: Option<Fresh>,
    /// After a factory reset, nothing is confirmed until the speaker has started again.
    erased: bool,
}

/// The line feed shows that nothing is missing: the start of an address can be another one.
fn address_to_file(address: Ipv4Addr) -> String {
    format!("{address}\n")
}

fn address_from_file(text: &str) -> Option<Ipv4Addr> {
    let address = parse_client_ip(text)?;
    (address_to_file(address) == text).then_some(address)
}

impl Access {
    /// What can't be read isn't confirmed.
    pub fn open(folder: &Path, press: &'static Press) -> Arc<Access> {
        let key_file = folder.join("esphome_key");
        let address_file = folder.join("wyoming_address");
        let key = std::fs::read(&key_file).ok();
        let address = std::fs::read_to_string(&address_file).ok();
        let allowed = Allowed {
            key: key.and_then(|bytes| Key::from_file(&bytes)),
            address: address.and_then(|text| address_from_file(&text)),
        };
        Arc::new(Access {
            key_file,
            address_file,
            press,
            allowed: watch::Sender::new(allowed),
            state: Mutex::default(),
        })
    }

    /// What is confirmed now, and whenever that changes.
    pub fn follow(&self) -> watch::Receiver<Allowed> {
        self.allowed.subscribe()
    }

    /// It comes true once the button is pressed, or not at all. Whatever happens in the meantime, it is
    /// still this wish.
    pub fn ask(self: &Arc<Self>, wish: Wish) -> Result<Result<Id, Refusal>> {
        let id = new_id()?;
        let pressed = match self.press.begin(Instant::now(), id.clone()) {
            Ok(pressed) => pressed,
            Err(refusal) => return Ok(Err(refusal)),
        };
        info!("Voice: asked to {wish}, waiting for a long press of the Bluetooth button");
        let (me, whose) = (self.clone(), id.clone());
        tokio::spawn(async move {
            if pressed.await.is_err() {
                info!("Voice: no press, nothing changed");
                return;
            }
            let store = me.clone();
            let done = tokio::task::spawn_blocking(move || store.grant(wish, whose)).await;
            let result = match done.map_err(anyhow::Error::from).and_then(|done| done) {
                Ok(()) => {
                    info!("Voice: button pressed, done: {wish}");
                    Ok(())
                }
                Err(e) => {
                    warn!("Voice: could not {wish}: {e:#}");
                    Err("Could not save, try again".to_string())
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

    /// Only for somebody who has pressed the button.
    fn grant(&self, wish: Wish, id: Id) -> Result<()> {
        let mut state = lock(&self.state);
        ensure!(!state.erased, "the speaker is being reset");
        match wish {
            Wish::NewKey => {
                let key = Key::random()?;
                self.allowed.send_modify(|allowed| allowed.address = None);
                remove_private(&self.address_file)?;
                write_private(&self.key_file, key.bytes())?;
                self.allowed
                    .send_modify(|allowed| allowed.key = Some(key.clone()));
                let until = Instant::now() + FRESH;
                state.fresh = Some(Fresh { id, key, until });
            }
            Wish::Address(address) => {
                write_private(&self.address_file, address_to_file(address).as_bytes())?;
                self.allowed
                    .send_modify(|allowed| allowed.address = Some(address));
            }
        }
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
        self.allowed.send_replace(Allowed::default());
        // One that can't be removed mustn't save the other.
        let key = remove_private(&self.key_file);
        remove_private(&self.address_file).and(key)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const HOME: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 10);

    /// A store of its own, with a button of its own that has been read for a while.
    pub fn store(name: &str) -> Arc<Access> {
        let folder =
            std::env::temp_dir().join(format!("encore-access-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&folder).ok();
        std::fs::create_dir_all(&folder).unwrap();
        let press: &'static Press = Box::leak(Box::new(Press::new()));
        press.no_event(Instant::now() - Duration::from_secs(20));
        press.no_event(Instant::now());
        Access::open(&folder, press)
    }

    /// The same speaker after a restart.
    fn again(store: &Access) -> Allowed {
        let access = Access::open(store.key_file.parent().unwrap(), store.press);
        let allowed = access.follow().borrow().clone();
        allowed
    }

    /// Somebody presses the button.
    pub fn press(store: &Access) {
        store.press.no_event(Instant::now());
        assert!(store.press.pressed(Instant::now()));
    }

    pub async fn done(store: &Access, id: &str) {
        while store.progress(id) != Progress::Done {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn only_a_press_makes_a_key_and_only_who_asked_gets_it_once() {
        let store = store("key");
        let mut follow = store.follow();
        let id = store.ask(Wish::NewKey).unwrap().unwrap();
        // Nobody else can slip in.
        for wish in [Wish::NewKey, Wish::Address(HOME)] {
            assert_eq!(store.ask(wish).unwrap(), Err(Refusal::Busy));
        }
        assert!(store.collect(&id).is_none());
        assert_eq!(again(&store), Allowed::default());

        press(&store);
        done(&store, &id).await;
        for wrong in ["", "x"] {
            assert!(store.collect(wrong).is_none());
        }
        let key = store.collect(&id).unwrap();
        assert!(store.collect(&id).is_none(), "only once");
        assert_eq!(follow.borrow_and_update().key.as_ref(), Some(&key));
        assert_eq!(again(&store).key, Some(key));
    }

    #[tokio::test]
    async fn only_a_press_lets_an_address_listen() {
        let store = store("address");
        let id = store.ask(Wish::Address(HOME)).unwrap().unwrap();
        assert_eq!(store.follow().borrow().address, None);
        assert_eq!(again(&store), Allowed::default());
        press(&store);
        done(&store, &id).await;
        assert_eq!(store.follow().borrow().address, Some(HOME));
        assert_eq!(again(&store).address, Some(HOME));
        assert!(store.collect(&id).is_none(), "there is nothing to collect");
        #[cfg(unix)]
        for file in [&store.key_file, &store.address_file] {
            use std::os::unix::fs::PermissionsExt;
            store.grant(Wish::NewKey, "id".into()).unwrap();
            store.grant(Wish::Address(HOME), "id".into()).unwrap();
            let mode = std::fs::metadata(file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn without_a_press_nothing_changes() {
        for wish in [Wish::NewKey, Wish::Address(HOME)] {
            let store = store("no-press");
            let id = store.ask(wish).unwrap().unwrap();
            store.cancel("someone else");
            assert!(matches!(store.progress(&id), Progress::Waiting { .. }));
            store.cancel(&id);
            assert!(!store.press.pressed(Instant::now()), "nobody waits for it");
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(*store.follow().borrow(), Allowed::default());
            assert_eq!(again(&store), Allowed::default());
        }
    }

    #[tokio::test]
    async fn a_press_that_comes_too_late_changes_nothing() {
        let store = store("expired");
        let id = store.ask(Wish::Address(HOME)).unwrap().unwrap();
        let later = Instant::now() + crate::press::WAIT;
        store.press.no_event(later);
        assert!(!store.press.pressed(later));
        assert_eq!(store.progress(&id), Progress::Expired);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*store.follow().borrow(), Allowed::default());
    }

    #[test]
    fn with_a_new_key_the_address_is_out() {
        let store = store("both");
        store.grant(Wish::NewKey, "id".into()).unwrap();
        store.grant(Wish::Address(HOME), "id".into()).unwrap();
        let both = again(&store);
        assert!(both.key.is_some() && both.address.is_some());
        store.grant(Wish::NewKey, "id".into()).unwrap();
        let new = again(&store);
        assert!(new.key.is_some() && new.key != both.key && new.address.is_none());
        assert_eq!(*store.follow().borrow(), new);
    }

    #[test]
    fn a_factory_reset_forgets_everything_and_wins_against_a_press() {
        let store = store("reset");
        store.grant(Wish::NewKey, "id".into()).unwrap();
        store.grant(Wish::Address(HOME), "id".into()).unwrap();
        store.forget().unwrap();
        // Somebody presses the button just then.
        for wish in [Wish::NewKey, Wish::Address(HOME)] {
            assert!(store.grant(wish, "late".into()).is_err());
        }
        assert_eq!(*store.follow().borrow(), Allowed::default());
        assert_eq!(again(&store), Allowed::default());
        assert!(!store.key_file.exists() && !store.address_file.exists());
        assert!(store.collect("late").is_none());
        store.forget().unwrap(); // a second try is fine
    }

    #[tokio::test]
    async fn a_press_after_a_factory_reset_confirms_nothing() {
        for wish in [Wish::NewKey, Wish::Address(HOME)] {
            let store = store("reset-first");
            let id = store.ask(wish).unwrap().unwrap();
            store.forget().unwrap();
            press(&store);
            while store.progress(&id) == Progress::Working {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(matches!(store.progress(&id), Progress::Failed(_)));
            assert_eq!(*store.follow().borrow(), Allowed::default());
            assert_eq!(again(&store), Allowed::default());
        }
    }

    #[test]
    fn a_key_that_cant_be_saved_is_none() {
        let store = store("full");
        store.grant(Wish::NewKey, "id".into()).unwrap();
        store.grant(Wish::Address(HOME), "id".into()).unwrap();
        let old = store.collect("id").unwrap();
        // No file can take the place of a folder.
        std::fs::remove_file(&store.key_file).unwrap();
        std::fs::create_dir_all(store.key_file.join("x")).unwrap();
        assert!(store.grant(Wish::NewKey, "new".into()).is_err());
        assert!(store.collect("new").is_none());
        let now = store.follow().borrow().clone();
        assert_eq!((now.key, now.address), (Some(old), None));
    }

    #[test]
    fn whoever_comes_too_late_gets_nothing() {
        let store = store("late");
        store.grant(Wish::NewKey, "id".into()).unwrap();
        lock(&store.state).fresh.as_mut().unwrap().until = Instant::now();
        assert!(store.collect("id").is_none());
    }

    #[test]
    fn a_damaged_file_confirms_nothing() {
        assert_eq!(address_from_file("192.168.1.10\n"), Some(HOME));
        for text in [
            "",
            "\n",
            "192.168.1.1", // cut off
            "192.168.1.10\n\n",
            " 192.168.1.10\n",
            "192.168.1.10\n192.168.1.11\n",
            "0.0.0.0\n",
            "\0\0\0\0",
        ] {
            assert_eq!(address_from_file(text), None, "{text:?}");
        }
        let store = store("damaged");
        std::fs::write(&store.address_file, [0xff; 13]).unwrap();
        std::fs::write(&store.key_file, [1; 31]).unwrap();
        assert_eq!(again(&store), Allowed::default());
    }
}
