//! The voice assistant.
//!
//! ```text
//!  microphones ──► core ──► orders ──► connection ──► Home Assistant
//!       ring  ◄──   │  ◄──── news ◄───     │
//!      mixer  ◄── reply                    └── translates, and nothing else
//!     button  ──► talk: the rules
//! ```
//!
//! Everything that exists only once is in here: the microphones, the ring, the button, the voice in
//! the mixer, and all limits. What a protocol has to do is an [`Assistant`]. It never sees any of
//! that. `docs/voice-assistant.md` says what people get to see.
//!
//! - [`talk`]: the rules of a conversation.
//! - [`ring`]: what people see of it. Speech only leaves the speaker while the ring shows it.
//! - [`reply`]: an answer on its way to the ear.
//! - [`speech`]: whether somebody speaks at all.
//! - [`access`]: who may hear the microphones. Somebody has to confirm that at the speaker.
//! - [`key`]: what an encrypted connection needs.

pub mod access;
mod bell;
pub mod key;
mod reply;
pub mod ring;
mod speech;
mod talk;
#[cfg(test)]
pub mod tests;

use crate::audio::microphone::{Heard, Listening, Microphone, Purpose};
use crate::audio::MIXER_RATE;
use crate::entrance::{is_welcome, Entrance, Guest, Refusals};
use crate::plugin::card::{Card, Field, Kind, Power};
use crate::plugin::quota::Quota;
use crate::plugin::sign::{Announce, Sign};
use crate::plugin::turns::Manners;
use crate::plugin::{lock, Plug, Plugin, Stop};
use crate::tickets::{Ticket, Tickets};
use access::Allowed;
use anyhow::{Context, Result};
use encore_common::config::{parse_client_ip, EncoreConfigFile, VoiceConfig};
use encore_common::service::{tidy, Playing, Prompt};
use key::Key;
pub use reply::Format;
use reply::Reply;
use ring::{Look, Ring};
use speech::LocalVad;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use talk::{Do, Event, State, Talk};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{interval, MissedTickBehavior};
use tracing::{info, warn};

/// What Home Assistant says, whatever protocol it speaks.
#[derive(Debug)]
pub enum News {
    /// It could do now what it couldn't before.
    Ready,
    /// It waits for the wake word now.
    Armed,
    Woken,
    /// It has heard enough.
    Understood,
    /// An answer or an announcement is on its way, instead of whatever else there is. Its sound may take
    /// a while. See [`Which`].
    Coming,
    /// It begins. Its sound follows.
    Reply(Format),
    Sound(Vec<u8>),
    /// That was all of it. If it asks something, somebody may answer right away.
    Received {
        asks: bool,
    },
    /// It wants to hear something after what plays now.
    Asks,
    Ended,
    /// `why` goes to the log, so it mustn't repeat anything that was said.
    Failed {
        no_wake_word: bool,
        why: String,
    },
    /// A timer is over, or somebody has taken care of that. See [`Timers`].
    Timer(bool),
    /// Somebody there wants it to be quiet.
    Stop,
    /// Somebody there has changed the volume.
    Volume(u8),
}

impl News {
    /// Something went wrong, or it was only the wake word of someone else. All protocols pass on the
    /// same codes of Home Assistant's pipeline. The text that comes with them could repeat what was
    /// said, so it stays out of this.
    pub fn error(code: &str) -> News {
        match code {
            // Another speaker was faster.
            "duplicate_wake_up_detected" => News::Ended,
            _ => News::Failed {
                no_wake_word: matches!(code, "wake-engine-missing" | "wake-provider-missing"),
                why: code.to_string(),
            },
        }
    }
}

/// The timers that are over, because Home Assistant also says when others are cancelled.
#[derive(Default)]
pub struct Timers(HashSet<String>);

impl Timers {
    pub fn is_over(&mut self, id: &str) -> News {
        if self.0.len() >= 32 {
            self.0.clear();
        }
        self.0.insert(id.chars().take(64).collect());
        News::Timer(true)
    }

    /// `None` if that one was still running.
    pub fn is_cancelled(&mut self, id: &str) -> Option<News> {
        let id: String = id.chars().take(64).collect();
        self.0.remove(&id).then_some(News::Timer(false))
    }
}

/// How many times [`News::Coming`] was said on this connection. The next answer may already be on its
/// way when an order about the last one arrives.
pub type Which = u32;

