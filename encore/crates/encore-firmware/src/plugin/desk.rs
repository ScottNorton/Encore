//! Where all services come together.
//!
//! The desk knows every service, what it is doing and whose turn it is. It tells the dashboards and
//! the group about that, and passes every order on to the right service.

use super::card::Card;
use super::quota::Quota;
use super::settings::SettingsFile;
use super::turns::{Manners, Step, Turns, CHIME};
use super::{lock, Cover, Plug, Show, Volume};
use crate::audio::mixer::MixerSlot;
use crate::group::GroupCmd;
use crate::subsystem::{Subsystem, SubsystemContext};
use anyhow::Result;
use encore_common::config::EncoreConfigFile;
use encore_common::protocol::ServerMsg;
use encore_common::service::{Change, Order, Playing, Service};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::{interval, MissedTickBehavior};
use tracing::{info, warn};

/// How often to look at whose turn it is.
const TICK: Duration = Duration::from_millis(100);
/// The dashboards move the time on by themselves. Only a bigger difference is a jump.
const DRIFT_MS: u32 = 1500;
/// What Home Assistant asks for within this time after someone has spoken may be what they said.
const MAYBE_SPOKEN: Duration = Duration::from_secs(10);
/// How far apart the same command of Home Assistant may arrive by different ways.
const ECHO: Duration = Duration::from_secs(2);

/// Why a setting wasn't changed, in words for people.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    Unknown,
    NotSaved,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Refused::Unknown => "This speaker doesn't know that setting",
            Refused::NotSaved => "The speaker couldn't save that. The log may say why",
        })
    }
}

/// Who wants something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asker {
    /// Someone at a speaker or at a dashboard.
    Person,
    /// Home Assistant, which also passes on what someone said to the assistant.
    HomeAssistant,
}

pub struct Desk {
    file: Arc<SettingsFile>,
    dashboards: broadcast::Sender<String>,
    group: mpsc::Sender<GroupCmd>,
    /// `true` while another speaker of the group decides what plays.
    following: watch::Receiver<bool>,
    volume: Volume,
    /// Whether someone has talked to the assistant on this speaker within this time.
    spoken: fn(Duration) -> bool,
    opened: Instant,
    now: Mutex<Now>,
}

#[derive(Default)]
struct Now {
    seats: Vec<Seat>,
    turns: Turns,
    /// What the dashboards were told last.
    services: Vec<Service>,
    on_stage: usize,
    /// When someone has last talked to the assistant on a speaker that follows this one.
    spoken_elsewhere: Option<Instant>,
    /// When Home Assistant last asked for something, and by way of which follower, if any.
    heard: HashMap<&'static str, (Option<String>, Instant)>,
}

struct Seat {
    card: &'static Card,
    sound: Arc<MixerSlot>,
    orders: mpsc::Sender<Order>,
    version: String,
    /// Whether it runs right now, whatever its switch says about the next start.
    runs: bool,
    playing: Playing,
    /// When `playing` was reported.
    since: Instant,
    /// Since when it has played without a break, by the clock of [`Desk::look`].
    plays_since: Option<Duration>,
    /// Whether the group counts it among what plays here.
    in_group: bool,
    /// The picture that it holds itself, and how many there have been.
    cover: Option<Arc<Cover>>,
    covers: u32,
}

impl Seat {
    /// What it is doing at this moment.
    fn playing(&self) -> Playing {
        let mut playing = self.playing.clone();
        // Where nobody knows how long it is, the dashboard doesn't show a time either.
        let end = playing.track.as_ref().map_or(0, |t| t.duration_ms);
        if playing.is_playing && end > 0 {
            let passed = self.since.elapsed().as_millis() as u32;
            playing.position_ms = playing.position_ms.saturating_add(passed).min(end);
        }
        playing
    }

    fn message(&self) -> ServerMsg {
        ServerMsg::Playing {
            service: self.card.id.into(),
            playing: Box::new(self.playing()),
        }
    }

    fn is_music(&self) -> bool {
        self.card.manners != Manners::Voice
    }

