//! The TCP connections between the speakers of a group.
//!
//! Each speaker listens on port 48200 and connects to those it finds. So that there is only one
//! connection between two of them, the one with the lower ID makes it.
//!
//! There are no passwords here, so everyone on the network can come in and pose as a speaker. All
//! that a connection may take up is limited: time, places, and how much it says at once.

use super::wire::{self, ChannelAssignment, GroupPacket, PacketType, HEADER_SIZE};
use crate::plugin::quota::Quota;
#[cfg(target_os = "linux")]
use crate::spotify::room::{is_here, is_welcome};
use crate::tickets::{Ticket, Tickets};
use anyhow::{bail, ensure, Context, Result};
use encore_common::service::tidy;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tracing::{info, trace, warn};

#[cfg(not(target_os = "linux"))]
fn is_here(_: IpAddr) -> bool {
    false
}
#[cfg(not(target_os = "linux"))]
fn is_welcome(_: SocketAddr) -> bool {
    true
}

/// TCP listen port for group mesh control connections.
pub const GROUP_PORT: u16 = crate::home::GROUP;
/// UDP port for group audio streaming (fire-and-forget, no backpressure).
pub const GROUP_AUDIO_PORT: u16 = crate::home::GROUP_SOUND;
/// Tests stay on this computer.
pub const HERE: Ipv4Addr = if cfg!(test) {
    Ipv4Addr::LOCALHOST
} else {
    Ipv4Addr::UNSPECIFIED
};

/// How many other speakers a group can have.
pub const MOST_PEERS: usize = 32;
/// Places for speakers that come back before anyone has noticed that they were gone.
const SPARE: usize = 8;
/// How many speakers may be called at the same time because a member has named them. They may not
/// exist, and mustn't keep the others waiting.
const MOST_HINTS: usize = 8;
const MOST_FROM_ONE_ADDRESS: usize = 4;
/// How long the other side may take to say who it is, and to answer at all. Bluetooth can hold up
/// the Wi-Fi of a speaker for more than ten seconds.
const INTRODUCTION: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 15 });
/// Someone who takes nothing any more for this long is gone.
const STUCK: Duration = Duration::from_secs(30);
pub const LONGEST_ID: usize = 64;
pub const LONGEST_NAME: usize = 64;
/// The others decide how often they give a reason to write to the log.
static LOG: Quota = Quota::new("Group");

/// Events from the peer layer to the group subsystem. Each connection has its own number, because
/// a speaker can have several for a moment, and only one of them counts.
#[derive(Debug)]
pub enum PeerEvent {
    /// A new peer connected (either inbound or outbound). It stays for as long as `writer` does.
    Connected {
        connection: u64,
        peer_id: String,
        name: String,
        address: IpAddr,
        channel: ChannelAssignment,
        writer: PeerWriter,
    },
    /// A speaker has connected, but the connection has to come from this side.
    CallBack { peer_id: String, address: IpAddr },
    /// A peer disconnected.
    Disconnected { connection: u64, peer_id: String },
    /// Received a packet from a peer.
    Packet {
        connection: u64,
        peer_id: String,
        packet: GroupPacket,
    },
}

/// Handle to a connected peer's write half.
pub struct PeerWriter {
    pub(super) tx: mpsc::Sender<Vec<u8>>,
}

impl std::fmt::Debug for PeerWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerWriter").finish()
    }
}

impl PeerWriter {
    /// Send a packet to this peer (non-blocking, drops on backpressure).
    pub fn send(&self, packet: &GroupPacket, seq: u32) -> bool {
        let data = wire::encode(packet, seq);
        self.tx.try_send(data).is_ok()
    }
}

/// What a speaker says about itself.
#[derive(Clone)]
struct Introduction {
    id: String,
    name: String,
    channel: ChannelAssignment,
}

/// Where connections have failed. Whoever has no luck tries again and again, so the reason is only
/// logged once for each address, until it works from there.
#[derive(Clone, Default)]
struct Failures(Arc<Mutex<Vec<IpAddr>>>);

impl Failures {
    /// After this many addresses, someone is making them up.
    const MOST: usize = 256;