/// What Home Assistant should do or know.
#[derive(Debug, Clone)]
pub enum Order {
    /// Wait for the wake word.
    Arm,
    /// Listen right away.
    Listen,
    Sound(Speech),
    /// Nobody has anything more to say.
    StopListening,
    /// Forget about it, and about the answer.
    Cancel(Which),
    /// The answer isn't playing any more.
    Heard(Which),
    /// Nobody listens to the rest of it. Whoever can't stop it has to take it anyway.
    Enough(Which),
    /// Somebody has changed the volume.
    Volume(u8),
}

/// From the microphones, mono with 16 bits at 16 kHz.
#[derive(Debug, Clone)]
pub struct Speech {
    bytes: Vec<u8>,
    open: Arc<AtomicBool>,
}

impl Speech {
    /// `None` if it has waited for so long that nobody listens any more. Take it right before it goes
    /// out: by then, the ring may be dark.
    pub fn take(self) -> Option<Vec<u8>> {
        self.open.load(Ordering::Acquire).then_some(self.bytes)
    }
}

/// The core, as a connection sees it. The connection ends when one side is dropped.
pub struct Line {
    pub news: mpsc::Sender<News>,
    pub orders: mpsc::Receiver<Order>,
}

/// A protocol that Home Assistant speaks with a satellite.
#[async_trait::async_trait]
pub trait Assistant: Send + Sync + 'static {
    /// How long the other side may take to say what it wants.
    fn patience(&self) -> Duration {
        INTRODUCTION
    }

    /// Gets to know someone who has just connected. `None` if they only wanted to look.
    async fn greet(&self, stream: TcpStream, host: &Host) -> Result<Option<Box<dyn Connection>>>;
}

#[async_trait::async_trait]
pub trait Connection: Send {
    /// Translates in both directions until it is over.
    async fn run(self: Box<Self>, line: Line) -> Result<()>;
}

/// Who the other side has connected to.
#[derive(Debug, Clone, PartialEq)]
pub struct Host {
    pub name: String,
    /// The connection has to be encrypted with this. Only a protocol that can't do that gets none.
    pub key: Option<Key>,
}

/// Usually, whoever connects says at once what it wants.
pub const INTRODUCTION: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// How many may do that at once. A silent one mustn't keep Home Assistant out.
const MOST_AT_DOOR: usize = 4;
/// Without an address, anyone at home can come to the door, so one of them mustn't fill it.
const MOST_OF_ANYONE: usize = 2;
const MOST_ANYONES: usize = 8;
/// Tests stay on this computer.
const HERE: Ipv4Addr = if cfg!(test) {
    Ipv4Addr::LOCALHOST
} else {
    Ipv4Addr::UNSPECIFIED
};
/// How often to look after what plays, and after the time.
const TICK: Duration = Duration::from_millis(20);
/// How much sound goes out at once, in bytes: 40 ms.
const PIECE: usize = 16_000 * 2 * 40 / 1000;
/// If an answer stops coming for this long, there is no more. A connection that knows better sends sound
/// with nothing in it.
const BROKEN_OFF: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// Home Assistant decides how much there is to tell.
pub static LOG: Quota = Quota::of("Voice", 60);

