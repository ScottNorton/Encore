//! Every connection needs a ticket. So neither one device nor many can take up all the room.

use std::net::IpAddr;
use std::sync::{Arc, Weak};

/// Has to be kept for as long as the connection is there.
pub type Ticket = Arc<()>;

pub struct Tickets {
    from_one_address: usize,
    at_all: usize,
    given: Vec<(IpAddr, Weak<()>)>,
}

impl Tickets {
    pub fn new(from_one_address: usize, at_all: usize) -> Tickets {
        Tickets {
            from_one_address,
            at_all,
            given: Vec::new(),
        }
    }

    /// `None` if there are too many already.
    pub fn take(&mut self, address: IpAddr) -> Option<Ticket> {
        self.given.retain(|(_, ticket)| ticket.strong_count() > 0);
        let same = self.given.iter().filter(|(ip, _)| *ip == address);
        if same.count() >= self.from_one_address || self.given.len() >= self.at_all {
            return None;
        }
        let ticket = Arc::new(());
        self.given.push((address, Arc::downgrade(&ticket)));
        Some(ticket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tickets_run_out_and_come_back() {
        let from = |n: u8| IpAddr::from([192, 0, 2, n]);
        let mut tickets = Tickets::new(2, 3);
        let first = tickets.take(from(1)).unwrap();
        let _second = tickets.take(from(1)).unwrap();
        assert!(tickets.take(from(1)).is_none(), "too many from there");
        let _other = tickets.take(from(2)).unwrap();
        assert!(tickets.take(from(3)).is_none(), "too many at all");
        drop(first);
        assert!(tickets.take(from(3)).is_some());
    }
}
