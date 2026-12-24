//! Where devices from the network come in: other speakers, and servers that play music here.
//!
//! None of them can prove right away who they are, so what they take up is limited, and so is what
//! they can write to the log. The dashboard has its own entrance, in `web/mod.rs`, because its
//! visitors have to get through TLS first.

use crate::plugin::quota::Quota;
use crate::tickets::{Ticket, Tickets};
use anyhow::{Context, Result};
use encore_common::service::tidy;
use std::fmt::Display;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep_until, timeout, Instant};
use tracing::{info, warn};

#[cfg(target_os = "linux")]
pub use crate::spotify::room::is_welcome;
#[cfg(not(target_os = "linux"))]
pub fn is_welcome(_: SocketAddr) -> bool {
    true
}

/// Someone who may introduce themselves.
pub struct Guest {
    pub stream: TcpStream,
    pub address: IpAddr,
    /// Has to be kept for as long as the connection is there.
    pub ticket: Ticket,
}

pub struct Entrance {
    listener: TcpListener,
    /// Soloist runs on this speaker, too, and has no business here. See [`is_welcome`].
    is_welcome: fn(SocketAddr) -> bool,
    only: Option<IpAddr>,
    tickets: Tickets,
    refusals: Refusals,
    closed_until: Option<Instant>,
}

impl Entrance {
    pub fn new(
        listener: TcpListener,
        is_welcome: fn(SocketAddr) -> bool,
        tickets: Tickets,
        refusals: Refusals,
    ) -> Entrance {
        Entrance {
            listener,
            is_welcome,
            only: None,
            tickets,
            refusals,
            closed_until: None,
        }
    }

    /// Lets nobody in but this one.
    pub fn only(mut self, address: IpAddr) -> Entrance {
        self.only = Some(address);
        self
    }

    /// Waits for the next one. Nobody gets lost if this is given up.
    pub async fn next(&mut self) -> Guest {
        loop {
            if let Some(until) = self.closed_until {
                sleep_until(until).await;
                self.closed_until = None;
            }
            let (stream, from) = match self.listener.accept().await {
                Ok(new) => new,
                Err(e) => {
                    // Too many open files, for example. That doesn't change at once.
                    self.closed_until = Some(Instant::now() + Duration::from_secs(1));
                    let log = &self.refusals.log;
                    if log.take() {
                        warn!("{}: can't accept a connection: {e}", log.whose());
                    }
                    continue;
                }
            };
            let address = from.ip();
            if let Some(only) = self.only.filter(|only| *only != address) {
                self.refusals
                    .tell(address, format!("only {only} may connect here"));
            } else if !(self.is_welcome)(from) {
                let why = "a program on this speaker has no business here";
                self.refusals.tell(address, why);
            } else if let Some(ticket) = self.tickets.take(address) {
                return Guest {
                    stream,
                    address,
                    ticket,
                };
            } else {
                self.refusals.tell(address, "too many connections at once");
            }
        }
    }
}

/// Who had no luck. They try again and again, so the reason is only logged once for each address,
/// until it works from there. They have a quota of their own, so whatever they do, there is room for
/// everything else.
#[derive(Clone)]
pub struct Refusals {
    log: Arc<Quota>,
    told: Arc<Mutex<Vec<IpAddr>>>,
}

impl Refusals {
    /// After this many addresses, someone is making them up.
    const MOST: usize = 256;

    pub fn new(whose: &'static str) -> Refusals {
        Refusals {
            log: Arc::new(Quota::new(whose)),
            told: Arc::default(),
        }
    }

    fn list(&self) -> std::sync::MutexGuard<'_, Vec<IpAddr>> {
        self.told.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_news(&self, address: IpAddr) -> bool {
        let mut list = self.list();
        let is_new = list.len() < Refusals::MOST && !list.contains(&address);
        // Someone could get in and be refused in turns.
        let is_news = is_new && self.log.take();
        if is_news {
            list.push(address);
        }
        is_news
    }

    pub fn tell(&self, address: IpAddr, why: impl Display) {
        if self.is_news(address) {
            // Some reasons repeat what the other side has sent, and that can be anything.
            let mut why = why.to_string();
            tidy(&mut why, 200);
            let whose = self.log.whose();
            info!("{whose}: no connection with {address}, and this is only said once: {why}");
        }
    }

