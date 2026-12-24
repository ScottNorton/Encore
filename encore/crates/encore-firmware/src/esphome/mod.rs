//! ESPHome's native API, which Home Assistant speaks with its own voice satellites.
//!
//! Home Assistant connects to the speaker, and has to have its key. This only translates between it
//! and the core in `voice/`, which has the microphones, the ring, the rules and the limits.
//!
//! Some things are up to Home Assistant's side, `components/esphome/assist_satellite.py` and
//! `aioesphomeapi/client.py`:
//!
//! - A new run replaces the last one. Older versions then still say that the last one has ended, and
//!   that can come after the answer to the new request. So nothing counts until the new run says that
//!   it has begun.
//! - Ending a run takes effect a little later than asking for one. If both are sent at once, the new
//!   run is the one that ends. So there is a pause between them.
//! - The same goes for telling it that nobody speaks any more. Home Assistant notices by itself when
//!   somebody has finished, so the speaker only says it if it has waited for too long.
//! - Before an announcement, Home Assistant ends the run, and says so first. So the speaker waits for
//!   a moment before it asks for the next one, and doesn't ask while an announcement plays.
//! - After an announcement, the next "it is over" counts for that one. So if it comes instead of an
//!   answer, nothing is said about the answer.
//! - It waits for up to five minutes to hear that an answer or an announcement is over, and does
//!   nothing else until then. So it always gets to know, also if something went wrong.
//! - Versions before 2026.4 say nothing at all if they have no wake word engine. So a run that
//!   doesn't begin counts as one that can't.
//! - Whoever has switched off the voice part of the speaker there can still use the player.
//! - It asks which wake words the speaker knows, and waits for five seconds. An empty answer means
//!   that Home Assistant listens for them.
//! - It keeps track of the conversation itself, so its id isn't needed.

pub mod noise;
mod proto;
mod sound;
#[cfg(test)]
mod tests;

use crate::voice::{
    Assistant, Connection, Host, Line, News, Order, Timers, Which, INTRODUCTION, LOG,
};
use anyhow::{bail, ensure, Context, Result};
use noise::{NoiseReader, NoiseWriter};
use proto::{command, event, kind, timer, Message, PLAYER};
use sound::Piece;
use std::net::IpAddr;
use std::time::Duration;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::{interval, sleep_until, timeout, Instant, MissedTickBehavior};
use tracing::info;

/// What the speaker announces itself as.
pub const ANNOUNCED_AS: &str = "_esphomelib._tcp";
/// Whoever has the key may take this long until it wants to talk. Home Assistant sets up other things
/// first, and that takes longer while it is starting.
const SETUP: Duration = Duration::from_secs(60);
/// How long Home Assistant gets to end a run.
const ENDING: Duration = Duration::from_millis(400);
/// How long to wait before asking for the wake word, because an announcement could follow.
const MOMENT: Duration = Duration::from_millis(300);
/// How often to ask whether Home Assistant is still there, and how long that may go unanswered.
const PING: Duration = Duration::from_secs(30);
const SILENCE: Duration = Duration::from_secs(75);

/// How long Home Assistant may take to begin a run that it has accepted.
const BEGINNING: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });

pub struct Esphome {
    /// The MAC address of the Wi-Fi, such as "aa:bb:cc:dd:ee:ff", once there is one.
    pub mac: fn() -> Option<String>,
}

/// What Home Assistant needs to know to set the speaker up by itself.
pub fn details(name: &str, mac: Option<String>) -> Vec<String> {
    vec![
        format!("friendly_name={name}"),
        format!("mac={}", mac.unwrap_or_default().replace(':', "")),
        format!("version={}", encore_common::VERSION),
        "network=wifi".into(),
        format!("api_encryption={}", noise::PROTOCOL),
    ]
}

/// What the speaker says about itself.
#[derive(Clone)]
struct Me {
    /// The name it has on the network. Home Assistant compares it with the one in the announcement.
    node: String,
    name: String,
    mac: String,
}

