//! Lets servers in and out.

use super::link::{Incoming, Link};
use super::noise::Identity;
use super::protocol::*;
use super::session::{Candidate, End, Session};
use super::{player, Sendspin, Settings, LOG};
use crate::plugin::Stop;
use anyhow::{bail, Result};
use encore_common::service::{tidy, Playing, Press, Prompt};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{spawn_blocking, JoinHandle, JoinSet};
use tokio::time::{sleep, sleep_until, timeout, Instant};
use tracing::{debug, info, warn};

/// How many servers may be on their way in or out at the same time.
pub const MOST_AT_DOOR: usize = 8;
/// How many connections may come from the same address: the one that is let in, the next one if
/// nobody has noticed yet that this is lost, and one more. Otherwise a single device could keep all
/// others out.
pub const MOST_FROM_ONE_ADDRESS: usize = 3;
/// How long a server may take to introduce itself, all in all.
const INTRODUCTION: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// Someone who looks for the right delay tries out many, and saving wears the flash. So this is how
/// long to wait after a change,
const SETTLED: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 3_000 });
/// and how long between two times, whatever a server does.
pub const BETWEEN_SAVES: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 60 });

/// What a server can change that has to outlast a restart.
#[derive(Clone, PartialEq)]
struct Lasting {
    delay_ms: u32,
    /// The one that has played here last.
    last_server: Option<String>,
}

impl Lasting {
    fn stored(settings: &Settings) -> Lasting {
        Lasting {
            delay_ms: settings.config.output_delay_ms,
            last_server: settings.config.last_server.clone(),
        }
    }
}

/// Works from the moment that the speaker is announced until it no longer is. Nothing in here
/// outlasts that.
pub struct Host<'a> {
    me: &'a mut Sendspin,
    settings: Settings,
    /// Servers on their way in or out. Each of them has a connection.
    door: JoinSet<Option<Candidate>>,
    /// Where all connections come from. A ticket is gone as soon as its connection is.
    tickets: Vec<(IpAddr, Weak<()>)>,
    session: Option<Session>,
    /// Stays like this for the next server.
    muted: bool,
    lasting: Lasting,
    /// The same as far as it is in the settings file,
    stored: Lasting,
    /// when to write down what is different,
    store_at: Option<Instant>,
    /// and when that may be at the earliest.
    not_before: Instant,
}

