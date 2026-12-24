//! How the threads that make connections ask whether a device may come in.
//!
//! An encrypted link only proves that the device has *a* key. It may have made that a moment ago,
//! with the address of a paired phone and without being allowed to. Linux says so on the management
//! socket before the link counts as encrypted, but the thread with the connection can still be
//! faster than whoever reads there.
//!
//! So the thread knocks and waits, before it reads or sends anything. The main loop reads everything
//! the kernel has said so far, turns away whoever has to go, and only answers then.
//!
//! The device may have left in the meantime, and be back with another connection, or somebody else
//! with its address. What it has sent before could still be read. So a yes only counts for a
//! connection that is still there: with one address, there is only one link at a time.

use super::l2cap;
use encore_common::door::Address;
use std::os::fd::{AsRawFd, OwnedFd};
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
    pub fn lets_in(&self, connection: &OwnedFd, who: &Address, wants: Wants) -> bool {
        let (answer, answered) = oneshot::channel();
        let knock = Knock {
            who: *who,
            wants,
            answer,
        };
        let yes = self.0.blocking_send(knock).is_ok() && answered.blocking_recv().unwrap_or(false);
        yes && !l2cap::has_hung_up(connection.as_raw_fd())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    const PHONE: Address = [1; 6];

    #[test]
    fn nobody_comes_in_without_a_yes() {
        let (knocks, mut door) = Knocks::new();
        let ask = move || {
            let (done, is_done) = std::sync::mpsc::channel();
            let knocks = knocks.clone();
            std::thread::spawn(move || {
                let (here, _there) = UnixStream::pair().unwrap();
                done.send(knocks.lets_in(&here.into(), &PHONE, Wants::Sound))
            });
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

    #[test]
    fn whoever_leaves_before_the_answer_stays_out() {
        let (knocks, mut door) = Knocks::new();
        let (here, mut there) = UnixStream::pair().unwrap();
        let here = OwnedFd::from(here);
        assert!(!l2cap::has_hung_up(here.as_raw_fd()));
        // It says something, which can still be read, and goes.
        there.write_all(b"volume 100%").unwrap();
        assert!(!l2cap::has_hung_up(here.as_raw_fd()));
        let thread = std::thread::spawn(move || knocks.lets_in(&here, &PHONE, Wants::Remote));
        let knock = door.blocking_recv().unwrap();
        drop(there);
        knock.answer.send(true).unwrap();
        assert!(!thread.join().unwrap());
    }
}
