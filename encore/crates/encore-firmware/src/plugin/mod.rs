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

pub mod card;
pub mod desk;
pub mod settings;
pub mod turns;

use crate::audio::mixer::MixerSlot;
use crate::subsystem::{Subsystem, SubsystemContext};
use anyhow::{bail, Result};
use card::Card;
use desk::Desk;
use encore_common::protocol::SubsystemState;
use encore_common::service::{Order, Playing};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::{mpsc, watch};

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
    pub change: Arc<dyn Fn(u8) + Send + Sync>,
}

impl Volume {
    /// Someone has changed it in the service's own app.
    pub fn set(&self, level: u8) {
        (self.change)(level.min(100));
    }
}

/// Where a service says what it is doing.
#[derive(Clone)]
pub struct Show {
    desk: Arc<Desk>,
    seat: usize,
}

impl Show {
    pub fn playing(&self, playing: Playing) {
        self.desk.show(self.seat, playing);
    }

    /// Of whatever does the work, such as "Soloist 2.1.0".
    pub fn version(&self, version: &str) {
        self.desk.show_version(self.seat, version);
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

/// A service that can be switched on and off while Encore runs.
#[async_trait::async_trait]
pub trait Plugin: Send {
    fn card(&self) -> &'static Card;

    /// Does its work until `stop` says otherwise. It then has five seconds to leave nothing behind:
    /// no process, no open port, no name on the network. After an error, or if it returns by
    /// itself, it is started again.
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
struct Quiet {
    sound: Arc<MixerSlot>,
    show: Show,
    after: Playing,
}

impl Drop for Quiet {
    fn drop(&mut self) {
        self.sound.set_active(false);
        self.show.playing(std::mem::take(&mut self.after));
    }
}

#[async_trait::async_trait]
impl<P: Plugin> Subsystem for Runner<P> {
    fn name(&self) -> &'static str {
        let card = self.plugin.card();
        card.id
    }

    async fn run(&mut self, mut ctx: SubsystemContext) -> Result<()> {
        let card = self.plugin.card();
        loop {
            let on = *self.power.borrow_and_update();
            let (state, first) = if on {
                (SubsystemState::Running, Playing::default())
            } else {
                (SubsystemState::Stopped, card.off())
            };
            ctx.health.set_state(state);
            self.show.playing(first);
            let mut quiet = Quiet {
                sound: self.sound.clone(),
                show: self.show.clone(),
                after: card.broken(),
            };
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
            let end = loop {
                tokio::select! {
                    end = &mut work => break end,
                    _ = ctx.shutdown.recv(), if !leaving => leaving = true,
                    Ok(()) = self.power.changed() => {}
                }
                let _ = tell.send(true);
            };
            end?;
            if !*tell.borrow() {
                bail!("{} has ended by itself", card.name);
            }
            quiet.after = if *self.power.borrow() {
                Playing::default()
            } else {
                card.off()
            };
            if leaving {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests;
