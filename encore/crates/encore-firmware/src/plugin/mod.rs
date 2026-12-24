//! The socket that every service plugs into.
//!
//! ```text
//!                 ┌───────────── card: who it is, its switch, its settings
//!                 │
//!  service ──► plugin ──► sound ────────► mixer
//!  (Spotify,      │  ◄─── orders ◄──┐
//!   a phone,      │  ───► playing ──┴── desk ◄──► dashboards, button, Home Assistant, group
//!   ...)          │  ◄──► volume         │
//!                 │                      └── turns: who may play
//!                 └── anything else is its own business
//! ```
//!
//! A plugin is part of Encore, not something to install: Encore runs as root on a device with
//! microphones, so code from elsewhere has no business in here. `docs/plugins.md` says how to add
//! one.
//!
//! - [`card`]: who a service is, fixed when Encore is built.
//! - [`desk`]: what all services are doing, and which one gets an order.
//! - [`turns`]: who may play.
//! - [`settings`]: the settings file, and everyone who has to know when it changes.
//! - [`sign`]: what others see of it on the network.
//! - [`quota`]: how much others may write to the log.

pub mod card;
pub mod desk;
pub mod quota;
pub mod settings;
pub mod sign;
pub mod turns;

use crate::audio::mixer::MixerSlot;
use crate::subsystem::{Subsystem, SubsystemContext};
use anyhow::{bail, Result};
use card::Card;
use desk::Desk;
use encore_common::protocol::SubsystemState;
use encore_common::service::{Order, Playing};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep_until, Instant};
use tracing::warn;

/// What is behind the lock stays usable, even if someone has panicked while holding it.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Everything that connects a service with the rest of Encore.
pub struct Plug {
    /// Where its sound goes.
    pub sound: Arc<MixerSlot>,
    /// What people want from it. An order that it can't carry out is ignored.
    pub orders: mpsc::Receiver<Order>,
    pub volume: Volume,
    /// `true` while another speaker of the group decides what plays.
    pub following: watch::Receiver<bool>,
    pub show: Show,
    /// Its switch.
    power: watch::Receiver<bool>,
}

/// The volume of the speaker, which is the same for everything that plays.
#[derive(Clone)]
pub struct Volume {
    /// From 0 to 100.
    pub level: watch::Receiver<u8>,
    /// Changes it on this speaker,
    pub here: Arc<dyn Fn(u8) + Send + Sync>,
    /// and on the others of its group.
    pub elsewhere: Arc<dyn Fn(u8) + Send + Sync>,
}

impl Volume {
    /// Someone has changed it, in the service's own app for example.
    pub fn set(&self, level: u8) {
        self.set_here(level);
        (self.elsewhere)(level.min(100));
    }

    /// The same, but the rest of the group stays as it is.
    pub fn set_here(&self, level: u8) {
        (self.here)(level.min(100));
    }
}

/// Where a service says what it is doing.
#[derive(Clone)]
pub struct Show {
    desk: Arc<Desk>,
    seat: usize,
}

impl Show {
    /// Once it is switched off, the dashboard says so instead.
    pub fn playing(&self, playing: Playing) {
        self.desk.show(self.seat, playing);
    }

    /// Of whatever does the work, such as "Soloist 2.1.0".
    pub fn version(&self, version: &str) {
        self.desk.show_version(self.seat, version);
    }

    /// Keeps a picture in memory and returns its address, for [`Track::cover`]. It stays until the
    /// next one comes, or `None`, or the service ends.
    ///
    /// [`Track::cover`]: encore_common::service::Track::cover
    pub fn cover(&self, cover: Option<Cover>) -> String {
        self.desk.keep_cover(self.seat, cover)
    }
}

/// A picture that a service has received itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cover {
    /// Its type, such as "image/png".
    pub kind: &'static str,
    pub bytes: axum::body::Bytes,
}

impl Cover {
    /// Nothing bigger is worth its place in memory.
    pub const LARGEST: usize = 512 * 1024;

    /// `None` if it isn't a JPEG or PNG. The dashboard gets it from the speaker, so anything else
    /// could be a page that acts in the speaker's name.
    pub fn new(bytes: Vec<u8>) -> Option<Cover> {
        let kind = match bytes.as_slice() {
            [0xFF, 0xD8, 0xFF, ..] => "image/jpeg",
            [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', ..] => "image/png",
            _ => return None,
        };
        let bytes = bytes.into();
        Some(Cover { kind, bytes }).filter(|c| c.bytes.len() <= Cover::LARGEST)
    }
}

/// Says when it is time to stop.
pub struct Stop(watch::Receiver<bool>);

impl Stop {
    pub fn new() -> (watch::Sender<bool>, Stop) {
        let (tell, stop) = watch::channel(false);
        (tell, Stop(stop))
    }