    fn list(&self) -> std::sync::MutexGuard<'_, Vec<IpAddr>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_news(&self, address: IpAddr) -> bool {
        let mut list = self.list();
        let is_news = list.len() < Failures::MOST && !list.contains(&address);
        if is_news {
            list.push(address);
        }
        is_news
    }

    fn tell(&self, address: IpAddr, why: impl std::fmt::Display) {
        if self.is_news(address) {
            info!("Group: no connection with {address}, and this is only said once: {why}");
        }
    }

    fn forget(&self, address: IpAddr) {
        self.list().retain(|a| *a != address);
    }
}

/// Manages all TCP connections to group peers.
pub struct PeerManager {
    us: Arc<Introduction>,
    writers: HashMap<String, PeerWriter>,
    /// For the connections that this speaker is making.
    calls: Tickets,
    /// The same for those that a member has named.
    hints: Tickets,
    failures: Failures,
    event_tx: mpsc::Sender<PeerEvent>,
    event_rx: Option<mpsc::Receiver<PeerEvent>>,
    seq: u32,
}

impl PeerManager {
    pub fn new(id: String, name: String, channel: ChannelAssignment) -> Self {
        let (event_tx, event_rx) = mpsc::channel(256);
        Self {
            us: Arc::new(Introduction { id, name, channel }),
            writers: HashMap::new(),
            calls: Tickets::new(1, MOST_PEERS),
            hints: Tickets::new(1, MOST_HINTS),
            failures: Failures::default(),
            event_tx,
            event_rx: Some(event_rx),
            seq: 0,
        }
    }

    /// Take the event receiver (can only be called once).
    pub fn take_event_rx(&mut self) -> mpsc::Receiver<PeerEvent> {
        self.event_rx.take().expect("event_rx already taken")
    }

    /// Lets other speakers in. Soloist runs on this speaker, too, and has no business here.
    pub fn listen(
        &self,
        mut ports: Ports,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let (us, event_tx) = (self.us.clone(), self.event_tx.clone());
        let failures = self.failures.clone();
        async move {
            let listener = ports.control().await;
            info!("Group: listening on port {}", GROUP_PORT);
            serve(listener, is_welcome, us, event_tx, failures).await
        }
    }

    /// Initiate a connection to a discovered peer (if we should be the initiator).
    pub fn connect_to_peer(&mut self, peer_id: &str, address: IpAddr) {
        if self.should_call(peer_id) {
            // One attempt at a time is enough. Others will be made if this one fails.
            let ticket = self.calls.take(address);
            self.call(address, ticket, true);
        }
    }

    /// The same, if a member says that there is one.
    pub fn follow_hint(&mut self, peer_id: &str, address: IpAddr) {
        if self.should_call(peer_id) {
            let ticket = self.hints.take(address);
            self.call(address, ticket, false);
        }
    }

    /// The same, if nobody knows who is there.
    pub fn connect_to_address(&mut self, address: IpAddr) {
        let ticket = self.calls.take(address);
        self.call(address, ticket, true);
    }

    fn should_call(&self, peer_id: &str) -> bool {
        // Only the speaker with the smaller peer_id initiates
        self.us.id.as_str() < peer_id && !self.writers.contains_key(peer_id)
    }

    fn call(&self, address: IpAddr, ticket: Option<Ticket>, tells: bool) {
        let Some(ticket) = ticket.filter(|_| self.writers.len() < MOST_PEERS) else {
            return;
        };
        // Something else could be at the port, such as Soloist, and pose as a speaker.
        if is_here(address) {
            return;
        }
        let (us, event_tx) = (self.us.clone(), self.event_tx.clone());
        let failures = self.failures.clone();
        tokio::spawn(async move {
            let calling = async {
                let mut stream = connect((address, GROUP_PORT).into()).await?;
                let them = introduce(&mut stream, &us).await?;
                // It has heard who we are, and calls back.
                ensure!(us.id < them.id, "the other speaker has to make it");
                anyhow::Ok((stream, them))
            };
            let met = timeout(INTRODUCTION, calling).await;
            drop(ticket);
            match met.context("no answer").and_then(|met| met) {
                Ok((stream, them)) => converse(stream, address, them, event_tx).await,
                Err(why) if tells => failures.tell(address, format!("{why:#}")),
                Err(_) => {}
            }
        });
    }