impl Me {
    /// Answers whatever has nothing to do with a conversation.
    fn answers(&self, kind: u16) -> Vec<(u16, Vec<u8>)> {
        match kind {
            kind::HELLO => {
                let hello = proto::hello(&self.node, PING.as_secs() as u32);
                vec![(kind::HELLO_ANSWER, hello)]
            }
            kind::PING => vec![(kind::PING_ANSWER, vec![])],
            kind::DEVICE_INFO => {
                let info = proto::device_info(&self.node, &self.mac, &self.name);
                vec![(kind::DEVICE_INFO_ANSWER, info)]
            }
            kind::CAPABILITIES => vec![(kind::CAPABILITIES_ANSWER, proto::capabilities())],
            kind::LIST_ENTITIES => vec![
                (kind::PLAYER_ENTITY, proto::player_entity()),
                (kind::LIST_ENTITIES_DONE, vec![]),
            ],
            kind::WAKE_WORDS => vec![(kind::WAKE_WORDS_ANSWER, vec![])],
            kind::DISCONNECT => vec![(kind::DISCONNECT_ANSWER, vec![])],
            _ => vec![],
        }
    }
}

type Reader = NoiseReader<OwnedReadHalf>;
type Writer = NoiseWriter<OwnedWriteHalf>;

#[async_trait::async_trait]
impl Assistant for Esphome {
    fn patience(&self) -> Duration {
        INTRODUCTION * 2 + SETUP
    }

    async fn greet(&self, stream: TcpStream, host: &Host) -> Result<Option<Box<dyn Connection>>> {
        let key = host.key.as_ref().context("there is no key")?;
        stream.set_nodelay(true)?;
        let home = stream.peer_addr()?.ip().to_canonical();
        let me = Me {
            node: crate::home::host_name(&host.name),
            name: host.name.clone(),
            mac: (self.mac)().context("the Wi-Fi has no address yet")?,
        };
        let (reader, writer) = stream.into_split();
        let accept = noise::accept(reader, writer, key.bytes(), &me.node, &me.mac);
        let accepted = timeout(INTRODUCTION, accept).await;
        let (mut reader, mut writer) = accepted.context("it didn't say who it is in time")??;
        // Somebody could repeat a greeting that they have overheard. Only the first message shows that
        // they really have the key.
        let first = timeout(INTRODUCTION, reader.next()).await;
        let mut next = first.context("it didn't say who it is in time")??;
        while let Some((kind, message)) = next {
            for (kind, answer) in me.answers(kind) {
                writer.send(kind, &answer).await?;
            }
            let has_voice = match kind {
                kind::DISCONNECT => return Ok(None),
                kind::SUBSCRIBE_VOICE => Message::read(&message)?.is(1),
                _ => false,
            };
            // Usually, voice comes first.
            if has_voice || kind == kind::SUBSCRIBE_STATES {
                return Ok(Some(Box::new(Satellite {
                    me,
                    home,
                    reader,
                    writer,
                    has_voice,
                })));
            }
            next = reader.next().await?;
        }
        // Home Assistant does this to find out what is here.
        Ok(None)
    }
}

struct Satellite {
    me: Me,
    home: IpAddr,
    reader: Reader,
    writer: Writer,
    has_voice: bool,
}

#[async_trait::async_trait]
impl Connection for Satellite {
    async fn run(self: Box<Self>, line: Line) -> Result<()> {
        let Satellite {
            me,
            home,
            reader,
            writer,
            has_voice,
        } = *self;
        let (to, messages) = mpsc::channel(8);
        let translator = Translator {
            me,
            home,
            writer,
            news: line.news,
            timers: Timers::default(),
            has_voice,
            which: 0,
            run: Run::default(),
            next: None,
            ended: None,
            reply: None,
            volume: 0,
            before_mute: None,
        };
        // Reading goes on by itself, because half a message is worth nothing.
        tokio::select! {
            end = read(reader, to) => end,
            end = translator.work(messages, line.orders) => end,
        }
    }
}

async fn read(mut reader: Reader, to: mpsc::Sender<(u16, Vec<u8>)>) -> Result<()> {
    while let Some(message) = reader.next().await? {
        to.send(message).await?;
    }
    Ok(())
}

/// What goes on over there since the speaker has last asked for a run.
#[derive(Default)]
struct Run {
    asked: bool,
    wake_word: bool,
    /// If it hasn't begun by then, it can't.
    begins_by: Option<Instant>,
    /// Home Assistant takes sound for it.
    is_open: bool,
    has_begun: bool,
    /// Where its answer is, if that is known before there is one.
    address: Option<String>,
    /// Its answer is on its way, or already here.
    has_answer: bool,
    /// and Home Assistant wants to hear something after that.
    asks: bool,
}

/// An answer or an announcement, until it has been heard.
struct Reply {
    /// The sound, until all of it is here.
    pieces: Option<mpsc::Receiver<Piece>>,
    work: JoinSet<Result<()>>,
    /// Some of it is here already.
    has_begun: bool,
    /// Somebody may answer.
    asks: bool,
    /// Home Assistant waits until it has been heard.
    is_awaited: bool,
}

