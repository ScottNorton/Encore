//! How the threads that make connections ask whether a device may come in.
//!
//! An encrypted link only proves that the device has *a* key. It may have made that a moment ago,
//! with the address of a paired phone and without being allowed to. Linux says so on the management
//! socket before the link counts as encrypted, but the thread with the connection can still be
//! faster than whoever reads there.
//!
//! So the thread knocks and waits, before it reads or sends anything. The main loop reads everything
//! the kernel has said so far, turns away whoever has to go, and only answers then.

use encore_common::door::Address;
use tokio::sync::{mpsc, oneshot};

/// What a connection is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wants {
    /// To play here.
    Sound,
    /// To be the remote control, and to set the volume.
    Remote,
    /// The second connection of whoever already plays here, for the sound itself.
    Media,
}

pub struct Knock {
    pub who: Address,
    pub wants: Wants,
    pub answer: oneshot::Sender<bool>,
}

/// For the threads.
#[derive(Clone)]
pub struct Knocks(mpsc::Sender<Knock>);

impl Knocks {
    pub fn new() -> (Knocks, mpsc::Receiver<Knock>) {
        let (tx, rx) = mpsc::channel(4);
        (Knocks(tx), rx)
    }

    /// Waits for the answer. If nobody is there to give one, that is a no.
    pub fn lets_in(&self, who: &Address, wants: Wants) -> bool {
        let (answer, answered) = oneshot::channel();
        let knock = Knock {
            who: *who,
            wants,
            answer,
        };
        self.0.blocking_send(knock).is_ok() && answered.blocking_recv().unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const PHONE: Address = [1; 6];

    #[test]
    fn nobody_comes_in_without_a_yes() {
        let (knocks, mut door) = Knocks::new();
        let ask = move || {
            let (done, is_done) = std::sync::mpsc::channel();
            let knocks = knocks.clone();
            std::thread::spawn(move || done.send(knocks.lets_in(&PHONE, Wants::Sound)));
            is_done
        };
        let limit = Duration::from_secs(5);
        for answer in [true, false] {
            let result = ask();
            let knock = door.blocking_recv().unwrap();
            assert!(knock.who == PHONE && knock.wants == Wants::Sound);
            let early = result.recv_timeout(Duration::from_millis(50));
            assert!(early.is_err(), "it has to wait");
            knock.answer.send(answer).unwrap();
            assert_eq!(result.recv_timeout(limit), Ok(answer));
        }
        // Bluetooth ends with the question still open, and then for good.
        let result = ask();
        drop(door.blocking_recv().unwrap());
        assert_eq!(result.recv_timeout(limit), Ok(false));
        drop(door);
        assert_eq!(ask().recv_timeout(limit), Ok(false));
    }
}