    /// It has worked from there.
    pub fn forget(&self, address: IpAddr) {
        self.list().retain(|a| *a != address);
    }

    /// Gives someone this long to introduce themselves. Says why if they don't.
    pub async fn meet<T>(
        &self,
        address: IpAddr,
        time: Duration,
        introduction: impl Future<Output = Result<T>>,
    ) -> Option<T> {
        let met = timeout(time, introduction).await;
        let met = met.context("it didn't say who it is in time");
        match met.and_then(|met| met) {
            Ok(them) => Some(them),
            Err(why) => {
                self.tell(address, format!("{why:#}"));
                None
            }
        }
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.list().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use tokio::io::AsyncReadExt;

    async fn entrance(is_welcome: fn(SocketAddr) -> bool) -> (Entrance, SocketAddr) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tickets, refusals) = (Tickets::new(2, 8), Refusals::new("Test"));
        (
            Entrance::new(listener, is_welcome, tickets, refusals),
            address,
        )
    }

    /// Whether the other side has hung up without a word.
    async fn is_out(mut stream: TcpStream) -> bool {
        let read = timeout(Duration::from_secs(5), stream.read_u8()).await;
        read.expect("still connected").is_err()
    }

    async fn nobody(entrance: &mut Entrance) {
        let next = timeout(Duration::from_millis(100), entrance.next()).await;
        assert!(next.is_err(), "someone got in");
    }

    #[tokio::test]
    async fn who_isnt_welcome_hears_nothing() {
        let (mut entrance, address) = entrance(|_| false).await;
        let stream = TcpStream::connect(address).await.unwrap();
        nobody(&mut entrance).await;
        assert!(is_out(stream).await);
        assert_eq!(entrance.refusals.count(), 1);
    }

    #[tokio::test]
    async fn it_can_be_for_one_address_only() {
        let (entrance, address) = entrance(|_| true).await;
        let mut entrance = entrance.only(IpAddr::from([192, 0, 2, 1]));
        let stream = TcpStream::connect(address).await.unwrap();
        nobody(&mut entrance).await;
        assert!(is_out(stream).await);
        let mut entrance = entrance.only(Ipv4Addr::LOCALHOST.into());
        let _stream = TcpStream::connect(address).await.unwrap();
        entrance.next().await;
    }

    #[tokio::test]
    async fn one_address_cant_take_all_places() {
        let (mut entrance, address) = entrance(|_| true).await;
        let mut streams = Vec::new();
        for _ in 0..3 {
            streams.push(TcpStream::connect(address).await.unwrap());
        }
        let first = entrance.next().await;
        let _second = entrance.next().await;
        nobody(&mut entrance).await;
        assert!(is_out(streams.pop().unwrap()).await);
        // Someone leaves, so there is a place again.
        drop(first);
        let _stream = TcpStream::connect(address).await.unwrap();
        entrance.next().await;
    }

    #[tokio::test]
    async fn an_introduction_has_a_time_limit() {
        let refusals = Refusals::new("Test");
        let from = IpAddr::from([192, 0, 2, 1]);
        let moment = Duration::from_millis(20);
        let never = std::future::pending::<Result<()>>();
        assert_eq!(refusals.meet(from, moment, never).await, None);
        assert_eq!(refusals.count(), 1);
        let hello = async { Ok("hello") };
        assert_eq!(refusals.meet(from, moment, hello).await, Some("hello"));
    }

    #[test]
    fn a_refusal_is_only_news_once() {
        let refusals = Refusals::new("Test");
        let from = |n: u16| IpAddr::from([192, 0, (n >> 8) as u8, n as u8]);
        assert!(refusals.is_news(from(1)) && !refusals.is_news(from(1)));
        assert!(refusals.is_news(from(2)));
        refusals.forget(from(1));
        assert!(refusals.is_news(from(1)), "it had worked in between");
    }

    #[test]
    fn nobody_can_fill_the_log() {
        let from = |n: u16| IpAddr::from([192, 0, (n >> 8) as u8, n as u8]);
        let refusals = Refusals::new("Test");
        let in_turns = (0..1_000).filter(|_| {
            refusals.forget(from(1));
            refusals.is_news(from(1))
        });
        assert!(in_turns.count() < 20);

        let refusals = Refusals::new("Test");
        let made_up = (0..1_000).filter(|n| refusals.is_news(from(*n)));
        assert!(made_up.count() < 20);
    }
}