struct Translator {
    me: Me,
    /// Where Home Assistant is.
    home: IpAddr,
    writer: Writer,
    news: mpsc::Sender<News>,
    timers: Timers,
    /// Home Assistant wants to hear somebody here.
    has_voice: bool,
    /// How many answers and announcements there were.
    which: Which,
    run: Run,
    /// The run to ask for next, whether it begins with the wake word, and when.
    next: Option<(bool, Instant)>,
    /// When the last run was told to end.
    ended: Option<Instant>,
    reply: Option<Reply>,
    volume: u8,
    /// The volume before Home Assistant has muted the speaker.
    before_mute: Option<u8>,
}

/// What has happened to the answer.
enum Arrival {
    Piece(Piece),
    Complete,
    Failed(anyhow::Error),
}

async fn arrival(reply: &mut Option<Reply>) -> Arrival {
    let Some(reply) = reply else {
        return std::future::pending().await;
    };
    let Some(pieces) = &mut reply.pieces else {
        return std::future::pending().await;
    };
    if let Some(piece) = pieces.recv().await {
        return Arrival::Piece(piece);
    }
    match reply.work.join_next().await {
        Some(Ok(Ok(()))) if reply.has_begun => Arrival::Complete,
        Some(Ok(Err(why))) => Arrival::Failed(why),
        _ => Arrival::Failed(anyhow::anyhow!("there was no sound")),
    }
}

impl Translator {
    async fn work(
        mut self,
        mut messages: mpsc::Receiver<(u16, Vec<u8>)>,
        mut orders: mpsc::Receiver<Order>,
    ) -> Result<()> {
        let mut ping = interval(PING);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut last_heard = Instant::now();
        loop {
            let start = self.next.map(|(_, at)| at);
            let begins_by = self.run.begins_by;
            tokio::select! {
                message = messages.recv() => {
                    let Some((kind, message)) = message else {
                        return Ok(());
                    };
                    last_heard = Instant::now();
                    for (kind, answer) in self.me.answers(kind) {
                        self.writer.send(kind, &answer).await?;
                    }
                    if !self.hear(kind, &message).await? {
                        return Ok(());
                    }
                }
                order = orders.recv() => match order {
                    Some(order) => self.carry_out(order).await?,
                    None => return Ok(()),
                },
                arrival = arrival(&mut self.reply) => self.take(arrival).await?,
                () = sleep_until(start.unwrap_or(last_heard)), if start.is_some() => self.start().await?,
                () = sleep_until(begins_by.unwrap_or(last_heard)), if begins_by.is_some() => self.give_up().await?,
                _ = ping.tick() => {
                    ensure!(last_heard.elapsed() < SILENCE, "it says nothing any more");
                    self.writer.send(kind::PING, &[]).await?;
                }
            }
        }
    }

    async fn tell(&self, news: News) -> Result<()> {
        Ok(self.news.send(news).await?)
    }

    // ── What the core wants ──

    async fn carry_out(&mut self, order: Order) -> Result<()> {
        match order {
            // While something plays, the core asks again once it is over.
            Order::Arm if self.reply.is_some() => {}
            Order::Arm if !self.has_voice => {
                let news = News::Failed {
                    no_wake_word: true,
                    why: "voice is switched off there".into(),
                };
                self.tell(news).await?;
            }
            Order::Listen if !self.has_voice => {
                self.tell(News::error("voice is switched off there"))
                    .await?;
            }
            Order::Arm => self.next = Some((true, self.after_ending(Instant::now() + MOMENT))),
            Order::Listen => self.next = Some((false, self.after_ending(Instant::now()))),
            Order::Sound(speech) => {
                let speech = self.run.is_open.then(|| speech.take()).flatten();
                if let Some(bytes) = speech {
                    self.writer.send(kind::AUDIO, &proto::audio(&bytes)).await?;
                }
            }
            Order::StopListening => {
                self.run.is_open = false;
                self.ended = Some(Instant::now());
                self.writer
                    .send(kind::AUDIO, &proto::end_of_audio())
                    .await?;
            }
            Order::Cancel(which) => {
                self.next = None;
                if std::mem::take(&mut self.run).asked {
                    self.ended = Some(Instant::now());
                    self.writer.send(kind::RUN, &proto::abort_run()).await?;
                }
                // If the next answer is on its way already, it isn't meant.
                if which == self.which {
                    self.finish(true).await?;
                    self.tell(News::Ended).await?;
                }
            }
            Order::Heard(which) | Order::Enough(which) if which != self.which => {}
            Order::Heard(_) => self.finish(true).await?,
            Order::Enough(_) => {
                if let Some(reply) = &mut self.reply {
                    reply.work.abort_all();
                    reply.pieces = None;
                }
                self.tell(News::Received { asks: false }).await?;
            }
            Order::Volume(volume) => {
                self.volume = volume;
                // What is on its way since before that is still the old one.
                if volume > 0 && self.before_mute != Some(volume) {
                    self.before_mute = None;
                }
                self.show_player().await?;
            }
        }
        Ok(())
    }