    fn give(&self, order: Order) {
        if !self.runs || !self.is_music() {
            return; // or it would find this when it is switched on again
        }
        if self.orders.try_send(order).is_err() {
            warn!("{}: too busy for {order:?}", self.card.name);
        }
    }
}

impl Now {
    fn find(&self, id: &str) -> Option<usize> {
        self.seats.iter().position(|s| s.card.id == id)
    }

    /// The service that the button belongs to: whatever plays, or played last.
    fn in_front(&self) -> usize {
        let runs = |i: &usize| self.seats[*i].runs && self.seats[*i].is_music();
        let last = self.turns.in_front().filter(runs);
        last.or_else(|| (0..self.seats.len()).find(runs))
            .unwrap_or(0)
    }

    /// The service that the dashboards show. If nothing is heard from the one in front, that is
    /// whatever plays, even if it may only be a phone's notification.
    fn on_stage(&self) -> usize {
        let front = self.in_front();
        let busy = self.busy();
        if busy.contains(&front) {
            return front;
        }
        busy.into_iter()
            .find(|i| self.seats[*i].runs && !self.turns.is_leaving(*i))
            .unwrap_or(front)
    }

    /// Everything that plays, or will again as soon as the assistant is done.
    fn busy(&self) -> Vec<usize> {
        // What was true at the last look may already be over.
        let is_busy = |i: &usize| self.seats[*i].playing.is_playing || self.turns.will_resume(*i);
        (0..self.seats.len()).filter(is_busy).collect()
    }

    /// Who should start when someone presses play without saying what.
    fn next_up(&self) -> usize {
        let can_play = |i: &usize| self.seats.get(*i).is_some_and(|s| s.playing.can.play);
        let front = self.in_front();
        let mut all = std::iter::once(front).chain(0..self.seats.len());
        all.find(can_play).unwrap_or(front)
    }
}

impl Desk {
    pub fn open(
        file: Arc<SettingsFile>,
        dashboards: broadcast::Sender<String>,
        group: mpsc::Sender<GroupCmd>,
        following: watch::Receiver<bool>,
        volume: Volume,
        spoken: fn(Duration) -> bool,
    ) -> Arc<Desk> {
        let desk = Arc::new(Desk {
            file: file.clone(),
            dashboards,
            group,
            following,
            volume,
            spoken,
            opened: Instant::now(),
            now: Mutex::default(),
        });
        let to = Arc::downgrade(&desk);
        file.on_change(move |config| {
            if let Some(desk) = to.upgrade() {
                desk.update(&mut desk.now(), config);
            }
        });
        desk
    }