pub static CARD: Card = Card {
    id: "voice",
    name: "Voice assistant",
    about: "Talk to Home Assistant with this speaker.",
    has_logo: false,
    has_page: false,
    manners: Manners::Voice,
    never_spoken: false,
    shared_in_group: false,
    power: Power {
        get: |c| c.voice().enabled,
        set: |c, on| c.voice_mut().enabled = on,
        at_once: true,
    },
    fields: &[
        Field {
            key: "protocol",
            name: "Connection",
            hint: "ESPHome is encrypted, and Home Assistant can ask something back and set the volume. Wyoming can do neither.",
            kind: Kind::Choice {
                options: &[(VoiceConfig::ESPHOME, "ESPHome"), (VoiceConfig::WYOMING, "Wyoming")],
                get: |c| if c.voice().is_wyoming() { VoiceConfig::WYOMING } else { VoiceConfig::ESPHOME },
                set: |c, protocol| c.voice_mut().protocol = protocol.into(),
            },
        },
        Field {
            key: "key",
            name: "Key",
            hint: "Home Assistant asks for it. You see it only once, and a new one replaces it.",
            kind: Kind::Key { is_needed: |c| !c.voice().is_wyoming() },
        },
        Field {
            key: "allowed_ip",
            name: "Address of Home Assistant",
            hint: "Such as 192.168.1.10. Only this address can connect, and it hears what is said near this speaker. With ESPHome, it may stay empty, because of the key.",
            kind: Kind::Address {
                get: |c| &c.voice().allowed_ip,
                set: |c, address| c.voice_mut().allowed_ip = address,
            },
        },
        Field {
            key: "confirm",
            name: "Permission to listen",
            hint: "This dashboard has no login, so the speaker wants somebody to confirm the address with its Bluetooth button. A new address needs that again.",
            kind: Kind::Confirm {
                address: |c| parse_client_ip(&c.voice().allowed_ip).filter(|_| c.voice().is_wyoming()),
            },
        },
        Field {
            key: "only_speech",
            name: "Only send speech",
            hint: "While Home Assistant waits for the wake word, it only gets sound when somebody speaks, whatever they say. Switched off, it gets everything all the time.",
            kind: Kind::Switch {
                get: |c| c.voice().only_speech,
                set: |c, on| c.voice_mut().only_speech = on,
            },
        },
        Field {
            key: "ring",
            name: "Ring",
            hint: "What it looks like while you talk. One dim light means that Home Assistant waits for the wake word.",
            kind: Kind::Choice {
                options: &[("stock", "Harman's"), ("classic", "Classic")],
                get: |c| if c.voice().classic_ring { "classic" } else { "stock" },
                set: |c, ring| c.voice_mut().classic_ring = ring == "classic",
            },
        },
    ],
};

/// What the settings file says.
#[derive(Debug, Clone, PartialEq)]
struct Settings {
    name: String,
    config: VoiceConfig,
}

impl Settings {
    fn from(config: &EncoreConfigFile) -> Settings {
        let mut name = config.device.name.clone();
        tidy(&mut name, 63); // more doesn't fit into an announcement
        Settings {
            name,
            config: config.voice().clone(),
        }
    }

    /// Who may connect, and where. This is the only place that decides about it. Everyone at home can
    /// change the settings, so they only count together with what somebody has confirmed.
    fn door(&self, confirmed: Allowed) -> Door {
        let (config, name) = (&self.config, self.name.clone());
        let allowed = parse_client_ip(&config.allowed_ip);
        if config.is_wyoming() {
            // It can't prove who it is in any other way.
            return match allowed {
                None => Door::Closed(
                    "Enter the address of your Home Assistant. Until then, nothing can connect.",
                ),
                Some(_) if allowed != confirmed.address => Door::Closed(
                    "Confirm at the speaker that this address may listen. Until then, nothing can connect.",
                ),
                Some(_) => Door::Open {
                    wyoming: true,
                    port: config.port,
                    allowed,
                    host: Host { name, key: None },
                },
            };
        }
        if confirmed.key.is_none() {
            return Door::Closed(
                "Make a key, and enter it in Home Assistant. Until then, nothing can connect.",
            );
        }
        if allowed.is_none() && !config.allowed_ip.trim().is_empty() {
            return Door::Closed("The address of Home Assistant can't be read. Until it is right or empty, nothing can connect.");
        }
        Door::Open {
            wyoming: false,
            port: config.esphome_port,
            allowed,
            host: Host {
                name,
                key: confirmed.key,
            },
        }
    }
}

#[derive(Debug, PartialEq)]
enum Door {
    /// Nothing is open. This is what helps.
    Closed(&'static str),
    Open {
        wyoming: bool,
        port: u16,
        /// Nobody else may connect.
        allowed: Option<Ipv4Addr>,
        host: Host,
    },
}

/// When somebody has last talked to the assistant.
static LAST_USE: Mutex<Option<Instant>> = Mutex::new(None);

/// Whether someone talked to the assistant on this speaker within the last `time`.
pub fn was_used_within(time: Duration) -> bool {
    lock(&LAST_USE).is_some_and(|at| at.elapsed() < time)
}

/// The button on top of the speaker.
#[derive(Clone)]
pub struct Top {
    to: mpsc::Sender<Event>,
    busy: Arc<AtomicBool>,
}

impl Top {
    pub fn new() -> (Top, Touches) {
        let (to, from) = mpsc::channel(4);
        let busy = Arc::<AtomicBool>::default();
        (
            Top {
                to,
                busy: busy.clone(),
            },
            Touches { from, busy },
        )
    }

