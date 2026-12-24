//! The way to a server: a WebSocket, and everything in it is encrypted.
//!
//! Servers connect to the speaker, not the other way round. Anyone on the network can, so there are
//! limits for everything, and [`Link::send`] never waits for a server that has stopped reading.

use super::noise::{complete_responder_handshake, Identity, NoiseSession};
use super::protocol::{
    parse_incoming_json, ClientGoodbye, ClientInit, GoodbyeReason, IncomingMessage, NoiseHandshake,
    OutgoingMessage, PairAbort, PskCategory, BIN_TYPE_AUDIO, BIN_TYPE_JSON, CIPHER_SUITE_CHACHA,
    PROTOCOL_VERSION,
};
use crate::noise::NOISE_MAX_MESSAGE;
use crate::tickets::Ticket;
use anyhow::{bail, ensure, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::{interval, sleep, sleep_until, timeout, timeout_at};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{header::ORIGIN, StatusCode};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{accept_hdr_async_with_config, WebSocketStream};

/// Where servers knock. The announcement on the network says so.
pub const PATH: &str = "/sendspin";
/// A message of the handshake can't be bigger than this, by the rules of the protocol.
const LARGEST_IN_HANDSHAKE: usize = 16_384;
/// Messages that wait until the network takes them. There are a few per second.
const QUEUE: usize = 64;

/// How much a server may send is measured in time. A piece of sound counts as this much, and there
/// are about forty per second.
const PIECE: Duration = Duration::from_millis(1);
/// Anything else counts as this much more, because others hear about it, such as the dashboards.
/// There are a few per second.
pub(super) const MESSAGE: Duration = Duration::from_millis(5);
/// So much may come at once. Whoever sends more has to wait.
pub(super) const AT_ONCE: Duration = Duration::from_secs(1);

/// How long the network may take for one.
const PATIENCE: Duration = millis(5_000, 300);
/// How often to ask a server whether it is still there,
const PING: Duration = millis(10_000, 200);
/// and how long it may be silent.
pub(super) const SILENT: Duration = millis(30_000, 5_000);
/// How long to wait until a server has heard the last words.
const FAREWELL: Duration = Duration::from_secs(1);

/// Tests don't have all day.
const fn millis(really: u64, in_tests: u64) -> Duration {
    Duration::from_millis(if cfg!(test) { in_tests } else { really })
}

type Socket = WebSocketStream<TcpStream>;

pub enum Incoming {
    Json(IncomingMessage),
    /// Its first byte says what it is.
    Binary(Vec<u8>),
}

pub struct Link {
    identity: Arc<Identity>,
    noise: NoiseSession,
    incoming: SplitStream<Socket>,
    heard_at: Instant,
    /// The time that the server has used up by what it has sent.
    busy_until: Instant,
    outgoing: mpsc::Sender<Message>,
    /// Ends with the link.
    writer: JoinSet<()>,
    /// What has to wait after a change of keys, until the server goes on.
    held: Option<Vec<OutgoingMessage>>,
    /// Attempts to pair since the last handshake.
    pairings: u32,
    /// Counts for as long as the connection exists.
    _ticket: Ticket,
}

impl Link {
    /// Answers a server that has just connected. How long that may take is up to the caller.
    pub async fn accept(
        stream: TcpStream,
        ticket: Ticket,
        identity: Arc<Identity>,
    ) -> Result<Link> {
        stream.set_nodelay(true).ok();
        let mut socket = accept_hdr_async_with_config(stream, check, Some(limits())).await?;
        let noise = shake_hands(&mut socket, &identity).await?;
        let (sink, incoming) = socket.split();
        let (outgoing, queue) = mpsc::channel(QUEUE);
        let mut writer = JoinSet::new();
        writer.spawn(write(sink, queue));
        Ok(Link {
            identity,
            noise,
            incoming,
            heard_at: Instant::now(),
            busy_until: Instant::now(),
            outgoing,
            writer,
            held: None,
            pairings: 0,
            _ticket: ticket,
        })
    }

    /// Who the server is. It has proven that it has the key to this.
    pub fn server_id(&self) -> &str {
        &self.noise.server_id
    }

    pub fn psk(&self) -> PskCategory {
        self.noise.psk_category
    }

    /// The server is let in, so from now on it may send sound and covers.
    pub fn let_in(&mut self) {
        self.noise.decryptor.takes_media = true;
    }

    /// The next message, and when it came. Nothing is lost if this is dropped while it waits.
    pub async fn receive(&mut self) -> Result<(Instant, Incoming)> {
        loop {
            let data = match self.next().await? {
                Message::Binary(data) => data,
                Message::Ping(_) | Message::Pong(_) | Message::Close(_) => continue,
                _ => bail!("it sent something that isn't encrypted"),
            };
            if let Some(plain) = self.noise.decryptor.open(&data)? {
                if plain.first() != Some(&BIN_TYPE_AUDIO) {
                    self.busy_until += MESSAGE;
                }
                let message = match plain.split_first() {
                    Some((&BIN_TYPE_JSON, json)) => Incoming::Json(parse_incoming_json(json)?),
                    _ => Incoming::Binary(plain),
                };
                return Ok((self.heard_at, message));
            }
        }
    }

    /// The next thing that comes, unless there was too much of it. Then the server has to wait,
    /// because the network doesn't take any more either.
    async fn next(&mut self) -> Result<Message> {
        sleep_until((self.busy_until - AT_ONCE).into()).await;
        let limit = self.heard_at + SILENT;
        let next = timeout_at(limit.into(), self.incoming.next()).await;
        self.heard_at = Instant::now(); // before anything else, because the clocks are set by it
        self.busy_until = self.busy_until.max(self.heard_at) + PIECE;
        let message = next.context("it no longer answers")?;
        Ok(message.context("it has hung up")??)
    }

    /// Sends a message in the background. Fails once the server has stopped reading.
    pub fn send(&mut self, message: OutgoingMessage) -> Result<()> {
        if let Some(held) = &mut self.held {
            ensure!(held.len() < QUEUE, "it has new keys, but doesn't go on");
            held.push(message);
            return Ok(());
        }
        for frame in self.noise.encryptor.seal_json(&message)? {
            let sent = self.outgoing.try_send(Message::Binary(frame.into()));
            sent.ok().context("it doesn't read what it is sent")?;
        }
        Ok(())
    }

    /// Changes to new keys, which servers ask for now and then. Nothing else may be said until the
    /// server has sent its next `server/activate`.
    pub fn renew_keys(&mut self, first: &NoiseHandshake) -> Result<()> {
        ensure!(self.held.is_none(), "it wants new keys again already");
        let first = URL_SAFE_NO_PAD.decode(&first.data)?;
        let old = &self.noise;
        let (second, mut new) = complete_responder_handshake(
            &self.identity,
            &old.server_id,
            old.server_key,
            &old.handshake_hash,
            &first,
            false,
        )?;
        new.decryptor.takes_media = old.decryptor.takes_media;
        // The answer still goes out under the old keys.
        let data = URL_SAFE_NO_PAD.encode(&second);
        self.send(OutgoingMessage::NoiseHandshake(NoiseHandshake { data }))?;
        self.noise = new;
        (self.held, self.pairings) = (Some(Vec::new()), 0);
        Ok(())
    }

    /// The server has sent `server/activate`, so what had to wait can go out.
    pub fn go_on(&mut self) -> Result<()> {
        let held = self.held.take().unwrap_or_default();
        held.into_iter().try_for_each(|message| self.send(message))
    }

    /// Pairing isn't implemented, so every attempt ends at once.
    pub fn refuse_pairing(&mut self) -> Result<()> {
        self.pairings += 1;
        self.send(OutgoingMessage::PairAbort(PairAbort {
            pairing_index: self.pairings,
            reason: "method_not_supported",
        }))
    }

    /// Says why, if there is something to say, and gives the server a moment to hear it. In the
    /// middle of a change of keys it just hangs up, because nothing may be said then.
    pub async fn close(mut self, reason: Option<GoodbyeReason>) {
        if let Some(reason) = reason {
            let _ = self.send(OutgoingMessage::ClientGoodbye(ClientGoodbye { reason }));
        }
        // The writer ends as soon as it has sent what is left.
        self.outgoing = mpsc::channel(1).0;
        // Something unread would cut the connection off before the server has heard it all.
        let hangs_up = async { while self.next().await.is_ok() {} };
        let _ = timeout(FAREWELL, hangs_up).await;
    }
}

/// Both sides of it matter: whoever sends pings without reading the answers could fill the memory
/// with those, if they had no limit.
fn limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(NOISE_MAX_MESSAGE))
        .max_frame_size(Some(NOISE_MAX_MESSAGE))
        .read_buffer_size(8 * 1024)
        .write_buffer_size(0)
        .max_write_buffer_size(2 * NOISE_MAX_MESSAGE)
}