    /// `at`, or later if a run is still about to end.
    fn after_ending(&self, at: Instant) -> Instant {
        self.ended.map_or(at, |ended| at.max(ended + ENDING))
    }

    async fn start(&mut self) -> Result<()> {
        let Some((wake_word, _)) = self.next.take() else {
            return Ok(());
        };
        self.run = Run {
            asked: true,
            wake_word,
            ..Default::default()
        };
        self.writer
            .send(kind::RUN, &proto::start_run(wake_word))
            .await
    }

    /// The run can't begin.
    async fn give_up(&mut self) -> Result<()> {
        let news = match std::mem::take(&mut self.run).wake_word {
            true => News::error("wake-engine-missing"),
            false => News::error("the run doesn't begin"),
        };
        self.tell(news).await
    }

    // ── What Home Assistant says ──

    /// Returns whether it goes on.
    async fn hear(&mut self, kind: u16, message: &[u8]) -> Result<bool> {
        let message = Message::read(message)?;
        match kind {
            kind::DISCONNECT => return Ok(false),
            kind::SUBSCRIBE_STATES => self.show_player().await?,
            kind::SUBSCRIBE_VOICE if message.is(1) != self.has_voice => {
                self.has_voice = message.is(1);
                self.run = Run::default();
                self.next = None;
                self.tell(match self.has_voice {
                    true => News::Ready,
                    false => News::Failed {
                        no_wake_word: true,
                        why: "voice was switched off there".into(),
                    },
                })
                .await?;
            }
            kind::RUN_ANSWER if self.run.asked => {
                if message.is(2) {
                    self.run = Run::default();
                    self.tell(News::error("no run")).await?;
                } else if message.number(1) != 0 {
                    bail!("it wants sound over another connection, which wouldn't be encrypted");
                } else {
                    self.run.is_open = true;
                    if !self.run.has_begun {
                        self.run.begins_by = Some(Instant::now() + BEGINNING);
                    }
                }
            }
            kind::EVENT => self.follow(message).await?,
            kind::TIMER => {
                let id = message.text(2);
                let news = match message.number(1) {
                    timer::FINISHED => Some(self.timers.is_over(id)),
                    timer::CANCELLED => self.timers.is_cancelled(id),
                    _ => None,
                };
                if let Some(news) = news {
                    self.tell(news).await?;
                }
            }
            kind::ANNOUNCE => {
                // Home Assistant has ended the run already.
                self.run = Run::default();
                self.next = None;
                let addresses = [message.text(3), message.text(1)];
                self.fetch(&addresses, message.is(4), true).await?;
            }
            kind::PLAYER_COMMAND if message.bits(1) == PLAYER => self.play(message).await?,
            _ => {}
        }
        Ok(true)
    }

    /// Something has happened in a run.
    async fn follow(&mut self, message: Message<'_>) -> Result<()> {
        let what = message.number(1);
        if what == event::RUN_START && self.run.asked {
            self.run.has_begun = true;
            self.run.begins_by = None;
            self.run.address = Some(message.detail("url").to_string()).filter(|a| !a.is_empty());
        }
        if !self.run.has_begun {
            return Ok(()); // it is about the last one
        }
        match what {
            event::WAKE_WORD_START => self.tell(News::Armed).await?,
            event::WAKE_WORD_END => self.tell(News::Woken).await?,
            event::STT_VAD_END | event::STT_END => self.tell(News::Understood).await?,
            event::INTENT_PROGRESS if message.detail("tts_start_streaming") == "1" => {
                if let Some(address) = self.run.address.take() {
                    self.answer(&address).await?;
                }
            }
            event::INTENT_END if message.detail("continue_conversation") == "1" => {
                self.run.asks = true;
                if let Some(reply) = self.reply.as_mut().filter(|_| self.run.has_answer) {
                    reply.asks = true;
                    self.tell(News::Asks).await?; // maybe all of it is here already
                }
            }
            event::TTS_END if !self.run.has_answer => {
                self.answer(message.detail("url")).await?;
            }
            event::RUN_END => {
                // If there is an answer, it goes on until that has been heard.
                if !std::mem::take(&mut self.run).has_answer {
                    self.tell(News::Ended).await?;
                }
            }
            event::ERROR => match message.detail("code") {
                // Nobody has said the wake word. The end of the run follows.
                "wake-word-timeout" | "wake_word_detection_aborted" | "no_wake_word" => {}
                code => {
                    if self.reply.as_ref().is_some_and(|reply| !reply.has_begun) {
                        self.finish(false).await?;
                    }
                    self.tell(News::error(code)).await?;
                }
            },
            _ => {}
        }
        Ok(())
    }