    fn now(&self) -> MutexGuard<'_, Now> {
        lock(&self.now)
    }

    fn tell(&self, message: &ServerMsg) {
        if let Ok(json) = serde_json::to_string(message) {
            let _ = self.dashboards.send(json); // nobody may be watching
        }
    }

    /// Adds a service. The dashboard shows them in this order.
    pub fn join(self: &Arc<Self>, card: &'static Card, sound: Arc<MixerSlot>) -> Plug {
        let config = self.file.read();
        let power = self.file.follow(card.power.get);
        let is_on = *power.borrow();
        let (tx, orders) = mpsc::channel(8);
        sound.set_exclusive(card.manners == Manners::NeverMixed);
        let mut now = self.now();
        now.seats.push(Seat {
            card,
            sound: sound.clone(),
            orders: tx,
            version: String::new(),
            runs: is_on,
            playing: if is_on { card.starting() } else { card.off() },
            since: Instant::now(),
            plays_since: None,
            in_group: false,
            cover: None,
            covers: 0,
        });
        now.turns.join(card.manners);
        self.update(&mut now, &config);
        Plug {
            sound,
            orders,
            volume: self.volume.clone(),
            following: self.following.clone(),
            power,
            show: Show {
                desk: self.clone(),
                seat: now.seats.len() - 1,
            },
        }
    }

    /// Brings the list of services in line with the settings.
    fn update(&self, now: &mut Now, config: &EncoreConfigFile) {
        let describe = |seat: &mut Seat| {
            let mut service = seat.card.describe(config);
            if seat.card.power.at_once {
                seat.runs = service.on;
            }
            service.needs_restart = seat.runs != service.on;
            service.version = seat.version.clone();
            service
        };
        let services: Vec<_> = now.seats.iter_mut().map(describe).collect();

        if services == now.services {
            return;
        }
        now.services = services;
        self.tell(&ServerMsg::Services(now.services.clone()));
        for i in 0..now.seats.len() {
            let card = now.seats[i].card;
            if !now.seats[i].runs {
                let on = now.services[i].on;
                let instead = if on { card.after_restart() } else { card.off() };
                self.take_note(now, i, instead);
            }
        }

        self.check_front(now);
    }

    /// Tells the dashboards when they should show another service.
    fn check_front(&self, now: &mut Now) {
        let front = now.on_stage();
        if std::mem::replace(&mut now.on_stage, front) != front {
            self.tell(&ServerMsg::InFront(now.seats[front].card.id.into()));
        }
    }

    pub(super) fn show(&self, i: usize, mut playing: Playing) {
        if let Some(track) = &mut playing.track {
            track.tidy();
        }
        let mut now = self.now();
        // It may take a few seconds to end, but whoever has switched it off is done with it.
        if now.seats[i].runs {
            self.take_note(&mut now, i, playing);
        }
    }

    fn take_note(&self, now: &mut Now, i: usize, playing: Playing) {
        let seat = &mut now.seats[i];
        let mut expected = seat.playing();
        if expected.position_ms.abs_diff(playing.position_ms) < DRIFT_MS {
            expected.position_ms = playing.position_ms;
        }
        let is_news = expected != playing;
        seat.playing = playing;
        seat.since = Instant::now();
        if is_news {
            self.tell(&seat.message());
        }
    }

    /// Tells the group what plays here. Whoever had to make way doesn't, even if it takes a while
    /// to stop.
    fn tell_group(&self, now: &mut Now, at: Duration) {
        let Now { seats, turns, .. } = now;
        for (i, seat) in seats.iter_mut().enumerate() {
            seat.plays_since = (seat.playing.is_playing).then(|| seat.plays_since.unwrap_or(at));
            // Whatever starts here ends the music on the other speakers. A phone's notification
            // isn't worth that.
            let wait = if seat.playing.may_be_brief {
                CHIME
            } else {
                Duration::ZERO
            };
            let plays = seat.plays_since.is_some_and(|since| at >= since + wait);
            // What counts goes on to count, even if the phone's player stops and a game goes on.
            let plays = plays || seat.in_group && seat.playing.is_playing;
            let plays = plays && !turns.is_leaving(i);
            if plays == seat.in_group {
                continue;
            }
            let source = seat.card.id.to_string();
            let sent = self
                .group
                .try_send(match (seat.card.shared_in_group, plays) {
                    (true, true) => GroupCmd::LocalAudioStarted { source },
                    (true, false) => GroupCmd::LocalAudioStopped { source },
                    (false, _) => GroupCmd::PlaysAlone(plays),
                });
            if sent.is_ok() {
                seat.in_group = plays; // or it is told again the next time
            }
        }
    }

    /// Keeps a picture in place of the last one, and returns its address.
    pub(super) fn keep_cover(&self, i: usize, cover: Option<Cover>) -> String {
        let seat = &mut self.now().seats[i];
        seat.covers = seat.covers.wrapping_add(1);
        seat.cover = cover.map(Arc::new);
        let address = || Service::cover(seat.card.id, seat.covers);
        seat.cover.as_ref().map(|_| address()).unwrap_or_default()
    }

    /// The picture that a service holds itself.
    pub fn cover(&self, id: &str) -> Option<Arc<Cover>> {
        let now = self.now();
        now.seats[now.find(id)?].cover.clone()
    }

    pub(super) fn show_version(&self, i: usize, version: &str) {
        let mut now = self.now();
        now.seats[i].version = version.into();
        now.services[i].version = version.into();
        self.tell(&ServerMsg::Services(now.services.clone()));
    }

    /// Everything a dashboard needs to know when it connects.
    pub fn greeting(&self) -> Vec<String> {
        let now = self.now();
        let level = *self.volume.level.borrow();
        let mut all = vec![
            ServerMsg::Services(now.services.clone()),
            ServerMsg::VolumeChanged { level },
        ];
        all.extend(now.seats.iter().map(Seat::message));
        let front = now.seats.get(now.on_stage);
        all.extend(front.map(|seat| ServerMsg::InFront(seat.card.id.into())));
        let all = all.iter().map(serde_json::to_string);
        all.filter_map(Result::ok).collect()
    }

    /// Changes a setting of a service and saves it.
    pub fn change(&self, id: &str, change: Change) -> Result<(), Refused> {
        let card = self.now().seats.iter().map(|s| s.card).find(|c| c.id == id);
        let carry_out = card.and_then(|card| card.accept(change));
        let carry_out = carry_out.ok_or(Refused::Unknown)?;
        self.file.change(carry_out).map_err(|e| {
            warn!("{id}: a setting couldn't be saved: {e:#}");
            Refused::NotSaved
        })
    }

    /// Passes an order on, to one service or to the one in front.
    pub fn order(&self, service: Option<&str>, order: Order, from: Asker) {
        if !self.is_echo(order, from, None) {
            self.carry_out(service, order, from);
        }
    }

    /// Home Assistant tells every speaker that is connected to it, and those that follow pass it on.
    /// Returns whether this is something that has already come by another way.
    fn is_echo(&self, order: Order, from: Asker, by_way_of: Option<&str>) -> bool {
        let Some(word) = leader_word(order).filter(|_| from == Asker::HomeAssistant) else {
            return false;
        };
        let (way, heard) = (by_way_of.map(String::from), &mut self.now().heard);
        let last = heard.get(word);
        if last.is_some_and(|(before, at)| *before != way && at.elapsed() < ECHO) {
            return true;
        }
        heard.insert(word, (way, Instant::now()));
        false
    }

    fn carry_out(&self, service: Option<&str>, order: Order, from: Asker) {
        if self.ask_leader(leader_word(order), from) {
            return;
        }
        let mut now = self.now();
        let to = match service {
            Some(id) => now.find(id),
            None if order == Order::Play => Some(now.next_up()),
            None => Some(now.in_front()),
        };
        let Some(to) = to.filter(|to| *to < now.seats.len()) else {
            warn!("There is no such service for {order:?}");
            return;
        };
        if order == Order::Pause && to == now.in_front() {
            // The others too, or a phone that has just lost its turn would be heard again.
            for i in now.busy().into_iter().filter(|i| *i != to) {
                self.give(&mut now, i, order, from);
            }
        }
        self.give(&mut now, to, order, from);
    }

    /// The button on the speaker: stops everything that plays, or else goes on with what played
    /// last.
    pub fn press(&self) {
        let from = Asker::Person;
        if self.ask_leader(Some(PRESS), from) {
            return;
        }
        let mut now = self.now();
        // Whoever has just been stopped doesn't count, even if it takes a moment to obey. So the
        // next press starts it again.
        let mut busy = now.busy();
        busy.retain(|i| !now.turns.is_unwanted(*i));
        for i in &busy {
            self.give(&mut now, *i, Order::Pause, from);
        }
        if busy.is_empty() && !now.seats.is_empty() {
            let to = now.next_up();
            self.give(&mut now, to, Order::Play, from);
        }
    }

    fn give(&self, now: &mut Now, to: usize, order: Order, from: Asker) {
        let card = now.seats[to].card;
        // Buttons and automations in Home Assistant are fine. Nothing says which it was, so what
        // comes right after someone has spoken counts as spoken.
        if card.never_spoken && from == Asker::HomeAssistant {
            let elsewhere = now.spoken_elsewhere.map(|at| at.elapsed());
            if elsewhere.is_some_and(|t| t < MAYBE_SPOKEN) || (self.spoken)(MAYBE_SPOKEN) {
                info!("{}: ignored a command that was spoken", card.name);
                return;
            }
        }
        match order {
            Order::Pause => now.turns.dismiss(to),
            Order::Play => now.turns.want(to),
            _ => {}
        }
        now.seats[to].give(order);
    }

    /// While another speaker decides what plays, orders go there. Returns whether they do.
    fn ask_leader(&self, word: Option<&'static str>, from: Asker) -> bool {
        let Some(word) = word.filter(|_| *self.following.borrow()) else {
            return false;
        };
        if from == Asker::HomeAssistant {
            self.tell_leader_of_speech(MAYBE_SPOKEN);
        }
        let _ = self.group.try_send(GroupCmd::AskLeader(word, from));
        true
    }

    /// Only this speaker knows what is said to it, but Home Assistant may be connected to another.
    fn tell_leader_of_speech(&self, within: Duration) {
        if (self.spoken)(within) {
            let word = GroupCmd::AskLeader(SPOKEN, Asker::Person);
            let _ = self.group.try_send(word);
        }
    }

    /// What `who`, a speaker that follows this one, asks for in the words of [`leader_word`].
    pub fn asked_by_follower(&self, who: &str, word: &str, from: Asker) {
        if *self.following.borrow() {
            return; // nothing is decided here, and it has already been passed on once
        }
        /// The other speaker decides how often it asks.
        static LOG: Quota = Quota::of("Group", 60);
        let orders = [Order::Play, Order::Pause, Order::Next, Order::Previous];
        let order = orders.into_iter().find(|o| leader_word(*o) == Some(word));
        match (word, order) {
            (SPOKEN, _) => self.now().spoken_elsewhere = Some(Instant::now()),
            (PRESS, _) => {
                if LOG.take() {
                    info!("Someone pressed the button of another speaker in the group");
                }
                self.press();
            }
            (_, Some(order)) => {
                if !self.is_echo(order, from, Some(who)) {
                    if LOG.take() {
                        info!("{order:?}, by way of another speaker in the group");
                    }
                    self.carry_out(None, order, from);
                }
            }
            _ => {
                if LOG.take() {
                    warn!("Another speaker asks for something that this one doesn't know");
                }
            }
        }
    }

    /// Looks at whose turn it is and does what follows from that.
    fn look(&self, voice: bool, at: Duration) {
        let following = *self.following.borrow();
        if following {
            self.tell_leader_of_speech(2 * TICK);
        }
        let mut now = self.now();
        // Nothing here is heard while another speaker leads.
        let playing = |s: &Seat| s.playing.is_playing && !following;
        let plays: Vec<_> = now.seats.iter().map(playing).collect();
        for step in now.turns.look(&plays, voice && !following, at) {
            match step {
                Step::Pause(i) => now.seats[i].give(Order::GiveWay),
                Step::Resume(_) if following => {} // by now it is up to another speaker
                Step::Resume(i) => now.seats[i].give(Order::Play),
                Step::Silence(i, on) => now.seats[i].sound.set_paused(on),
            }
        }
        self.tell_group(&mut now, at);
        self.check_front(&mut now);
    }
}