    /// It was touched. Returns whether that was meant for the assistant, because it was busy.
    pub fn tap(&self) -> bool {
        self.busy.load(Ordering::Acquire) && self.to.try_send(Event::Tap).is_ok()
    }

    /// It was held.
    pub fn press(&self) {
        let _ = self.to.try_send(Event::Press);
    }
}

pub struct Touches {
    from: mpsc::Receiver<Event>,
    busy: Arc<AtomicBool>,
}

/// What only the assistant gets, besides its plug.
pub struct Parts {
    pub microphone: Microphone,
    /// Whether they were switched off with the button.
    pub muted: Arc<AtomicBool>,
    pub ring: Ring,
    pub touches: Touches,
    pub esphome: Way,
    pub wyoming: Way,
    pub allowed: watch::Receiver<Allowed>,
}

/// One way to talk to Home Assistant. Only one is open at a time.
pub struct Way {
    pub assistant: Arc<dyn Assistant>,
    pub announce: Announce,
}

pub struct Voice {
    plug: Plug,
    settings: watch::Receiver<Settings>,
    parts: Parts,
}

impl Voice {
    pub fn new(plug: Plug, file: &crate::plugin::settings::SettingsFile, parts: Parts) -> Voice {
        plug.sound.set_voice(true);
        Voice {
            plug,
            settings: file.follow(Settings::from),
            parts,
        }
    }
}

enum End {
    Stopped,
    /// The door isn't the right one any more.
    Moved,
}

#[async_trait::async_trait]
impl Plugin for Voice {
    fn card(&self) -> &'static Card {
        &CARD
    }

    async fn run(&mut self, stop: &mut Stop) -> Result<()> {
        let refusals = Refusals::new("Voice");
        loop {
            let settings = self.settings.borrow_and_update().clone();
            let door = settings.door(self.parts.allowed.borrow_and_update().clone());
            let (wyoming, port, allowed, name) = match &door {
                Door::Open {
                    wyoming,
                    port,
                    allowed,
                    host,
                } => (*wyoming, *port, *allowed, host.name.clone()),
                Door::Closed(what_helps) => {
                    self.show(Prompt::new("One more step", what_helps, &[]));
                    tokio::select! {
                        () = stop.wait() => return Ok(()),
                        _ = self.settings.changed() => {}
                        Ok(()) = self.parts.allowed.changed() => {}
                        () = ignore(&mut self.parts.touches) => {}
                    }
                    continue;
                }
            };
            let way = if wyoming {
                &self.parts.wyoming
            } else {
                &self.parts.esphome
            };
            let listener = listen(port)?;
            let port = listener.local_addr()?.port();
            let tickets = match allowed {
                Some(_) => Tickets::new(MOST_AT_DOOR, MOST_AT_DOOR),
                None => Tickets::new(MOST_OF_ANYONE, MOST_ANYONES),
            };
            let mut entrance = Entrance::new(listener, is_welcome, tickets, refusals.clone());
            match allowed {
                Some(allowed) => {
                    entrance = entrance.only(IpAddr::V4(allowed));
                    info!("Voice: port {port} is open to {allowed}");
                }
                None => info!("Voice: port {port} is open to whoever has the key"),
            }
            let _sign = Sign::put_up(&way.announce, &name, port);
            let assistant = way.assistant.clone();
            let core = Core::new(self, settings, door, assistant);
            let end = core.serve(entrance, refusals.clone(), stop).await?;
            info!("Voice: port {port} is closed");
            if let End::Stopped = end {
                return Ok(());
            }
        }
    }

    async fn rest(&mut self, stop: &mut Stop) {
        tokio::select! {
            () = stop.wait() => {}
            () = ignore(&mut self.parts.touches) => {}
        }
    }
}

/// While there is nobody to talk to, the button on top does nothing.
async fn ignore(touches: &mut Touches) {
    while touches.from.recv().await.is_some() {}
    std::future::pending().await
}

fn listen(port: u16) -> Result<TcpListener> {
    let socket = TcpSocket::new_v4()?;
    socket.set_reuseaddr(true)?; // or a restart would have to wait for old connections
    socket
        .bind((HERE, port).into())
        .context("the port is taken")?;
    Ok(socket.listen(MOST_AT_DOOR as u32)?)
}

impl Voice {
    fn show(&self, prompt: Prompt) {
        self.plug.show.playing(Playing {
            prompt,
            ..Default::default()
        });
    }
}

