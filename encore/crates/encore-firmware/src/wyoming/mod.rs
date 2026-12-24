//! The Wyoming protocol, which Home Assistant speaks with voice satellites.
//!
//! Home Assistant connects to the speaker. This only translates between it and the core in
//! `voice/`, which has the microphones, the ring, the rules and the limits.
//!
//! Some things are up to Home Assistant's side, `components/wyoming/assist_satellite.py`:
//!
//! - A run can't be replaced while it goes on: the new one wouldn't get any sound. So the last one
//!   is ended first, and gets a moment for that.
//! - It doesn't say when a run has ended without an answer, for example because somebody has changed
//!   its settings. So the wait for the wake word begins anew once a minute, and the core stops waiting
//!   for an answer after a while. Home Assistant could begin the next run itself, but then the button
//!   couldn't start one any more.
//! - There is no way to cancel what was already said, except to hang up. It then comes back within
//!   a few seconds.

pub mod protocol;

use crate::plugin::lock;
use crate::voice::{Assistant, Connection, Format, Line, News, Order};
use anyhow::{bail, Context, Result};
use protocol::{read_event, write_event, WyomingEvent};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::BufReader;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{interval, sleep, timeout};

/// How long Home Assistant gets to end a run.
const ENDING: Duration = Duration::from_millis(400);
/// How often to begin anew to wait for the wake word,
const RENEW: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
/// but if possible not while somebody speaks.
const PAUSE: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 3_000 });
const LATEST: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 120 });
/// Home Assistant asks every few seconds whether the speaker is still there. If that stops, it is
/// gone itself.
const SILENCE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });

pub struct Wyoming;

#[async_trait::async_trait]
impl Assistant for Wyoming {
    async fn greet(&self, stream: TcpStream, name: &str) -> Result<Option<Box<dyn Connection>>> {
        stream.set_nodelay(true)?;
        let (reader, mut writer) = stream.into_split();
        let mut satellite = Satellite {
            name: name.to_string(),
            reader: BufReader::new(reader),
            writer: None,
        };
        while let Some(event) = read_event(&mut satellite.reader).await? {
            if event.event_type == "run-satellite" {
                satellite.writer = Some(writer);
                return Ok(Some(Box::new(satellite)));
            }
            if let Some(answer) = answer(&event, name) {
                write_event(&mut writer, &answer).await?;
            }
        }
        // Home Assistant does this to find out what is here.
        Ok(None)
    }
}

/// What has nothing to do with a conversation.
fn answer(event: &WyomingEvent, name: &str) -> Option<WyomingEvent> {
    match event.event_type.as_str() {
        "ping" => Some(WyomingEvent::new("pong", event.data.clone())),
        "describe" => Some(info(name)),
        _ => None,
    }
}

/// Without any services of its own, Home Assistant uses its pipeline for everything. Its library
/// insists on "attribution" and "installed".
fn info(name: &str) -> WyomingEvent {
    let satellite = json!({
        "name": name,
        "attribution": { "name": "Encore", "url": "https://github.com/ScottNorton/Encore" },
        "installed": true,
        "description": "Harman Kardon Invoke",
        "version": encore_common::VERSION,
        "area": null,
        "has_vad": false,
        "active_wake_words": null,
        "max_active_wake_words": null,
        "supports_trigger": true,
    });
    let info = json!({
        "satellite": satellite,
        "asr": [], "tts": [], "handle": [], "intent": [], "wake": [],
    });
    WyomingEvent::new("info", info)
}

struct Satellite {
    name: String,
    reader: BufReader<OwnedReadHalf>,
    writer: Option<OwnedWriteHalf>,
}

#[async_trait::async_trait]
impl Connection for Satellite {
    async fn run(self: Box<Self>, line: Line) -> Result<()> {
        let Satellite {
            name,
            reader,
            writer,
        } = *self;
        let writer = writer.context("it hasn't said hello")?;
        let (answers, to_send) = mpsc::channel(8);
        let run = Run::default();
        // Each goes on by itself, because half an event is worth nothing.
        tokio::select! {
            end = read(reader, &name, line.news, answers, &run) => end,
            end = write(writer, line.orders, to_send, &run) => end,
        }
    }
}

async fn read(
    mut reader: BufReader<OwnedReadHalf>,
    name: &str,
    news: mpsc::Sender<News>,
    answers: mpsc::Sender<WyomingEvent>,
    run: &Run,
) -> Result<()> {
    let mut timers = HashSet::new();
    let mut has_pinged = false;
    loop {
        // Older ones don't ask.
        let patience = if has_pinged { SILENCE } else { Duration::MAX };
        let event = timeout(patience, read_event(&mut reader)).await;
        let Some(event) = event.context("it says nothing any more")?? else {
            return Ok(());
        };
        has_pinged |= event.event_type == "ping";
        if event.event_type == "pause-satellite" {
            return Ok(());
        }
        if let Some(answer) = answer(&event, name) {
            answers.send(answer).await?;
        } else if let Some(translated) = translate(event, &mut timers)? {
            // From here on, the core says when to wait again.
            if matches!(
                translated,
                News::Woken | News::Reply(_) | News::Ended | News::Failed { .. }
            ) {
                run.waits(false);
            }
            news.send(translated).await?;
        }
    }
}

