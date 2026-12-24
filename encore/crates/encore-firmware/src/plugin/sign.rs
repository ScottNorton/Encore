//! What the speaker shows on the network, so that others find a service by themselves.

use std::sync::Arc;

/// Makes the speaker show up on the network under a name and a port, or no longer.
pub type Announce = Arc<dyn Fn(Option<(&str, u16)>) + Send + Sync>;

/// The speaker shows up for as long as this exists.
pub struct Sign(Announce);

impl Sign {
    pub fn put_up(announce: &Announce, name: &str, port: u16) -> Sign {
        announce(Some((name, port)));
        Sign(announce.clone())
    }
}

impl Drop for Sign {
    fn drop(&mut self) {
        (self.0)(None);
    }
}
