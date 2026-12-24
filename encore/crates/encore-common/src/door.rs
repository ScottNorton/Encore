//! Who may pair with the speaker over Bluetooth, and who may connect to it.
//!
//! Pairing needs no code, because the speaker has neither a screen nor keys. So nothing about a new
//! phone shows whether it belongs here. Somebody at the speaker or at its dashboard has to say that
//! one is coming:
//!
//! - **New phones** can only pair while the speaker waits for one, or as long as nobody has ever
//!   paired. At all other times they can't even see it.
//! - **Paired phones** connect whenever they like, except for the one that was sent away to make
//!   room, while the speaker waits.
//! - **Of a group that looks like one device**, only one speaker takes phones.
//!
//! This is only the rule. The kernel is told about it, but it lets some devices in all the same, so
//! every connection is checked against it, too.

use std::time::{Duration, Instant};

/// A Bluetooth address, in the order of the kernel.
pub type Address = [u8; 6];

/// How long the speaker waits for a new phone.
pub const WAITING: Duration = Duration::from_secs(120);

/// What to do with a device that has just connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// It is paired.
    Welcome,
    /// It isn't, but it may do that now.
    MayPair,
    SendAway,
}

#[derive(Debug)]
pub struct Door {
    paired: Vec<Address>,
    /// Nobody has ever paired. That is not the same as an empty list: the file may be damaged.
    is_new: bool,
    /// Another speaker of the group takes the phones.
    elsewhere: bool,
    waiting_until: Option<Instant>,
    /// It made room for a new one.
    sent_away: Option<Address>,
}

impl Door {
    /// Closed for everyone until [`Door::set_paired`] says who is paired.
    pub const fn new() -> Door {
        Door {
            paired: Vec::new(),
            is_new: false,
            elsewhere: false,
            waiting_until: None,
            sent_away: None,
        }
    }

    pub fn set_paired(&mut self, paired: Vec<Address>, is_new: bool) {
        self.is_new = is_new && paired.is_empty();
        self.paired = paired;
    }

    pub fn set_elsewhere(&mut self, elsewhere: bool) {
        self.elsewhere = elsewhere;
        if elsewhere {
            self.stop_waiting();
        }
    }

    pub fn is_paired(&self, who: &Address) -> bool {
        self.paired.contains(who)
    }

    /// Wait for a new phone. `connected` makes room for it. Returns whether that is possible here.
    pub fn wait(&mut self, connected: Option<Address>, now: Instant) -> bool {
        if self.elsewhere {
            return false;
        }
        self.waiting_until = Some(now + WAITING);
        self.sent_away = connected;
        true
    }

    pub fn stop_waiting(&mut self) {
        (self.waiting_until, self.sent_away) = (None, None);
    }

    /// How much longer the speaker waits, if it does.
    pub fn waits_for(&self, now: Instant) -> Option<Duration> {
        let left = self.waiting_until?.saturating_duration_since(now);
        (!left.is_zero()).then_some(left)
    }

    /// Whether new phones can see the speaker and pair with it.
    pub fn is_open(&self, now: Instant) -> bool {
        !self.elsewhere && (self.is_new || self.waits_for(now).is_some())
    }

    pub fn judge(&self, who: &Address, now: Instant) -> Verdict {
        let made_room = self.sent_away.as_ref() == Some(who) && self.waits_for(now).is_some();
        if made_room {
            Verdict::SendAway
        } else if self.is_paired(who) {
            Verdict::Welcome
        } else if self.is_open(now) {
            Verdict::MayPair
        } else {
            Verdict::SendAway
        }
    }

    /// Whether a new key from this device counts. A key that the device itself won't keep doesn't:
    /// that is how one gets in without ever being paired. While the door is closed, no key counts,
    /// not even for the address of a paired phone, because anyone can use that address.
    pub fn takes_key(&self, who: &Address, will_be_kept: bool, now: Instant) -> bool {
        let made_room = self.sent_away.as_ref() == Some(who);
        will_be_kept && self.is_open(now) && !made_room
    }
}

