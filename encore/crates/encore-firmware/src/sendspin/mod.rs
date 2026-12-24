//! Plays from Music Assistant, in time with other speakers.
//!
//! [Sendspin](https://github.com/Sendspin/spec) is the protocol for that. The speaker announces
//! itself on the network, and a server that finds it connects. Everything it sends is encrypted, and
//! every piece of sound says when it is to be heard.
//!
//! - [`link`]: the connection to a server, over [`noise`].
//! - [`host`]: who gets in.
//! - [`session`]: what a server does then, with [`clock`], [`player`] and [`artwork`].
//! - [`protocol`]: the messages.
//!
//! Pairing isn't implemented. So the encryption keeps others from listening, but nothing proves who
//! a server is. That is why nobody gets in unless the owner allows it (`unpaired_access`), and why
//! everything in here expects the worst from a server.
//!
//! One task does it all, so there are no locks: the host takes connections, lets one server in at a
//! time and does what that says. Servers on their way in or out have small tasks of their own, which
//! end with the plugin.

mod artwork;
mod clock;
mod host;
mod link;
mod noise;
mod player;
mod protocol;
mod session;
#[cfg(test)]
mod tests;

use crate::entrance::{is_welcome, Entrance, Refusals};
use crate::plugin::card::{Card, Field, Kind, Power};
use crate::plugin::quota::Quota;
use crate::plugin::settings::SettingsFile;
use crate::plugin::turns::Manners;
use crate::plugin::{Plug, Plugin, Stop};
use crate::tickets::Tickets;
use anyhow::{Context, Result};
use encore_common::config::{EncoreConfigFile, SendspinConfig};
use encore_common::service::tidy;
use host::Host;
use noise::Identity;
use protocol::GoodbyeReason;
use session::End;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::watch;
use tracing::info;

/// Where the speaker keeps the key that servers know it by.
pub const KEY: &str = "/lsync/encore/sendspin_key";
/// What the speaker announces itself as.
pub const ANNOUNCED_AS: &str = "_sendspin._tcp";
/// A server decides how often it gives a reason to write to the log.
static LOG: Quota = Quota::new("Sendspin");
/// Tests stay on this computer.
const HERE: Ipv4Addr = if cfg!(test) {
    Ipv4Addr::LOCALHOST
} else {
    Ipv4Addr::UNSPECIFIED
};

pub static CARD: Card = Card {
    id: "sendspin",
    name: "Music Assistant",
    about: "Plays from Music Assistant, in time with your other speakers. It finds this one by itself.",
    has_logo: false,
    has_page: false,
    manners: Manners::Player,
    never_spoken: false,
    // Music Assistant keeps speakers together by itself.
    shared_in_group: false,
    power: Power {
        get: |c| c.sendspin.enabled,
        set: |c, on| c.sendspin.enabled = on,
        at_once: true,
    },
    fields: &[
        Field {
            key: "unpaired_access",
            name: "Allow it without pairing",
            hint: "Needed for now, because this speaker can't be paired yet. Any device on your network can play here then.",
            kind: Kind::Switch {
                get: |c| c.sendspin.unpaired_access,
                set: |c, on| c.sendspin.unpaired_access = on,
            },
        },
        Field {
            key: "output_delay_ms",
            name: "Sync delay",
            hint: "If this speaker is behind the others, raise it until the echo is gone.",
            kind: Kind::Number {
                min: 0,
                max: SendspinConfig::MOST_DELAY_MS,
                step: 5,
                unit: "ms",
                get: |c| c.sendspin.output_delay_ms,
                set: |c, ms| c.sendspin.output_delay_ms = ms,
            },
        },
    ],
};

/// What the settings file says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// What the speaker is called.
    name: String,
    config: SendspinConfig,
}

impl Settings {
    pub fn from(config: &EncoreConfigFile) -> Settings {
        let mut name = config.device.name.clone();
        tidy(&mut name, 63); // more doesn't fit into an announcement
        Settings {
            name,
            config: config.sendspin.clone(),
        }
    }

    /// Servers only learn these when they connect.
    fn is_same_speaker(&self, other: &Settings) -> bool {
        (&self.name, self.config.port) == (&other.name, other.config.port)
    }

    /// Without pairing, every server is a guest. While they aren't allowed, none gets in, not even
    /// one that only wants to look.
    fn lets_guests_in(&self) -> Result<(), End> {
        if self.config.unpaired_access {
            return Ok(());
        }
        Err(End {
            reason: Some(GoodbyeReason::PairingRequired),
            why: "guests aren't allowed".into(),
        })
    }
}

/// Makes the speaker show up on the network under a name and a port, or no longer.
pub type Announce = Arc<dyn Fn(Option<(&str, u16)>) + Send + Sync>;

/// What the announcement says besides that.
pub fn details(name: &str) -> Vec<String> {
    vec![format!("path={}", link::PATH), format!("name={name}")]
}

/// The speaker shows up for as long as this exists.
struct Sign(Announce);

impl Sign {
    fn put_up(announce: &Announce, name: &str, port: u16) -> Sign {
        announce(Some((name, port)));
        Sign(announce.clone())
    }
}

impl Drop for Sign {
    fn drop(&mut self) {
        (self.0)(None);
    }
}

pub struct Sendspin {
    plug: Plug,
    file: Arc<SettingsFile>,
    settings: watch::Receiver<Settings>,
    announce: Announce,
    /// Where the speaker keeps its own key.
    key: PathBuf,
}

impl Sendspin {
    pub fn new(plug: Plug, file: Arc<SettingsFile>, key: PathBuf, announce: Announce) -> Sendspin {
        Sendspin {
            plug,
            settings: file.follow(Settings::from),
            file,
            announce,
            key,
        }
    }
}

#[async_trait::async_trait]
impl Plugin for Sendspin {
    fn card(&self) -> &'static Card {
        &CARD
    }

    async fn run(&mut self, stop: &mut Stop) -> Result<()> {
        let identity = Arc::new(Identity::load_or_create(&self.key)?);
        let refusals = Refusals::new("Sendspin");
        loop {
            let settings = self.settings.borrow_and_update().clone();
            let listener = listen(settings.config.port)?;
            let port = listener.local_addr()?.port();
            info!("Sendspin: listening on port {port}");
            let _sign = Sign::put_up(&self.announce, &settings.name, port);
            // A ticket is gone as soon as its connection is.
            let tickets = Tickets::new(host::MOST_FROM_ONE_ADDRESS, usize::MAX);
            let mut entrance = Entrance::new(listener, is_welcome, tickets, refusals.clone());
            let host = Host::new(self, settings);
            if host.serve(&mut entrance, &refusals, &identity, stop).await
                == GoodbyeReason::Shutdown
            {
                return Ok(());
            }
        }
    }
}

fn listen(port: u16) -> Result<TcpListener> {
    let socket = TcpSocket::new_v4()?;
    // Every connection inherits this. The speaker doesn't say much, and with more, it would take
    // long until it notices that a server has stopped reading.
    socket.set_send_buffer_size(32 * 1024)?;
    socket.set_reuseaddr(true)?; // or a restart would have to wait for old connections
    socket
        .bind((HERE, port).into())
        .context("the port is taken")?;
    Ok(socket.listen(host::MOST_AT_DOOR as u32)?)
}