    async fn play(&mut self, message: Message<'_>) -> Result<()> {
        if message.is(4) {
            let volume = f32::from_bits(message.bits(5)).clamp(0.0, 1.0);
            // Not a number becomes 0.
            self.tell(News::Volume((volume * 100.0).round() as u8))
                .await?;
        }
        if message.is(2) {
            match message.number(3) {
                command::STOP => self.tell(News::Stop).await?,
                command::MUTE if self.volume > 0 => {
                    self.before_mute = Some(self.volume);
                    self.tell(News::Volume(0)).await?;
                }
                command::UNMUTE => {
                    if let Some(volume) = self.before_mute.take() {
                        self.tell(News::Volume(volume)).await?;
                    }
                }
                _ => {}
            }
        }
        if message.is(6) {
            if message.is(8) && message.is(9) {
                self.fetch(&[message.text(7)], false, false).await?;
            } else if LOG.take() {
                info!("Voice: this only plays announcements, music has its own services");
            }
        }
        Ok(())
    }

    // ── Answers and announcements ──

    async fn answer(&mut self, address: &str) -> Result<()> {
        self.run.has_answer = true;
        self.fetch(&[address], self.run.asks, true).await
    }

    async fn fetch(&mut self, addresses: &[&str], asks: bool, is_awaited: bool) -> Result<()> {
        // This comes instead of whatever was there before.
        let was_awaited = self.reply.take().is_some_and(|reply| reply.is_awaited);
        if was_awaited && !is_awaited {
            self.writer
                .send(kind::FINISHED, &proto::finished(true))
                .await?;
        }
        let addresses = addresses.iter().filter(|a| !a.is_empty());
        let addresses: Vec<String> = addresses.map(ToString::to_string).collect();
        let (to, pieces) = mpsc::channel(4);
        let mut work = JoinSet::new();
        work.spawn(sound::fetch(addresses, self.home, to));
        self.reply = Some(Reply {
            pieces: Some(pieces),
            work,
            has_begun: false,
            asks,
            is_awaited,
        });
        self.which += 1;
        self.tell(News::Coming).await?;
        self.show_player().await
    }

    async fn take(&mut self, arrival: Arrival) -> Result<()> {
        let Some(reply) = &mut self.reply else {
            return Ok(());
        };
        match arrival {
            Arrival::Piece(Piece::Format(format)) => {
                reply.has_begun = true;
                self.tell(News::Reply(format)).await
            }
            Arrival::Piece(Piece::Sound(bytes)) => self.tell(News::Sound(bytes)).await,
            Arrival::Complete => {
                reply.pieces = None;
                let asks = reply.asks;
                self.tell(News::Received { asks }).await
            }
            Arrival::Failed(why) => {
                reply.pieces = None;
                // Otherwise, the rest of it is still playing.
                if !reply.has_begun {
                    self.finish(false).await?;
                }
                let news = News::Failed {
                    no_wake_word: false,
                    why: format!("{why:#}"),
                };
                self.tell(news).await
            }
        }
    }

    /// Nothing plays any more. Tells Home Assistant if it waits for that.
    async fn finish(&mut self, success: bool) -> Result<()> {
        let Some(reply) = self.reply.take() else {
            return Ok(());
        };
        if reply.is_awaited {
            self.writer
                .send(kind::FINISHED, &proto::finished(success))
                .await?;
        }
        self.show_player().await
    }

    async fn show_player(&mut self) -> Result<()> {
        let muted = self.volume == 0 && self.before_mute.is_some();
        let state = proto::player_state(self.reply.is_some(), self.volume, muted);
        self.writer.send(kind::PLAYER_STATE, &state).await
    }
}