impl Default for Door {
    fn default() -> Door {
        Door::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Verdict::*;

    const OLD: Address = [1; 6];
    const OTHER: Address = [2; 6];
    const NEW: Address = [3; 6];

    fn door() -> (Door, Instant) {
        let mut door = Door::new();
        door.set_paired(vec![OLD, OTHER], false);
        (door, Instant::now())
    }

    #[test]
    fn new_phones_get_in_only_while_the_speaker_waits() {
        let (mut door, now) = door();
        assert!(!door.is_open(now) && !door.takes_key(&NEW, true, now));
        assert_eq!(door.judge(&NEW, now), SendAway);
        assert!(door.wait(None, now));
        assert_eq!(door.judge(&NEW, now), MayPair);
        assert!(door.takes_key(&NEW, true, now));
        let last_moment = now + WAITING - Duration::from_millis(1);
        assert!(door.is_open(last_moment));
        for over in [now + WAITING, now + WAITING * 100] {
            assert!(!door.is_open(over) && !door.takes_key(&NEW, true, over));
            assert_eq!(door.judge(&NEW, over), SendAway);
        }
        // Or somebody has changed their mind.
        door.wait(None, now);
        door.stop_waiting();
        assert_eq!(door.judge(&NEW, now), SendAway);
    }

    #[test]
    fn paired_phones_need_no_button() {
        let (mut door, now) = door();
        assert_eq!(door.judge(&OLD, now), Welcome);
        door.wait(None, now);
        assert_eq!(door.judge(&OLD, now), Welcome);
    }

    #[test]
    fn whoever_makes_room_stays_out_while_the_speaker_waits() {
        let (mut door, now) = door();
        door.wait(Some(OLD), now);
        assert_eq!(door.judge(&OLD, now), SendAway);
        assert!(!door.takes_key(&OLD, true, now));
        assert_eq!(door.judge(&OTHER, now), Welcome);
        assert_eq!(door.judge(&OLD, now + WAITING), Welcome);
        door.stop_waiting();
        assert_eq!(door.judge(&OLD, now), Welcome);
        // Not even without ever having been paired properly.
        door.wait(Some(NEW), now);
        assert_eq!(door.judge(&NEW, now), SendAway);
    }

    #[test]
    fn a_new_speaker_takes_the_first_phone_without_the_button() {
        let mut door = Door::new();
        let now = Instant::now();
        assert!(!door.is_open(now), "nobody has looked yet who is paired");
        door.set_paired(vec![], false);
        assert!(!door.is_open(now), "the list is lost, which proves nothing");
        door.set_paired(vec![], true);
        assert!(door.is_open(now) && door.waits_for(now).is_none());
        assert_eq!(door.judge(&NEW, now), MayPair);
        door.set_paired(vec![NEW], true);
        assert!(!door.is_open(now));
    }

    #[test]
    fn nobody_can_take_the_place_of_a_paired_phone() {
        let (mut door, now) = door();
        assert!(!door.takes_key(&OLD, true, now), "it only says it is OLD");
        assert!(!door.takes_key(&OLD, false, now));
        door.wait(None, now);
        assert!(!door.takes_key(&NEW, false, now), "it won't be paired");
        assert!(door.takes_key(&OLD, true, now), "it has forgotten us");
    }

    #[test]
    fn of_a_group_only_one_speaker_takes_phones() {
        let (mut door, now) = door();
        door.wait(None, now);
        door.set_elsewhere(true);
        assert!(!door.is_open(now) && door.waits_for(now).is_none());
        assert!(!door.wait(None, now) && !door.is_open(now));
        assert_eq!(door.judge(&OLD, now), Welcome);
        door.set_paired(vec![], true);
        assert!(!door.is_open(now));
        door.set_elsewhere(false);
        assert!(door.is_open(now));
    }
}
