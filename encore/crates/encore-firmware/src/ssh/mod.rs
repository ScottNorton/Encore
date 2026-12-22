//! Who can log in to this speaker over SSH.
//!
//! Every speaker has a password of its own, set in the dashboard and confirmed with a long
//! press of the Bluetooth button (`press.rs`). Only its hash is kept (`shadow.rs`), on
//! `/lsync`, and mounted over `/etc/shadow` (`store.rs`). At boot, before SSH and Encore
//! start, `rootfs/sbin/ssh_access.sh` does the same. The speaker also gets an SSH host key of
//! its own (`host_key.rs`).
//!
//! A password never leaves this module: it isn't logged, stored or sent back.

#[cfg(target_os = "linux")]
mod host_key;
pub mod press;
pub mod shadow;
#[cfg(target_os = "linux")]
mod store;

/// The one button of the one speaker this runs on.
pub static PRESS: press::Press = press::Press::new();

#[cfg(target_os = "linux")]
pub use on_speaker::*;

#[cfg(target_os = "linux")]
mod on_speaker {
    use super::press::{Id, Progress, Refusal};
    use super::{host_key, shadow, store, PRESS};
    use rand::RngCore;
    use std::time::Instant;
    use tracing::{info, warn};

    /// Who can log in right now.
    #[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
    #[serde(rename_all = "lowercase")]
    pub enum Access {
        /// Everyone who knows the password all speakers used to share.
        Shared,
        /// Whoever knows this speaker's own password.
        Own,
        /// Nobody.
        Closed,
    }

    /// Which key the SSH server identifies this speaker with.
    #[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
    #[serde(rename_all = "lowercase")]
    pub enum HostKey {
        /// The one from the rootfs, which every speaker has.
        Shared,
        /// Its own from the next restart on.
        Next,
        Own,
    }

    #[derive(serde::Serialize)]
    pub struct Status {
        /// `None` if `/etc/shadow` can't be read.
        pub access: Option<Access>,
        pub host_key: HostKey,
        /// Somebody has asked for a change and the speaker is waiting for the press.
        pub waiting: bool,
        /// False if only the Encore binary was updated. Then the boot script that applies
        /// the password before SSH starts is missing.
        pub can_change: bool,
    }

    pub fn status() -> Status {
        Status {
            access: store::access(),
            host_key: host_key::status(),
            waiting: PRESS.is_waiting(Instant::now()),
            can_change: store::boot_script_installed(),
        }
    }

    /// What the owner wants to change.
    pub enum Change {
        SetPassword(shadow::Password),
        /// Forget the password. Nobody can log in until a new one is set.
        Close,
    }

    /// Ask for `change`. It is made once somebody presses the button, or not at all.
    /// Returns the request's id for `progress` and `cancel`.
    pub async fn request(change: Change) -> anyhow::Result<Result<Id, Refusal>> {
        // Checked first so that hashing isn't free work for whoever keeps asking.
        if let Err(refusal) = PRESS.check(Instant::now()) {
            return Ok(Err(refusal));
        }
        let (stored, what) = match change {
            Change::SetPassword(password) => {
                let hash =
                    tokio::task::spawn_blocking(move || shadow::Hash::of(&password)).await??;
                (shadow::Stored::Password(hash), "set a new password")
            }
            Change::Close => (shadow::Stored::Closed, "remove the password"),
        };
        let id = new_id()?;
        let pressed = match PRESS.begin(Instant::now(), id.clone()) {
            Ok(pressed) => pressed,
            Err(refusal) => return Ok(Err(refusal)),
        };
        info!("SSH: asked to {what}, waiting for a long press of the Bluetooth button");
        tokio::spawn(async move {
            if pressed.await.is_err() {
                info!("SSH: no press, nothing changed");
                return;
            }
            let result = tokio::task::spawn_blocking(move || store::set(&stored)).await;
            let result = match result {
                Ok(Ok(())) => {
                    info!("SSH: button pressed, done: {what}");
                    Ok(())
                }
                Ok(Err(e)) => {
                    warn!("SSH: could not {what}: {e:#}");
                    Err("Could not save, nothing changed".to_string())
                }
                Err(e) => {
                    warn!("SSH: could not {what}: {e}");
                    Err("Something went wrong".to_string())
                }
            };
            PRESS.finish(Instant::now(), result);
        });
        Ok(Ok(id))
    }

    fn new_id() -> anyhow::Result<Id> {
        let mut random = [0u8; 16];
        rand::rngs::OsRng
            .try_fill_bytes(&mut random)
            .map_err(|e| anyhow::anyhow!("no random id: {e}"))?;
        Ok(random.iter().map(|b| format!("{b:02x}")).collect())
    }

    pub fn progress(id: &str) -> Progress {
        PRESS.progress(Instant::now(), id)
    }

    pub fn cancel(id: &str) {
        PRESS.cancel(Instant::now(), id);
    }

    /// A factory reset must not bring the shared password back. A password of the owner's own
    /// stays, because the reset needs no press and anyone on the network can start it.
    ///
    /// Without the boot script the dashboard can't open SSH again, so then it stays as it is.
    pub fn on_factory_reset() -> anyhow::Result<()> {
        if store::close_for_reset(store::boot_script_installed())? {
            info!("SSH: closed by the factory reset");
        }
        Ok(())
    }

    /// Runs once in the background when Encore starts.
    pub fn start() {
        tokio::task::spawn_blocking(|| {
            if let Err(e) = store::apply_stored(store::boot_script_installed()) {
                warn!("SSH: could not apply the stored password: {e:#}");
            }
            if let Err(e) = host_key::ensure() {
                warn!("SSH: no host key of its own yet: {e:#}");
            }
        });
    }
}