    /// Register a writer for a connected peer.
    pub fn add_writer(&mut self, peer_id: String, address: IpAddr, writer: PeerWriter) {
        self.failures.forget(address);
        self.writers.insert(peer_id, writer);
    }

    /// Says why a speaker that has introduced itself can't stay.
    pub fn refuse(&self, address: IpAddr, why: &str) {
        self.failures.tell(address, why);
    }

    /// Remove a disconnected peer's writer.
    pub fn remove_writer(&mut self, peer_id: &str) {
        self.writers.remove(peer_id);
    }

    /// Broadcast a packet to all connected peers.
    /// Skips peers with full write channels — health checks handle dead peers.
    pub fn broadcast(&mut self, packet: &GroupPacket) {
        self.seq = self.seq.wrapping_add(1);
        let data = wire::encode(packet, self.seq);
        for (id, writer) in self.writers.iter() {
            if writer.tx.try_send(data.clone()).is_err() {
                trace!("Group: skipped packet to peer {} (backpressure)", id);
            }
        }
    }

    /// Send a packet to a specific peer. Returns false if peer not found.
    pub fn send_to(&mut self, peer_id: &str, packet: &GroupPacket) -> bool {
        self.seq = self.seq.wrapping_add(1);
        if let Some(writer) = self.writers.get(peer_id) {
            writer.send(packet, self.seq)
        } else {
            false
        }
    }

    /// Number of connected peers.
    pub fn peer_count(&self) -> usize {
        self.writers.len()
    }

    /// Get the set of connected peer IDs (for iterating without borrow conflicts).
    pub fn connected_peer_ids(&self) -> Vec<String> {
        self.writers.keys().cloned().collect()
    }
}

/// Connects from a port that only root can use. The firewall lets no others through to the group
/// port of another speaker, because Soloist could pose as this one there.
async fn connect(to: SocketAddr) -> io::Result<TcpStream> {
    const PORTS: std::ops::Range<u16> = 600..1024;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in PORTS {
        let n = NEXT.fetch_add(1, Ordering::Relaxed) + u64::from(std::process::id());
        let port = PORTS.start + (n % PORTS.len() as u64) as u16;
        let socket = match to {
            SocketAddr::V4(_) => TcpSocket::new_v4()?,
            SocketAddr::V6(_) => TcpSocket::new_v6()?,
        };
        let from = match to {
            SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
            SocketAddr::V6(_) => SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port)),
        };
        match socket.bind(from) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
            Err(_) => break, // not root, on a developer's computer
        }
        match socket.connect(to).await {
            // The last connection from there has only just ended.
            Err(e) if e.kind() == io::ErrorKind::AddrNotAvailable => continue,
            done => return done,
        }
    }
    TcpStream::connect(to).await
}

/// Keeps the ports while groups are off. Otherwise, another program on this speaker could take
/// them, and other speakers would mistake it for this one.
#[derive(Default)]
pub struct Ports {
    /// It doesn't listen, so whoever connects is turned away as if nobody was there.
    tcp: Option<TcpSocket>,
    udp: Option<UdpSocket>,
}

impl Ports {
    pub async fn hold() -> Ports {
        let tcp = || {
            let tcp = TcpSocket::new_v4()?;
            // Old connections may keep the port for another minute, but nobody else may share it.
            tcp.set_reuseaddr(true)?;
            tcp.bind((HERE, GROUP_PORT).into())?;
            tcp.set_reuseaddr(false)?;
            Ok(tcp)
        };
        let warn = |e: &io::Error| warn!("Group: could not hold a port: {e}");
        let (tcp, udp) = tokio::join!(patiently(tcp), patiently(sound_port));
        Ports {
            tcp: tcp.inspect_err(warn).ok(),
            udp: udp.inspect_err(warn).ok(),
        }
    }

