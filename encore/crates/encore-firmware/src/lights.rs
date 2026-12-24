//! The two single lights: the one in front, and the one at the Bluetooth button.
//!
//! They show what they did in the original firmware. The MCU does the blinking by itself, so
//! it goes on while the speaker is busy with an update.

use crate::mcu::Light;
use std::sync::atomic::{AtomicBool, Ordering};

/// What the light in front says about the connection.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Front {
    /// Amber. The MCU starts with it.
    #[default]
    NotReady,
    /// White: connected and ready.
    Ready,
    /// Amber, blinking fast: the speaker's own Wi-Fi is waiting for somebody.
    WifiSetup,
}

/// What the light at the Bluetooth button says.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Bluetooth {
    #[default]
    Off,
    /// Blinks slowly: somebody pressed the button, and the speaker waits for a new phone.
    Pairing,
    /// On: a phone is connected.
    Connected,
}

static UPDATING: AtomicBool = AtomicBool::new(false);

/// An update that is being installed. Until it is dropped, the light in front blinks white:
/// don't unplug the speaker.
pub struct Update(());

impl Update {
    pub fn start() -> Self {
        UPDATING.store(true, Ordering::Relaxed);
        Self(())
    }

    /// It is installed. The light keeps blinking until the restart that follows.
    pub fn done(self) {
        std::mem::forget(self);
    }
}

impl Drop for Update {
    fn drop(&mut self) {
        UPDATING.store(false, Ordering::Relaxed);
    }
}

/// Knows what both lights have to show.
#[derive(Default)]
pub struct Lights {
    pub front: Front,
    pub bluetooth: Bluetooth,
    shown: Option<[Light; 3]>,
}

impl Lights {
    /// What to tell the MCU, if that is anything new. The first time, it always is: after a
    /// restart the MCU still shows what it did before.
    pub fn change(&mut self) -> Option<[Light; 3]> {
        let now = self.now(UPDATING.load(Ordering::Relaxed));
        (self.shown.replace(now) != Some(now)).then_some(now)
    }

    /// Amber and white of the light in front, and the one at the Bluetooth button.
    fn now(&self, updating: bool) -> [Light; 3] {
        let (amber, white) = match self.front {
            _ if updating => (Light::Off, Light::FastBlink),
            Front::NotReady => (Light::On, Light::Off),
            Front::Ready => (Light::Off, Light::On),
            Front::WifiSetup => (Light::FastBlink, Light::Off),
        };
        let bluetooth = match self.bluetooth {
            Bluetooth::Off => Light::Off,
            Bluetooth::Pairing => Light::SlowBlink,
            Bluetooth::Connected => Light::On,
        };
        [amber, white, bluetooth]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcu::Light::{FastBlink, Off, On, SlowBlink};

    #[test]
    fn lights_show_what_they_did_in_the_original_firmware() {
        let mut lights = Lights::default();
        assert_eq!(lights.now(false), [On, Off, Off]);
        lights.front = Front::Ready;
        assert_eq!(lights.now(false), [Off, On, Off]);
        lights.front = Front::WifiSetup;
        assert_eq!(lights.now(false), [FastBlink, Off, Off]);
        lights.bluetooth = Bluetooth::Pairing;
        assert_eq!(lights.now(false), [FastBlink, Off, SlowBlink]);
        lights.bluetooth = Bluetooth::Connected;
        assert_eq!(lights.now(false), [FastBlink, Off, On]);
        // An update is more important than anything about the network.
        assert_eq!(lights.now(true), [Off, FastBlink, On]);
    }

    #[test]
    fn only_changes_are_sent_and_an_update_ends_with_its_guard() {
        let mut lights = Lights::default();
        assert_eq!(lights.change(), Some([On, Off, Off]));
        assert_eq!(lights.change(), None);
        lights.front = Front::Ready;
        assert_eq!(lights.change(), Some([Off, On, Off]));

        let update = Update::start();
        assert_eq!(lights.change(), Some([Off, FastBlink, Off]));
        lights.front = Front::NotReady; // stopping the network must not hide it
        assert_eq!(lights.change(), None);
        drop(update);
        assert_eq!(lights.change(), Some([On, Off, Off]));
    }
}