/// Home Assistant, once it has said what it wants. It is gone as soon as this is dropped.
struct Call {
    news: mpsc::Receiver<News>,
    orders: mpsc::Sender<Order>,
    task: AbortHandle,
    _ticket: Ticket,
}

impl Drop for Call {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What the ring, the mixer and the button were told last.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Told {
    look: Look,
    quiet: bool,
}

/// Works for as long as the port is open.
struct Core<'a> {
    me: &'a mut Voice,
    settings: Settings,
    door: Door,
    assistant: Arc<dyn Assistant>,
    opened: Instant,
    talk: Talk,
    call: Option<Call>,
    /// The microphones are on for as long as this is there.
    listening: Option<Listening>,
    speech: LocalVad,
    /// Sound that is about to go out,
    piece: Vec<u8>,
    /// and whether it still may. What goes out next gets a new one of these.
    open: Option<Arc<AtomicBool>>,
    reply: Option<Reply>,
    which: Which,
    /// When the last sound of it came.
    last_sound: Instant,
    told: Option<Told>,
    prompt: String,
}

impl Core<'_> {
    fn new(
        me: &mut Voice,
        settings: Settings,
        door: Door,
        assistant: Arc<dyn Assistant>,
    ) -> Core<'_> {
        Core {
            me,
            settings,
            door,
            assistant,
            opened: Instant::now(),
            talk: Talk::default(),
            call: None,
            listening: None,
            speech: LocalVad::new(),
            piece: Vec::with_capacity(PIECE * 2),
            open: None,
            reply: None,
            which: 0,
            last_sound: Instant::now(),
            told: None,
            prompt: String::new(),
        }
    }

    async fn serve(
        mut self,
        mut entrance: Entrance,
        refusals: Refusals,
        stop: &mut Stop,
    ) -> Result<End> {
        type Greeted = Option<(Box<dyn Connection>, Ticket, IpAddr)>;
        let mut hall: JoinSet<Greeted> = JoinSet::new();
        let host = match &self.door {
            Door::Open { host, .. } => host.clone(),
            Door::Closed(_) => return Ok(End::Moved),
        };
        let mut tick = interval(TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            self.settle();
            tokio::select! {
                () = stop.wait() => return Ok(End::Stopped),
                Ok(()) = self.me.settings.changed() => {
                    self.settings = self.me.settings.borrow_and_update().clone();
                    if self.has_moved() {
                        return Ok(End::Moved);
                    }
                }
                Ok(()) = self.me.parts.allowed.changed() => if self.has_moved() {
                    return Ok(End::Moved); // whoever isn't allowed any more has to go
                },
                Ok(()) = self.me.plug.volume.level.changed() => self.tell_volume(),
                Ok(()) = self.me.plug.following.changed() => {}
                // Another speaker decides what plays here, so nobody new comes in.
                guest = entrance.next(), if !*self.me.plug.following.borrow() => {
                    let (assistant, host) = (self.assistant.clone(), host.clone());
                    let refusals = refusals.clone();
                    hall.spawn(async move {
                        let Guest { stream, address, ticket } = guest;
                        let greeting = assistant.greet(stream, &host);
                        let greeted = refusals.meet(address, assistant.patience(), greeting).await??;
                        Some((greeted, ticket, address))
                    });
                }
                Some(greeted) = hall.join_next() => {
                    if let Ok(Some((connection, ticket, address))) = greeted {
                        refusals.forget(address);
                        self.answer(connection, ticket);
                    }
                }
                news = next_news(&mut self.call) => self.take_note(news),
                heard = next_sound(&mut self.listening) => match heard {
                    Some(heard) => self.hear(heard),
                    None => self.listening = None,
                },
                Some(touch) = self.me.parts.touches.from.recv() => {
                    if touch == Event::Press {
                        info!("Voice: somebody holds the button");
                    }
                    self.happens(touch);
                }
                _ = tick.tick(), if self.talk.state() != State::Away => self.look(),
            }
        }
    }

    /// Whether the door that is open isn't the right one any more.
    fn has_moved(&mut self) -> bool {
        let allowed = self.me.parts.allowed.borrow_and_update().clone();
        self.settings.door(allowed) != self.door
    }

    fn tell_volume(&mut self) {
        let level = *self.me.plug.volume.level.borrow_and_update();
        self.tell(Order::Volume(level));
    }

    /// Home Assistant is ready. If it was here before, it has come back, and maybe couldn't say
    /// goodbye.
    fn answer(&mut self, connection: Box<dyn Connection>, ticket: Ticket) {
        self.hang_up();
        let (to_core, news) = mpsc::channel(32);
        let (orders, from_core) = mpsc::channel(64);
        let line = Line {
            news: to_core,
            orders: from_core,
        };
        let work = async move {
            if let Err(why) = connection.run(line).await {
                if LOG.take() {
                    let mut why = format!("{why:#}");
                    tidy(&mut why, 200);
                    info!("Voice: the connection has ended: {why}");
                }
            }
        };
        self.call = Some(Call {
            news,
            orders,
            task: tokio::spawn(work).abort_handle(),
            _ticket: ticket,
        });
        self.which = 0;
        if LOG.take() {
            info!("Voice: Home Assistant is connected");
        }
        self.tell_volume();
        self.happens(Event::Connected);
    }

    fn hang_up(&mut self) {
        if self.call.take().is_some() {
            if LOG.take() {
                info!("Voice: Home Assistant is gone");
            }
            self.happens(Event::Gone);
        }
    }

    fn take_note(&mut self, news: Option<News>) {
        let event = match news {
            None => return self.hang_up(),
            Some(News::Sound(bytes)) => {
                self.last_sound = Instant::now();
                if let Some(reply) = &mut self.reply {
                    reply.add(&bytes);
                }
                return;
            }
            Some(News::Reply(format)) => {
                self.last_sound = Instant::now();
                self.happens(Event::Reply);
                if self.talk.state() == State::Speaking {
                    self.reply = Some(Reply::new(format));
                }
                return;
            }
            Some(News::Received { asks }) => {
                if let Some(reply) = &mut self.reply {
                    reply.complete();
                }
                Event::Received { asks }
            }
            Some(News::Failed { no_wake_word, why }) => {
                if LOG.take() {
                    let mut why = why;
                    tidy(&mut why, 100);
                    warn!("Voice: Home Assistant has a problem: {why}");
                }
                if let Some(reply) = &mut self.reply {
                    reply.complete();
                }
                Event::Failed { no_wake_word }
            }
            Some(News::Armed) => Event::Armed,
            Some(News::Woken) => Event::Woken,
            Some(News::Understood) => Event::Understood,
            Some(News::Asks) => Event::Asks,
            Some(News::Coming) => {
                self.which += 1;
                Event::Coming
            }
            Some(News::Ready) => Event::Ready,
            Some(News::Stop) => Event::Tap,
            Some(News::Volume(level)) => return self.me.plug.volume.set(level),
            Some(News::Ended) => Event::Ended,
            Some(News::Timer(over)) => Event::Timer(over),
        };
        self.happens(event);
    }

    fn happens(&mut self, event: Event) {
        let steps = self.talk.on(event, self.opened.elapsed());
        self.carry_out(steps);
    }

    fn carry_out(&mut self, steps: Vec<Do>) {
        for step in steps {
            match step {
                Do::Arm => self.tell(Order::Arm),
                Do::Listen => self.tell(Order::Listen),
                Do::StopListening => self.tell(Order::StopListening),
                Do::Cancel => self.tell(Order::Cancel(self.which)),
                Do::TellHeard => self.tell(Order::Heard(self.which)),
                Do::Enough => self.tell(Order::Enough(self.which)),
                Do::Silence => {
                    self.reply = None;
                    self.me.plug.sound.clear();
                }
                Do::HangUp => self.hang_up(),
            }
        }
    }

    fn tell(&mut self, order: Order) {
        let full = |call: &Call| call.orders.try_send(order).is_err();
        if self.call.as_ref().is_some_and(full) {
            self.hang_up(); // it has stopped reading
        }
    }

    /// Every 20 ms.
    fn look(&mut self) {
        let steps = self.talk.look(self.opened.elapsed());
        self.carry_out(steps);
        let answers = matches!(self.talk.state(), State::Speaking | State::Dismissed);
        if answers && self.last_sound.elapsed() > BROKEN_OFF {
            self.last_sound = Instant::now();
            self.take_note(Some(News::Received { asks: false }));
        }
        let sound = &self.me.plug.sound;
        match self.talk.state() {
            State::Speaking => {
                let Some(reply) = &mut self.reply else { return };
                if let Some(level) = reply.play(sound) {
                    self.me.parts.ring.set_level(level);
                }
                if reply.is_over(sound) {
                    let heard = reply.had_sound();
                    self.happens(Event::Played { heard });
                }
            }
            State::Ringing if sound.available() < MIXER_RATE as usize / 10 => {
                sound.push(&bell::generate_timer_chime_cycle());
            }
            _ => {}
        }
    }

    /// The only way out for what the microphones hear.
    fn hear(&mut self, Heard { far, .. }: Heard) {
        if !self.talk.is_open() || !self.me.parts.ring.is_lit() {
            return self.close();
        }
        let open = self
            .open
            .get_or_insert_with(|| Arc::new(AtomicBool::new(true)));
        let open = open.clone();
        let waits = self.talk.state() == State::Armed;
        let pieces = if waits && self.settings.config.only_speech {
            self.speech.process(far)
        } else {
            self.speech.open(far)
        };
        for sample in pieces.iter().flat_map(|piece| piece.iter()) {
            self.piece.extend(sample.to_le_bytes());
        }
        if self.piece.len() >= PIECE {
            let piece = std::mem::replace(&mut self.piece, Vec::with_capacity(PIECE * 2));
            if let Some(call) = &self.call {
                // If it can't keep up, some is missing. The connection sees to it if it is stuck.
                let speech = Speech { bytes: piece, open };
                let _ = call.orders.try_send(Order::Sound(speech));
            }
        }
    }

    /// Whatever hasn't gone out yet stays here for good.
    fn close(&mut self) {
        if let Some(open) = self.open.take() {
            open.store(false, Ordering::Release);
            self.piece.clear();
            self.speech.reset();
        }
    }

    /// Brings everything else in line with how far the conversation is.
    fn settle(&mut self) {
        let muted = self.me.parts.muted.load(Ordering::Acquire);
        if muted != self.talk.is_muted() {
            self.happens(Event::Muted(muted));
        }
        if !self.talk.is_open() {
            self.close();
        }
        if self.talk.needs_microphone() != self.listening.is_some() {
            self.listening = match self.listening.take() {
                Some(_) => None,
                None => Some(self.me.parts.microphone.listen(Purpose::Voice)),
            };
        }
        // Announcements don't count: nobody has said anything.
        if matches!(self.talk.state(), State::Listening | State::Thinking) {
            *lock(&LAST_USE) = Some(Instant::now());
        }
        let told = Told {
            look: Look {
                light: self.talk.light(),
                classic: self.settings.config.classic_ring,
            },
            quiet: self.talk.wants_quiet(),
        };
        if self.told != Some(told) {
            self.told = Some(told);
            self.me.parts.ring.show(told.look);
            // This also has music wait that mustn't be mixed with anything.
            self.me.plug.sound.set_active(told.quiet);
            self.me.plug.sound.set_duck_requested(told.quiet);
            self.me
                .parts
                .touches
                .busy
                .store(told.quiet, Ordering::Release);
        }
        let prompt = self.prompt();
        if prompt.title != self.prompt {
            self.prompt = prompt.title.clone();
            self.me.show(prompt);
        }
    }

    /// What the dashboards say. How a conversation goes is nobody's business there.
    fn prompt(&self) -> Prompt {
        let (title, text) = match (self.talk.is_connected(), self.talk.is_muted()) {
            (false, _) => (
                "Waiting for Home Assistant",
                "Add this speaker there, under Devices & services. It may show up by itself.",
            ),
            (true, true) => (
                "The microphones are off",
                "The button on the back switches them on again.",
            ),
            (true, false) if self.talk.has_wake_word() => (
                "Ready for the wake word",
                "Or hold the button on top of the speaker, and talk.",
            ),
            (true, false) => (
                "Ready",
                "Hold the button on top of the speaker, and talk. Home Assistant has no wake word set up.",
            ),
        };
        Prompt::new(title, text, &[])
    }
}

impl Drop for Core<'_> {
    /// Also after an error, or if it is stopped halfway.
    fn drop(&mut self) {
        self.close();
        self.me.parts.ring.show(Look::default());
        self.me.parts.touches.busy.store(false, Ordering::Release);
        self.me.plug.sound.set_duck_requested(false);
        self.me.plug.sound.clear();
        self.me.plug.sound.set_active(false);
    }
}

async fn next_news(call: &mut Option<Call>) -> Option<News> {
    match call {
        Some(call) => call.news.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_sound(listening: &mut Option<Listening>) -> Option<Heard> {
    match listening {
        Some(listening) => listening.next().await,
        None => std::future::pending().await,
    }
}