impl Host<'_> {
    pub fn new(me: &mut Sendspin, settings: Settings) -> Host<'_> {
        let lasting = Lasting::stored(&settings);
        Host {
            me,
            settings,
            door: JoinSet::new(),
            tickets: Vec::new(),
            session: None,
            muted: false,
            stored: lasting.clone(),
            lasting,
            store_at: None,
            not_before: Instant::now(),
        }
    }

    /// Returns why it is over: `Shutdown`, or `Restart` if the speaker has to be announced anew.
    pub async fn serve(
        mut self,
        listener: &TcpListener,
        identity: &Arc<Identity>,
        stop: &mut Stop,
    ) -> GoodbyeReason {
        let mut outdated = false;
        self.show_empty();
        let reason = loop {
            let store_at = self.store_at;
            tokio::select! {
                _ = stop.wait() => break GoodbyeReason::Shutdown,
                done = step(&mut self.session) => self.check(done),
                accepted = listener.accept(), if self.door.len() < MOST_AT_DOOR => {
                    self.open(accepted, identity);
                }
                Some(server) = self.door.join_next() => {
                    if let Ok(Some(server)) = server {
                        self.admit(server);
                    }
                }
                Some(order) = self.me.plug.orders.recv() => self.tell(|s| s.order(order)),
                Ok(()) = self.me.plug.volume.level.changed() => {
                    self.muted &= self.session.is_some(); // the session sees to it if there is one
                    self.tell(Session::volume_changed);
                }
                Ok(()) = self.me.plug.following.changed() => {
                    let available = !*self.me.plug.following.borrow_and_update();
                    self.tell(|s| s.set_available(available));
                }
                Ok(()) = self.me.settings.changed() => outdated |= !self.change_settings(),
                () = sleep_until(store_at.unwrap_or_else(Instant::now)), if store_at.is_some() => {
                    self.store();
                }
            }
            self.note();
            // Music goes on under the old name. Nobody would understand why it stops.
            if outdated && !self.session.as_ref().is_some_and(Session::is_playing) {
                break GoodbyeReason::Restart;
            }
        };
        let storing = self.store();
        if let Some(session) = self.session {
            // Servers come back by themselves, as soon as the speaker is announced again.
            session.end(Some(reason)).await;
        }
        if let Some(storing) = storing {
            let _ = storing.await;
        }
        reason
    }

    /// Someone has connected.
    fn open(&mut self, accepted: io::Result<(TcpStream, SocketAddr)>, identity: &Arc<Identity>) {
        match accepted {
            // Soloist runs on this speaker, too, and has no business here.
            #[cfg(target_os = "linux")]
            Ok((_, from)) if !crate::spotify::room::is_welcome(from) => {}
            Ok((stream, from)) => {
                if let Some(ticket) = self.ticket(from.ip()) {
                    let (identity, settings) = (identity.clone(), self.settings.clone());
                    self.door.spawn(meet(stream, ticket, identity, settings));
                }
            }
            // Too many open files, for example. This takes up a place at the door for a moment, so
            // it doesn't go round in circles.
            Err(e) => {
                debug!("Sendspin: can't accept a connection: {e}");
                self.see_off(sleep(Duration::from_secs(1)));
            }
        }
    }

    /// Every connection needs one.
    fn ticket(&mut self, from: IpAddr) -> Option<Arc<()>> {
        self.tickets.retain(|(_, ticket)| ticket.strong_count() > 0);
        let same = self.tickets.iter().filter(|(ip, _)| *ip == from);
        if same.count() >= MOST_FROM_ONE_ADDRESS {
            return None;
        }
        let ticket = Arc::new(());
        self.tickets.push((from, Arc::downgrade(&ticket)));
        Some(ticket)
    }

    /// Lets a server in that has introduced itself, or sends it away.
    fn admit(&mut self, server: Candidate) {
        let new = (server.link.server_id(), &*server.wants.activities);
        let here = self.session.as_ref();
        let here = here.map(|s| (s.server_id(), s.activities()));
        let goes_first = here.is_none_or(|here| goes_first(new, here, &self.lasting.last_server));
        // The switch may have been used while the server introduced itself.
        let refusal = match self.settings.lets_guests_in() {
            Err(end) => end.reason,
            Ok(()) if !goes_first => Some(GoodbyeReason::ConcurrentAttempt),
            Ok(()) => None,
        };
        if let Some(reason) = refusal {
            debug!("Sendspin: {:?} isn't let in: {reason:?}", server.name);
            return self.see_off(server.link.close(Some(reason)));
        }
        if LOG.take() {
            info!("Sendspin: {:?} is here", server.name);
        }
        if let Some(old) = self.session.take() {
            self.see_off(old.end(Some(GoodbyeReason::AnotherServer)));
        }
        let (delay_ms, muted) = (self.lasting.delay_ms, self.muted);
        self.session = Some(Session::new(server, &self.me.plug, delay_ms, muted));
    }

    /// Gives a server that has to go the time to hear why.
    fn see_off(&mut self, farewell: impl Future<Output = ()> + Send + 'static) {
        self.door.spawn(async {
            farewell.await;
            None
        });
    }

    /// Tells something to the server that is here, if there is one.
    fn tell(&mut self, tell: impl FnOnce(&mut Session) -> Result<()>) {
        if let Some(session) = &mut self.session {
            let done = tell(session);
            self.check(done.map_err(End::from));
        }
    }

    /// Ends the session if something is wrong.
    fn check(&mut self, done: Result<(), End>) {
        let Err(end) = done else { return };
        if let Some(session) = self.session.take() {
            if LOG.take() {
                info!("Sendspin: the server has to go: {}", end.why);
            }
            self.see_off(session.end(end.reason));
            self.show_empty();
        }
    }

    /// Returns whether the speaker is still announced as it should be.
    fn change_settings(&mut self) -> bool {
        let new = self.me.settings.borrow_and_update().clone();
        let is_same = new.is_same_speaker(&self.settings);
        self.settings = new;
        let stored = Lasting::stored(&self.settings);
        // Otherwise it is the one that was stored here, and there may be a newer one by now.
        if stored.delay_ms != self.stored.delay_ms {
            self.lasting.delay_ms = stored.delay_ms;
            self.tell(|s| s.set_delay_ms(stored.delay_ms));
        }
        self.stored = stored;
        self.check(self.settings.lets_guests_in());
        if self.session.is_none() {
            self.show_empty();
        }
        is_same
    }

    /// What to say while there is no server.
    fn show_empty(&self) {
        let prompt = if self.settings.config.unpaired_access {
            let text = "Open it on the same network. This speaker shows up there by itself.";
            Prompt::new("Waiting for Music Assistant", text, &[])
        } else {
            let text = "This speaker can't be paired yet, so please allow Music Assistant to play here without it.";
            let button = ("Open the settings", Press::OpenPage);
            Prompt::new("One more step", text, &[button])
        };
        self.me.plug.show.playing(Playing {
            prompt,
            ..Default::default()
        });
    }

    /// Notices what the server has changed.
    fn note(&mut self) {
        let Some(session) = &self.session else { return };
        self.muted = session.is_muted();
        let mut now = Lasting {
            delay_ms: session.delay_ms(),
            ..self.lasting.clone()
        };
        if session.activities().contains(&Activity::Playback) {
            now.last_server = Some(session.server_id().to_string());
        }
        if now != self.lasting {
            self.lasting = now;
            self.store_at = Some(self.not_before.max(Instant::now() + SETTLED));
        }
    }

    /// Writes down what is different, in the background, because the flash is slow and sound has
    /// to go on.
    fn store(&mut self) -> Option<JoinHandle<()>> {
        self.store_at = None;
        if self.stored == self.lasting {
            return None;
        }
        self.stored = self.lasting.clone();
        self.not_before = Instant::now() + BETWEEN_SAVES;
        let (file, lasting) = (self.me.file.clone(), self.lasting.clone());
        Some(spawn_blocking(move || {
            let stored = file.change(|c| {
                c.sendspin.output_delay_ms = lasting.delay_ms;
                c.sendspin.last_server = lasting.last_server;
            });
            if let Some(e) = stored.err().filter(|_| LOG.take()) {
                warn!("Sendspin: what the server has changed couldn't be saved: {e}");
            }
        }))
    }
}