    /// The one for sound, which has to be this one: the others send there, and the firewall lets
    /// nothing else through.
    pub async fn sound(&mut self) -> io::Result<UdpSocket> {
        match self.udp.take() {
            Some(held) => Ok(held),
            None => patiently(sound_port).await,
        }
    }

    async fn control(&mut self) -> TcpListener {
        if let Some(held) = self.tcp.take() {
            let _ = held.set_reuseaddr(true);
            if let Ok(listener) = held.listen(128) {
                return listener;
            }
        }
        let mut has_failed = false;
        loop {
            match TcpListener::bind((HERE, GROUP_PORT)).await {
                Ok(listener) => return listener,
                Err(e) if !has_failed => {
                    warn!("Group: port {GROUP_PORT} isn't free, trying again: {e}");
                    has_failed = true;
                }
                Err(_) => {}
            }
            sleep(Duration::from_secs(5)).await;
        }
    }
}

fn sound_port() -> io::Result<UdpSocket> {
    let socket = std::net::UdpSocket::bind((HERE, GROUP_AUDIO_PORT))?;
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket)
}

/// Right after a restart, a port may not be free yet.
async fn patiently<T>(bind: impl Fn() -> io::Result<T>) -> io::Result<T> {
    for _ in 0..20 {
        match bind() {
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {}
            done => return done,
        }
        sleep(Duration::from_millis(100)).await;
    }
    bind()
}

