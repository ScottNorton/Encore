//! Restarting the speaker. Whatever does that has to come here, because the chips for the sound and
//! the lights don't restart with it: see `mcu/i2c.rs`.

use crate::mcu::i2c;
use std::thread;
use std::time::Duration;
use tracing::{info, warn};

/// Long enough for the answer to whoever has asked for it.
pub const DELAY: Duration = Duration::from_secs(3);

/// Restarts the speaker in a moment.
///
/// It has a thread of its own. As soon as the bus is closed, whoever uses it has to wait, and that
/// could be all threads that tokio has.
pub fn soon() {
    let thread = thread::Builder::new().name("restart".into());
    let started = thread.spawn(|| {
        thread::sleep(DELAY);
        now();
    });
    if let Err(why) = started {
        warn!("Restarting at once, there is no thread for it: {why}");
        now();
    }
}

fn now() {
    info!("Restarting now");
    if cfg!(test) {
        return; // whoever runs the tests wants to keep their computer running
    }
    // SAFETY: this only writes everything to the storage.
    unsafe { libc::sync() };
    i2c::close();
    // SAFETY: nothing here is needed any more.
    unsafe { libc::reboot(libc::RB_AUTOBOOT) };
    warn!("Can't restart: {}", std::io::Error::last_os_error());
}