/// The button, in the words that speakers use among each other.
const PRESS: &str = "playpause";
/// Someone has talked to the assistant.
const SPOKEN: &str = "spoken";

/// What a speaker says to its leader. Older versions of Encore know these words too, but neither
/// [`PRESS`] nor [`SPOKEN`].
fn leader_word(order: Order) -> Option<&'static str> {
    match order {
        Order::Play => Some("play"),
        Order::Pause => Some("pause"),
        Order::Next => Some("next"),
        Order::Previous => Some("prev"),
        Order::Seek { .. } | Order::Shuffle { .. } | Order::Repeat { .. } => None,
        Order::Retry | Order::GiveWay => None,
    }
}

/// Keeps an eye on whose turn it is.
pub struct Referee {
    pub desk: Arc<Desk>,
    /// Where the assistant's voice comes from.
    pub voice: Arc<MixerSlot>,
}

#[async_trait::async_trait]
impl Subsystem for Referee {
    fn name(&self) -> &'static str {
        "services"
    }

    async fn run(&mut self, mut ctx: SubsystemContext) -> Result<()> {
        let mut tick = interval(TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ctx.shutdown.recv() => return Ok(()),
                _ = tick.tick() => {
                    self.desk.look(self.voice.is_active(), self.desk.opened.elapsed());
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "desk_tests.rs"]
pub mod tests;