async fn serve(
    listener: TcpListener,
    is_welcome: fn(SocketAddr) -> bool,
    us: Arc<Introduction>,
    event_tx: mpsc::Sender<PeerEvent>,
    failures: Failures,
) {
    let mut tickets = Tickets::new(MOST_FROM_ONE_ADDRESS, MOST_PEERS + SPARE);
    loop {
        let (stream, from) = match listener.accept().await {
            Ok(new) => new,
            Err(e) => {
                // Too many open files, for example. That doesn't change at once.
                if LOG.take() {
                    warn!("Group: TCP accept error: {}", e);
                }
                sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let address = from.ip();
        if !is_welcome(from) {
            failures.tell(address, "a program on this speaker has no business here");
            continue;
        }
        let Some(ticket) = tickets.take(address) else {
            failures.tell(address, "too many connections at once");
            continue;
        };
        let (us, event_tx, failures) = (us.clone(), event_tx.clone(), failures.clone());
        tokio::spawn(async move {
            match meet(stream, &us).await {
                // When both connect at the same time, only one connection may stay. That is the one
                // from the lower ID.
                Ok((_, them)) if us.id < them.id => {
                    let peer_id = them.id;
                    let _ = event_tx
                        .send(PeerEvent::CallBack { peer_id, address })
                        .await;
                }
                Ok((stream, them)) => converse(stream, address, them, event_tx).await,
                Err(why) => failures.tell(address, format!("{why:#}")),
            }
            drop::<Ticket>(ticket);
        });
    }
}

/// Someone has connected.
async fn meet(mut stream: TcpStream, us: &Introduction) -> Result<(TcpStream, Introduction)> {
    let met = timeout(INTRODUCTION, introduce(&mut stream, us)).await;
    let them = met.context("it didn't say who it is in time")??;
    Ok((stream, them))
}

/// Both sides say who they are.
async fn introduce(stream: &mut TcpStream, us: &Introduction) -> Result<Introduction> {
    // Disable Nagle for low-latency audio streaming
    let _ = stream.set_nodelay(true);

    // The ID is in front of the name: "peer_id\0display_name"
    let hello = GroupPacket::PeerInfo {
        name: format!("{}\0{}", us.id, us.name),
        channel: us.channel,
    };
    stream.write_all(&wire::encode(&hello, 0)).await?;

    let (kind, payload) = read_packet(stream).await?;
    let Some(PacketType::PeerInfo) = kind else {
        bail!("it doesn't introduce itself");
    };
    let GroupPacket::PeerInfo { name, channel } =
        wire::decode_payload(PacketType::PeerInfo, &payload)?
    else {
        bail!("it doesn't introduce itself");
    };
    let (id, name) = name.split_once('\0').unwrap_or((&name, &name));
    let mut name = name.to_string();
    tidy(&mut name, LONGEST_NAME);
    ensure!(
        (1..=LONGEST_ID).contains(&id.len()) && !id.contains(char::is_control),
        "its ID isn't one"
    );
    // mDNS can discover our own service.
    ensure!(id != us.id, "that is this speaker itself");
    Ok(Introduction {
        id: id.to_string(),
        name,
        channel,
    })
}

async fn read_packet(
    from: &mut (impl AsyncRead + Unpin),
) -> io::Result<(Option<PacketType>, Vec<u8>)> {
    let mut header = [0u8; HEADER_SIZE];
    from.read_exact(&mut header).await?;
    let (kind, _, length) = wire::read_header(&header)?;
    let mut payload = vec![0u8; length as usize];
    from.read_exact(&mut payload).await?;
    Ok((kind, payload))
}

/// Passes on what a speaker says until it is gone, or until nobody here wants to talk to it any
/// more. The latter is so when its [`PeerWriter`] is dropped.
async fn converse(
    stream: TcpStream,
    address: IpAddr,
    them: Introduction,
    event_tx: mpsc::Sender<PeerEvent>,
) {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let connection = LAST.fetch_add(1, Ordering::Relaxed) + 1;
    let peer_id = them.id;
    let (tx, mut outgoing) = mpsc::channel::<Vec<u8>>(512);
    let hello = PeerEvent::Connected {
        connection,
        peer_id: peer_id.clone(),
        name: them.name,
        address,
        channel: them.channel,
        writer: PeerWriter { tx },
    };
    if event_tx.send(hello).await.is_err() {
        return;
    }

    let (mut reader, mut writer) = stream.into_split();
    let writing = async {
        while let Some(data) = outgoing.recv().await {
            if !matches!(timeout(STUCK, writer.write_all(&data)).await, Ok(Ok(()))) {
                break;
            }
        }
    };
    let reading = async {
        while let Ok((kind, payload)) = read_packet(&mut reader).await {
            // Unknown packet types are silently skipped (forward compatibility)
            let Some(kind) = kind else { continue };
            let packet = match wire::decode_payload(kind, &payload) {
                Ok(packet) => packet,
                Err(e) => {
                    if LOG.take() {
                        warn!("Group: decode error from {}: {}", peer_id, e);
                    }
                    continue;
                }
            };
            let event = PeerEvent::Packet {
                connection,
                peer_id: peer_id.clone(),
                packet,
            };
            if event_tx.send(event).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        _ = writing => {}
        _ = reading => {}
    }

    let gone = PeerEvent::Disconnected {
        connection,
        peer_id,
    };
    let _ = event_tx.send(gone).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    const FREE_PORT: (Ipv4Addr, u16) = (Ipv4Addr::LOCALHOST, 0);

    struct Port {
        address: SocketAddr,
        events: mpsc::Receiver<PeerEvent>,
        failures: Failures,
    }

    async fn port(is_welcome: fn(SocketAddr) -> bool) -> Port {
        let listener = TcpListener::bind(FREE_PORT).await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, events) = mpsc::channel(16);
        let failures = Failures::default();
        let serving = serve(
            listener,
            is_welcome,
            Arc::new(speaker("m")),
            tx,
            failures.clone(),
        );
        tokio::spawn(serving);
        Port {
            address,
            events,
            failures,
        }
    }

    fn speaker(id: &str) -> Introduction {
        Introduction {
            id: id.into(),
            name: format!("Speaker {id}"),
            channel: ChannelAssignment::Left,
        }
    }

    /// Everything the other side still sends until it hangs up.
    async fn rest(mut stream: TcpStream) -> usize {
        let mut all = Vec::new();
        let reading = stream.read_to_end(&mut all);
        let _ = timeout(Duration::from_secs(5), reading)
            .await
            .expect("still connected");
        all.len()
    }

    #[tokio::test]
    async fn who_isnt_welcome_hears_nothing() {
        let port = port(|_| false).await;
        let stream = TcpStream::connect(port.address).await.unwrap();
        assert_eq!(rest(stream).await, 0);
        assert_eq!(port.failures.list().len(), 1);
    }

    #[tokio::test]
    async fn who_says_nothing_has_to_go() {
        let mut port = port(|_| true).await;
        let stream = TcpStream::connect(port.address).await.unwrap();
        assert!(rest(stream).await > 0, "our own introduction");
        assert!(port.events.try_recv().is_err());
    }

    #[tokio::test]
    async fn one_address_cant_take_all_places() {
        let port = port(|_| true).await;
        let mut waiting = Vec::new();
        for _ in 0..MOST_FROM_ONE_ADDRESS {
            let mut stream = TcpStream::connect(port.address).await.unwrap();
            stream.read_u8().await.unwrap();
            waiting.push(stream);
        }
        let one_more = TcpStream::connect(port.address).await.unwrap();
        assert_eq!(rest(one_more).await, 0);
    }

    #[tokio::test]
    async fn only_real_speakers_get_in() {
        let mut port = port(|_| true).await;
        let long = "a".repeat(LONGEST_ID + 1);
        for (id, why) in [
            ("", "no ID"),
            (&*long, "too long"),
            ("a\nb", "would make up lines in the log"),
            ("m", "itself"),
        ] {
            let mut stream = TcpStream::connect(port.address).await.unwrap();
            let _ = introduce(&mut stream, &speaker(id)).await;
            rest(stream).await;
            assert!(port.events.try_recv().is_err(), "{why}");
        }

        // The connection has to come from here.
        let mut stream = TcpStream::connect(port.address).await.unwrap();
        introduce(&mut stream, &speaker("z")).await.unwrap();
        rest(stream).await;
        let event = port.events.recv().await;
        assert!(matches!(event, Some(PeerEvent::CallBack { peer_id, .. }) if peer_id == "z"));

        let mut stream = TcpStream::connect(port.address).await.unwrap();
        let them = introduce(&mut stream, &speaker("a")).await.unwrap();
        assert_eq!((&*them.id, &*them.name), ("m", "Speaker m"));
        let Some(PeerEvent::Connected {
            connection,
            peer_id,
            writer,
            ..
        }) = port.events.recv().await
        else {
            panic!("not connected");
        };
        assert_eq!(peer_id, "a");

        // Nobody wants to talk to it any more, so it can't go on talking.
        drop(writer);
        rest(stream).await;
        let gone = port.events.recv().await;
        assert!(
            matches!(gone, Some(PeerEvent::Disconnected { connection: c, .. }) if c == connection)
        );
    }

    #[tokio::test]
    async fn calls_come_from_ports_that_only_root_can_use() {
        let mut port = port(|_| true).await;
        // More than one at the same time, too.
        for _ in 0..3 {
            let mut stream = connect(port.address).await.unwrap();
            let is_root = !cfg!(unix) || is_root();
            assert_eq!(stream.local_addr().unwrap().port() < 1024, is_root);
            introduce(&mut stream, &speaker("z")).await.unwrap();
            assert!(port.events.recv().await.is_some());
        }
    }

    fn is_root() -> bool {
        #[cfg(unix)]
        return unsafe { libc::geteuid() == 0 };
        #[cfg(not(unix))]
        true
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn this_speaker_doesnt_call_itself() {
        let mut us = PeerManager::new("a".into(), "Kitchen".into(), ChannelAssignment::Stereo);
        for address in [Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED] {
            us.connect_to_peer("z", address.into());
            us.follow_hint("z", address.into());
            us.connect_to_address(address.into());
        }
        sleep(Duration::from_millis(200)).await;
        assert!(us.failures.list().is_empty(), "nothing was tried");
    }

    #[test]
    fn a_failure_is_only_news_once() {
        let failures = Failures::default();
        let from = |n: u16| IpAddr::from([192, 0, (n >> 8) as u8, n as u8]);
        assert!(failures.is_news(from(1)) && !failures.is_news(from(1)));
        assert!(failures.is_news(from(2)));
        failures.forget(from(1));
        assert!(failures.is_news(from(1)), "it had worked in between");
        for n in 0..2_000 {
            failures.is_news(from(n));
        }
        assert_eq!(failures.list().len(), Failures::MOST);
    }
}