fn translate(event: WyomingEvent, timers: &mut HashSet<String>) -> Result<Option<News>> {
    let text = |key: &str| event.data.get(key).and_then(Value::as_str);
    let number = |key: &str, usual| event.data.get(key).and_then(Value::as_u64).unwrap_or(usual);
    Ok(Some(match event.event_type.as_str() {
        "detect" => News::Armed,
        "detection" => News::Woken,
        "voice-stopped" | "transcript" => News::Understood,
        "audio-start" => News::Reply(Format::new(
            number("rate", 22_050),
            number("width", 2),
            number("channels", 1),
        )?),
        "audio-chunk" => News::Sound(event.payload),
        "audio-stop" => News::Received { asks: false },
        "run-pipeline" if text("start_stage") == Some("asr") => News::Asks,
        "error" => {
            // Only the code, because the text could repeat what was said.
            let code = text("code").unwrap_or("no code");
            if code == "duplicate_wake_up_detected" {
                return Ok(Some(News::Ended)); // another speaker was faster
            }
            News::Failed {
                no_wake_word: matches!(code, "wake-engine-missing" | "wake-provider-missing"),
                why: code.to_string(),
            }
        }
        "timer-finished" | "timer-cancelled" => {
            let id = text("id").unwrap_or_default().to_string();
            if event.event_type == "timer-cancelled" {
                if !timers.remove(&id) {
                    return Ok(None); // it is one that still runs
                }
                News::Timer(false)
            } else {
                if timers.len() >= 32 {
                    timers.clear();
                }
                timers.insert(id);
                News::Timer(true)
            }
        }
        _ => return Ok(None),
    }))
}

/// What this side knows about the run that goes on over there.
#[derive(Default)]
struct Run {
    /// Since when it waits for the wake word, as far as anybody knows here.
    waits: Mutex<Option<Instant>>,
}

impl Run {
    fn waits(&self, waits: bool) {
        *lock(&self.waits) = waits.then(Instant::now);
    }

    fn waits_since(&self) -> Option<Instant> {
        *lock(&self.waits)
    }
}

async fn write(
    mut writer: OwnedWriteHalf,
    mut orders: mpsc::Receiver<Order>,
    mut answers: mpsc::Receiver<WyomingEvent>,
    run: &Run,
) -> Result<()> {
    let sound = json!({ "rate": 16_000, "width": 2, "channels": 1 });
    let mut has_run = false;
    let mut last_sound = Instant::now();
    let mut look = interval(PAUSE / 2);
    loop {
        let order = tokio::select! {
            Some(answer) = answers.recv() => {
                write_event(&mut writer, &answer).await?;
                continue;
            }
            order = orders.recv() => match order {
                Some(order) => order,
                None => return Ok(()),
            },
            _ = look.tick() => {
                let Some(waited) = run.waits_since().map(|since| since.elapsed()) else {
                    continue;
                };
                let is_quiet = last_sound.elapsed() >= PAUSE;
                if waited < RENEW || !is_quiet && waited < LATEST {
                    continue;
                }
                Order::Arm
            }
        };
        let event = match order {
            Order::Arm | Order::Listen => {
                let arms = matches!(order, Order::Arm);
                run.waits(false);
                if has_run {
                    write_event(&mut writer, &WyomingEvent::new("audio-stop", json!({}))).await?;
                    sleep(ENDING).await;
                }
                has_run = true;
                let start = if arms { "wake" } else { "asr" };
                let start =
                    json!({ "start_stage": start, "end_stage": "tts", "restart_on_end": false });
                write_event(&mut writer, &WyomingEvent::new("run-pipeline", start)).await?;
                run.waits(arms);
                WyomingEvent::new("audio-start", sound.clone())
            }
            Order::Sound(speech) => {
                let Some(bytes) = speech.take() else { continue };
                last_sound = Instant::now();
                WyomingEvent::with_payload("audio-chunk", sound.clone(), bytes)
            }
            Order::StopListening => WyomingEvent::new("audio-stop", json!({})),
            Order::Heard => WyomingEvent::new("played", json!({})),
            Order::Cancel => bail!("somebody has interrupted it"),
        };
        write_event(&mut writer, &event).await?;
    }
}