/// Browsers say which page a connection comes from, and none has any business here.
#[allow(clippy::result_large_err)] // that is how the library wants it
fn check(request: &Request, response: Response) -> Result<Response, ErrorResponse> {
    let status = if request.uri().path() != PATH {
        StatusCode::NOT_FOUND
    } else if request.headers().contains_key(ORIGIN) {
        StatusCode::FORBIDDEN
    } else {
        return Ok(response);
    };
    let mut refusal = ErrorResponse::new(None);
    *refusal.status_mut() = status;
    Err(refusal)
}

/// Sends what is in the queue, and asks now and then whether the server is still there. If one
/// takes too long, this ends, and whoever adds the next message finds out.
async fn write(mut socket: SplitSink<Socket, Message>, mut queue: mpsc::Receiver<Message>) {
    let mut ping = interval(PING);
    loop {
        let message = tokio::select! {
            message = queue.recv() => message,
            _ = ping.tick() => Some(Message::Ping(Default::default())),
        };
        let Some(message) = message else { break };
        if !matches!(timeout(PATIENCE, socket.send(message)).await, Ok(Ok(()))) {
            return;
        }
    }
    let _ = timeout(PATIENCE, socket.close()).await;
}

/// The only messages that aren't encrypted yet: both sides say who they are and agree on keys.
async fn shake_hands(socket: &mut Socket, identity: &Identity) -> Result<NoiseSession> {
    let hello = serde_json::to_string(&OutgoingMessage::ClientInit(ClientInit {
        client_id: identity.client_id(),
        version: PROTOCOL_VERSION,
        suite: CIPHER_SUITE_CHACHA,
    }))?;
    socket.send(Message::Text(hello.clone().into())).await?;

    let answer = next_text(socket).await?;
    let server_id = match parse_incoming_json(answer.as_bytes())? {
        IncomingMessage::ServerInit(init) if init.version == PROTOCOL_VERSION => init.server_id,
        IncomingMessage::ServerError(e) => bail!("it refuses: {:?}", e.reason),
        _ => bail!("it speaks another version"),
    };
    let server_key = URL_SAFE_NO_PAD.decode(&server_id)?.try_into();
    let server_key = server_key.ok().context("its ID isn't a key")?;

    let first = next_text(socket).await?;
    let IncomingMessage::NoiseHandshake(first) = parse_incoming_json(first.as_bytes())? else {
        bail!("it doesn't shake hands");
    };
    let first = URL_SAFE_NO_PAD.decode(&first.data)?;
    // Both sides mix in what was said so far, so nobody can have changed it on the way.
    let so_far = [hello.as_bytes(), answer.as_bytes()].concat();
    let (second, noise) =
        complete_responder_handshake(identity, &server_id, server_key, &so_far, &first, true)?;
    let second = serde_json::to_string(&OutgoingMessage::NoiseHandshake(NoiseHandshake {
        data: URL_SAFE_NO_PAD.encode(&second),
    }))?;
    socket.send(Message::Text(second.into())).await?;
    Ok(noise)
}

async fn next_text(socket: &mut Socket) -> Result<String> {
    loop {
        match socket.next().await.context("it has hung up")?? {
            Message::Text(text) if text.len() <= LARGEST_IN_HANDSHAKE => {
                return Ok(text.to_string())
            }
            Message::Ping(_) | Message::Pong(_) => sleep(PIECE).await,
            _ => bail!("that isn't part of a handshake"),
        }
    }
}