/// The next step of the session, if there is one.
async fn step(session: &mut Option<Session>) -> Result<(), End> {
    match session {
        Some(session) => session.step().await,
        None => std::future::pending().await,
    }
}

/// Whether a server takes the place of the one that is here (spec §6.1.1).
pub fn goes_first(
    (new, wants): (&str, &[Activity]),
    (here, does): (&str, &[Activity]),
    last_server: &Option<String>,
) -> bool {
    if new == here {
        return true; // it has come back, and maybe couldn't say goodbye
    }
    match (activity_rank(wants), activity_rank(does)) {
        (0, 0) => last_server.as_deref() == Some(new),
        (new, here) => new >= here,
    }
}

/// Gets to know a server that has just connected, if it introduces itself in time.
async fn meet(
    stream: TcpStream,
    ticket: Arc<()>,
    identity: Arc<Identity>,
    settings: Settings,
) -> Option<Candidate> {
    let introduction = introduce(stream, ticket, identity, &settings);
    match timeout(INTRODUCTION, introduction).await {
        Ok(Ok(candidate)) => return Some(candidate),
        Ok(Err(e)) => debug!("Sendspin: a server didn't get in: {}", End::from(e).why),
        Err(_) => debug!("Sendspin: a server took too long"),
    }
    None
}

/// From the first byte to what the server wants here.
async fn introduce(
    stream: TcpStream,
    ticket: Arc<()>,
    identity: Arc<Identity>,
    settings: &Settings,
) -> Result<Candidate> {
    let mut link = Link::accept(stream, ticket, identity).await?;
    let IncomingMessage::ServerHello(ServerHello { mut name }) = next_message(&mut link).await?
    else {
        bail!("it doesn't say hello");
    };
    tidy(&mut name, 64);
    let guests = settings.config.unpaired_access;
    link.send(OutgoingMessage::ClientHello(ClientHello {
        name: settings.name.clone(),
        device_info: DeviceInfo {
            product_name: "Harman Kardon Invoke",
            manufacturer: "Encore",
            software_version: encore_common::VERSION,
            mac_address: mac_address(),
        },
        supported_roles: &ROLES,
        player_v1_support: PlayerV1Support {
            supported_formats: player::supported_formats(),
            buffer_capacity: player::BUFFER_CAPACITY_BYTES,
        },
        supported_pair_methods: SupportedPairMethods::default(),
        unpaired_access: UnpairedAccess { enabled: guests },
    }))?;
    loop {
        let IncomingMessage::ServerActivate(wants) = next_message(&mut link).await? else {
            bail!("it doesn't say what it wants");
        };
        match admit_activation(None, wants, link.psk(), guests) {
            Ok(wants) => return Ok(Candidate { link, name, wants }),
            Err(ActivationReject::PairAbortUnsupported) => link.refuse_pairing()?,
            Err(ActivationReject::Goodbye(reason)) => {
                link.close(Some(reason)).await;
                bail!("it wants something that it may not: {reason:?}");
            }
        }
    }
}

async fn next_message(link: &mut Link) -> Result<IncomingMessage> {
    match link.receive().await? {
        (_, Incoming::Json(message)) => Ok(message),
        (_, Incoming::Binary(_)) => bail!("it is too early for that"),
    }
}

/// Of the Wi-Fi, for servers that want to recognize a speaker by it.
fn mac_address() -> Option<String> {
    let address = std::fs::read_to_string("/sys/class/net/wlan0/address").ok()?;
    let address = address.trim().to_ascii_lowercase();
    (address.len() == 17).then_some(address)
}