    /// Returns when it is time, also if that was a while ago.
    pub async fn wait(&mut self) {
        // An error means that nobody is left to say it, which comes to the same.
        let _ = self.0.wait_for(|stop| *stop).await;
    }
}

/// How long a plugin may take to stop.
const STOPPING: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });

/// A service that can be switched on and off while Encore runs.
#[async_trait::async_trait]
pub trait Plugin: Send {
    fn card(&self) -> &'static Card;

    /// Does its work until `stop` says otherwise. It then has five seconds to leave nothing behind:
    /// no process, no open port, no name on the network. After that it is dropped, wherever it is.
    /// After an error, or if it returns by itself, it is started again.
    async fn run(&mut self, stop: &mut Stop) -> Result<()>;

    /// While it is switched off, this is called instead. It must not do anything by itself then,
    /// but it may still answer.
    async fn rest(&mut self, stop: &mut Stop) {
        stop.wait().await;
    }
}

/// Runs a plugin while its switch is on.
pub struct Runner<P> {
    plugin: P,
    power: watch::Receiver<bool>,
    sound: Arc<MixerSlot>,
    show: Show,
}

impl Plug {
    pub fn runner<P: Plugin>(self, plugin: impl FnOnce(Plug) -> P) -> Runner<P> {
        Runner {
            power: self.power.clone(),
            sound: self.sound.clone(),
            show: self.show.clone(),
            plugin: plugin(self),
        }
    }
}

/// Makes sure that a service is silent once it has ended, even if it has panicked.
pub struct Quiet {
    sound: Arc<MixerSlot>,
    show: Show,
    /// What to show then.
    pub after: Playing,
}

impl Quiet {
    pub fn new(sound: &Arc<MixerSlot>, show: &Show, after: Playing) -> Quiet {
        Quiet {
            sound: sound.clone(),
            show: show.clone(),
            after,
        }
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        self.sound.set_active(false);
        self.show.cover(None);
        self.show.playing(std::mem::take(&mut self.after));
    }
}

#[async_trait::async_trait]
impl<P: Plugin> Subsystem for Runner<P> {
    fn name(&self) -> &'static str {
        let card = self.plugin.card(); // in one line, Clippy takes it for a mistake
        card.id
    }

    fn can_restart(&self) -> bool {
        true
    }

    async fn run(&mut self, mut ctx: SubsystemContext) -> Result<()> {
        let card = self.plugin.card();
        loop {
            let on = *self.power.borrow_and_update();
            ctx.health.set_state(if on {
                SubsystemState::Running
            } else {
                SubsystemState::Stopped
            });
            self.show.playing(card.starting());
            let mut quiet = Quiet::new(&self.sound, &self.show, card.broken());

            let (tell, mut stop) = Stop::new();
            let (mut leaving, plugin) = (false, &mut self.plugin);
            let work = async {
                if !on {
                    plugin.rest(&mut stop).await;
                    return Ok(());
                }
                plugin.run(&mut stop).await
            };
            tokio::pin!(work);
            let mut patience = None;
            let end = loop {
                tokio::select! {
                    end = &mut work => break end,
                    _ = ctx.shutdown.recv(), if !leaving => leaving = true,
                    Ok(()) = self.power.changed() => {}
                    () = sleep_until(patience.unwrap_or_else(Instant::now)), if patience.is_some() => {
                        warn!("{}: doesn't stop, so it is stopped", card.name);
                        break Ok(());
                    }
                }
                let _ = tell.send(true);
                patience = patience.or(Some(Instant::now() + STOPPING));
            };
            if !leaving {
                end?;
                if !*tell.borrow() {
                    bail!("{} has ended by itself", card.name);
                }
            }
            // It may start again at once, with the speaker or because of its switch.
            quiet.after = card.starting();
            if leaving {
                return Ok(());
            }
        }
    }

    /// Using its switch is a way to try again.
    async fn second_chance(&mut self) {
        if self.power.changed().await.is_err() {
            std::future::pending().await
        }
    }
}

#[cfg(test)]
mod tests;
