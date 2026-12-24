//! What a server does once it has been let in: it sends the time, sound, titles and covers, and
//! gets to know what people want.

use super::artwork::{ArtworkReceiver, BIN_TYPE_ARTWORK_CH0, BIN_TYPE_ARTWORK_CH3};
use super::clock::{BurstStep, BurstTracker, MonotonicClock, TimeFilter};
use super::clock::{BURST_INTERVAL_SETTLING, BURST_INTERVAL_STEADY};
use super::link::{Incoming, Link};
use super::player::{PlayoutEngine, MIN_BUFFER_MS, REQUIRED_LEAD_TIME_MS};
use super::protocol::*;
use super::LOG;
use crate::audio::mixer::MixerSlot;
use crate::plugin::{Plug, Show, Volume};
use anyhow::{ensure, Result};
use encore_common::service::{tidy, Can, Order, Playing, Prompt, Repeat, Track};
use std::future::Future;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::{interval, Interval, MissedTickBehavior};
use tracing::{debug, info};

/// How often to pass on sound. The mixer takes it in pieces of about this length.
const PLAY: Duration = Duration::from_millis(5);
/// How often to look at everything that isn't as urgent.
const LOOK: Duration = Duration::from_millis(250);
/// How long it may take until the speaker has the volume that a server has set.
const SETTING: Duration = Duration::from_secs(1);
/// How long a server may take to pause.
const PAUSING: Duration = Duration::from_secs(2);

/// Why a session is over.
#[derive(Debug)]
pub struct End {
    /// What the server gets to hear. After an error, the speaker hangs up without a word, as the
    /// specification wants it. The server may come back, but waits a little longer each time.
    pub reason: Option<GoodbyeReason>,
    /// For the log. Never long, and only one line.
    pub why: String,
}

impl From<anyhow::Error> for End {
    fn from(e: anyhow::Error) -> End {
        // Some of these repeat what the server has sent, and that can be anything.
        let mut why = format!("{e:#}");
        tidy(&mut why, 200);
        End { reason: None, why }
    }
}

/// A server that has introduced itself and said what it wants here.
pub struct Candidate {
    pub address: IpAddr,
    pub link: Link,
    pub name: String,
    pub wants: AdmittedActivation,
}

pub struct Session {
    link: Link,
    /// What it is called. Only a name: who it is, the link knows.
    name: String,
    /// What it is allowed to do.
    grant: AdmittedActivation,

    clock: MonotonicClock,
    time: TimeFilter,
    burst: BurstTracker,
    next_burst: Instant,
    /// It knows the state of this speaker, which it only gets once the clocks agree.
    knows_state: bool,

    player: PlayoutEngine,
    covers: ArtworkReceiver,
    group: Option<GroupUpdate>,
    /// The group that this speaker has left, until it stops or the server puts it into another one.
    left: Option<String>,
    controls: Option<ControllerState>,
    metadata: Option<MetadataState>,
    /// Takes effect later.
    coming: Option<MetadataState>,
    /// Where the dashboard finds the cover.
    cover: String,

    sound: Arc<MixerSlot>,
    show: Show,
    volume: Volume,
    /// What the server has just set the volume to, and when.
    volume_set: Option<(u8, Instant)>,
    /// Someone has pressed pause, and the server hasn't done it yet.
    pausing: Option<Instant>,
    /// How the sound came the last time that the log said so.
    logged: String,
    /// No other speaker of an Encore group decides what plays here.
    available: bool,

    play: Interval,
    look: Interval,
}

impl Session {
    pub fn new(server: Candidate, plug: &Plug, delay_ms: u32, muted: bool) -> Session {
        let [play, look] = [PLAY, LOOK].map(|every| {
            let mut i = interval(every);
            i.set_missed_tick_behavior(MissedTickBehavior::Skip);
            i
        });
        let mut link = server.link;
        link.let_in();
        Session {
            link,
            name: server.name,
            grant: server.wants,
            clock: MonotonicClock::new(),
            time: TimeFilter::new(),
            burst: BurstTracker::default(),
            next_burst: Instant::now(),
            knows_state: false,
            player: PlayoutEngine::new(delay_ms, muted),
            covers: ArtworkReceiver::new(),
            group: None,
            left: None,
            controls: None,
            metadata: None,
            coming: None,
            cover: String::new(),
            sound: plug.sound.clone(),
            show: plug.show.clone(),
            volume: plug.volume.clone(),
            volume_set: None,
            pausing: None,
            logged: String::new(),
            available: !*plug.following.borrow(),
            play,
            look,
        }
    }

    pub fn server_id(&self) -> &str {
        self.link.server_id()
    }

    pub fn activities(&self) -> &[Activity] {
        &self.grant.activities
    }

    /// The delay as the server has set it, or the settings.
    pub fn delay_ms(&self) -> u32 {
        self.player.output_delay_ms()
    }

    pub fn is_muted(&self) -> bool {
        self.player.is_muted()
    }

    /// Nothing is ever heard from the server unless this says so.
    pub fn is_playing(&self) -> bool {
        let group = self.group.as_ref().map(|g| g.playback_state);
        let plays = group == Some(PlaybackState::Playing) || self.player.is_active();
        plays && self.is_open()
    }

    /// Whether sound from the server has a place here right now. After someone has pressed pause, it
    /// hasn't, even if the server starts something new before it has heard of that.
    fn is_open(&self) -> bool {
        let is_wanted = self.left.is_none() && self.pausing.is_none();
        self.available && is_wanted && self.grant.may_play()
    }

    fn has(&self, role: &str) -> bool {
        self.grant.has(role)
    }

    /// Is silent at once. What comes back gives the server a moment to hear the reason.
    pub fn end(mut self, reason: Option<GoodbyeReason>) -> impl Future<Output = ()> {
        self.player.stop(&self.sound);
        self.show.cover(None);
        self.link.close(reason)
    }

    /// Waits for the next thing to do, and does it. Nothing is lost if this is dropped while it
    /// waits, and what it does never waits.
    pub async fn step(&mut self) -> Result<(), End> {
        tokio::select! {
            _ = self.play.tick(), if self.player.is_active() => {
                self.play_on();
                Ok(())
            }
            message = self.link.receive() => {
                let (at, message) = message?;
                match message {
                    Incoming::Json(message) => self.take(message, at),
                    Incoming::Binary(data) => Ok(self.take_media(&data)?),
                }
            }
            _ = self.look.tick() => Ok(self.look_around()?),
        }
    }

    fn play_on(&mut self) {
        self.player
            .tick(Instant::now(), &self.clock, &self.time, &self.sound);
    }

    // ── What comes from the server ──

    fn take(&mut self, message: IncomingMessage, at: Instant) -> Result<(), End> {
        match message {
            // By far the most frequent, and nothing that anyone sees.
            IncomingMessage::ServerTime(reply) => return Ok(self.take_time(reply, at)?),
            IncomingMessage::ServerActivate(wants) => self.activate(wants)?,
            IncomingMessage::StreamStart(start) => self.start(start)?,
            IncomingMessage::StreamClear(clear) => {
                if self.has(ROLE_PLAYER_V1) && concerns(&clear.roles, "player") {
                    self.player
                        .on_stream_clear(clear.from_timestamp, &self.sound);
                }
            }
            IncomingMessage::StreamEnd(end) => {
                if self.has(ROLE_PLAYER_V1) && concerns(&end.roles, "player") {
                    self.player.stop(&self.sound);
                }
                if self.has(ROLE_ARTWORK_V1) && concerns(&end.roles, "artwork") {
                    self.covers.on_stream_end();
                    self.show_due_cover();
                }
            }
            IncomingMessage::ServerCommand(command) => {
                if let Some(command) = command.player.filter(|_| self.has(ROLE_PLAYER_V1)) {
                    self.obey(command)?;
                }
            }
            IncomingMessage::ServerState(state) => self.take_state(state),
            IncomingMessage::GroupUpdate(group) => self.take_group(group)?,
            IncomingMessage::NoiseHandshake(first) => self.link.renew_keys(&first)?,
            // Pairing isn't implemented, so there is nothing to undo.
            IncomingMessage::ServerUnpair => {}
            // The specification wants these to be ignored.
            IncomingMessage::Unknown(kind) => debug!("Sendspin: a message of a new kind: {kind:?}"),
            other => debug!("Sendspin: a message out of place: {other:?}"),
        }
        self.show();
        Ok(())
    }

    fn take_time(&mut self, reply: ServerTime, at: Instant) -> Result<()> {
        let (asked, got, answered) = (
            reply.client_transmitted,
            reply.server_received,
            reply.server_transmitted,
        );
        match self.burst.on_reply(asked, got, answered, self.clock.at(at)) {
            BurstStep::Ignored | BurstStep::Completed(None) => {}
            BurstStep::SendNext => self.ask_time()?,
            BurstStep::Completed(Some(s)) => {
                let was_synced = self.time.has_sync();
                self.time.update_from_exchange(s.t1, s.t2, s.t3, s.t4);
                if !was_synced && self.time.has_sync() && LOG.take() {
                    let round_trip = self.time.last_rtt_us().unwrap_or(0);
                    info!("Sendspin: the clocks agree (round trip {round_trip} µs)");
                }
                if !self.knows_state {
                    self.tell_state()?;
                }
            }
        }
        Ok(())
    }

    fn ask_time(&mut self) -> Result<()> {
        let client_transmitted = self.clock.now_micros();
        self.burst.asked(client_transmitted);
        let ask = ClientTime { client_transmitted };
        self.link.send(OutgoingMessage::ClientTime(ask))
    }

    /// The server wants to do something else here than before.
    fn activate(&mut self, wants: ServerActivate) -> Result<(), End> {
        self.link.go_on()?;
        let roles = Some(&*self.grant.active_roles);
        // It was let in, so whatever a guest may do is fine.
        let grant = match admit_activation(roles, wants, self.link.psk(), true) {
            Ok(grant) => grant,
            Err(ActivationReject::Goodbye(reason)) => {
                return Err(End {
                    reason: Some(reason),
                    why: "it wants something that it may not".into(),
                });
            }
            Err(ActivationReject::PairAbortUnsupported) => {
                return Ok(self.link.refuse_pairing()?)
            }
        };
        let before = std::mem::replace(&mut self.grant, grant);
        // What belongs to a role goes with it.
        if !self.grant.may_play() {
            self.player.stop(&self.sound);
        }
        if !self.has(ROLE_CONTROLLER_V1) {
            self.controls = None;
        }
        if !self.has(ROLE_METADATA_V1) {
            (self.metadata, self.coming) = (None, None);
        }
        if before.has(ROLE_ARTWORK_V1) && !self.has(ROLE_ARTWORK_V1) {
            self.covers.on_stream_end();
            self.show_due_cover();
        }
        // Without the state that belongs to a new role, the server doesn't use it.
        let is_new = |role| self.has(role) && !before.has(role);
        if is_new(ROLE_PLAYER_V1) || is_new(ROLE_ARTWORK_V1) || !self.knows_state {
            self.tell_state()?;
        }
        Ok(())
    }

    /// Counts even while nothing is to be heard here, because it isn't said again afterwards.
    fn start(&mut self, start: StreamStart) -> Result<()> {
        if let Some(format) = start.player.filter(|_| self.grant.may_play()) {
            let what = describe(&format);
            self.player.on_stream_start(format)?;
            if self.logged != what && LOG.take() {
                info!("Sendspin: sound comes with {what}");
                self.logged = what;
            }
        }
        if let Some(artwork) = start.artwork.filter(|_| self.has(ROLE_ARTWORK_V1)) {
            self.covers.on_stream_start(&artwork);
            self.show_due_cover();
        }
        Ok(())
    }

    /// Sound and covers. What isn't of use right now is thrown away, because it may have been on
    /// its way when that changed.
    fn take_media(&mut self, data: &[u8]) -> Result<()> {
        match data.first() {
            Some(&BIN_TYPE_AUDIO) if self.is_open() => {
                self.player.on_audio_chunk(parse_audio_chunk(data)?);
                self.play_on(); // the first piece may be due
            }
            Some(BIN_TYPE_ARTWORK_CH0..=BIN_TYPE_ARTWORK_CH3) if self.has(ROLE_ARTWORK_V1) => {
                self.covers.on_binary_message(data, !self.available)?;
                self.show_due_cover();
            }
            _ => {}
        }
        Ok(())
    }

    fn obey(&mut self, command: PlayerCommand) -> Result<()> {
        let values = (command.volume, command.mute, command.output_delay_ms);
        match (command.command.as_str(), values) {
            ("volume", (Some(level), ..)) => {
                let level = level.min(100);
                self.volume_set = Some((level, Instant::now()));
                self.volume.set_here(level);
                return Ok(()); // the server hears about it once it has changed
            }
            ("mute", (_, Some(on), _)) => self.player.set_muted(on),
            ("set_output_delay", (.., Some(ms))) => self.player.set_output_delay_ms(ms),
            _ => return Ok(()),
        }
        self.tell_state()
    }

    fn take_state(&mut self, state: ServerState) {
        if let Some(controls) = state.controller.filter(|_| self.has(ROLE_CONTROLLER_V1)) {
            self.controls = Some(controls);
        }
        if let Some(metadata) = state.metadata.filter(|_| self.has(ROLE_METADATA_V1)) {
            let now = self.time.compute_server_time(self.clock.now_micros());
            let is_later = now.is_some_and(|now| metadata.timestamp > now);
            if is_later && self.metadata.is_some() {
                self.coming = Some(metadata);
            } else {
                (self.metadata, self.coming) = (Some(metadata), None);
            }
        }
    }

    fn take_group(&mut self, group: GroupUpdate) -> Result<()> {
        ensure!(
            is_valid_base64url_id(&group.group_id),
            "its group has an odd ID"
        );
        if group.playback_state == PlaybackState::Stopped {
            (self.left, self.pausing) = (None, None);
        } else if self.left.as_ref().is_some_and(|id| *id != group.group_id) {
            self.left = None;
        }
        self.group = Some(group);
        Ok(())
    }

    // ── What goes to the server ──

    /// Tells the server everything about this speaker that it has to know.
    fn tell_state(&mut self) -> Result<()> {
        // Before that, it couldn't send anything in time.
        if !self.time.has_sync() || self.grant.active_roles.is_empty() {
            return Ok(());
        }
        self.knows_state = true;
        let player = self.has(ROLE_PLAYER_V1).then(|| PlayerState {
            volume: *self.volume.level.borrow(),
            muted: self.player.is_muted(),
            output_delay_ms: self.player.output_delay_ms(),
            required_lead_time_ms: REQUIRED_LEAD_TIME_MS,
            min_buffer_ms: MIN_BUFFER_MS,
            supported_commands: &["volume", "mute", "set_output_delay"],
        });
        let artwork = self.has(ROLE_ARTWORK_V1).then(|| ArtworkClientState {
            channels: vec![ArtworkChannelConfig {
                source: "album".into(),
                format: Some("jpeg".into()),
                width: Some(512),
                height: Some(512),
            }],
        });
        self.link.send(OutgoingMessage::ClientState(ClientState {
            available: self.available,
            player,
            artwork,
        }))
    }

    /// The volume of the speaker has changed.
    pub fn volume_changed(&mut self) -> Result<()> {
        let level = *self.volume.level.borrow();
        match self.volume_set.filter(|(_, at)| at.elapsed() < SETTING) {
            Some((wanted, _)) if wanted == level => self.volume_set = None,
            Some(_) => {} // It is on its way there.
            // Whoever turns the ring wants to hear something.
            None => self.player.set_muted(false),
        }
        self.tell_state()
    }

    /// Someone has set the delay in the dashboard.
    pub fn set_delay_ms(&mut self, ms: u32) -> Result<()> {
        if ms == self.delay_ms() {
            return Ok(());
        }
        self.player.set_output_delay_ms(ms);
        self.tell_state()
    }

    /// While this speaker follows another one of its Encore group, nothing else plays here.
    pub fn set_available(&mut self, available: bool) -> Result<()> {
        self.available = available;
        if !available {
            self.player.stop(&self.sound);
        }
        self.show();
        self.tell_state()
    }

    pub fn order(&mut self, order: Order) -> Result<()> {
        self.pausing = None;
        let name = match order {
            Order::GiveWay => return self.leave(),
            Order::Play => "play",
            Order::Pause if self.can("pause") => "pause",
            Order::Pause if self.can("stop") => "stop",
            // It must get silent here in any case.
            Order::Pause => return self.leave(),
            Order::Next => "next",
            Order::Previous => "previous",
            Order::Seek { .. } => "seek",
            Order::Shuffle { on: true } => "shuffle",
            Order::Shuffle { on: false } => "unshuffle",
            Order::Repeat { mode } => match mode {
                Repeat::Off => "repeat_off",
                Repeat::All => "repeat_all",
                Repeat::One => "repeat_one",
            },
            Order::Retry => return Ok(()),
        };
        if !self.can(name) {
            return Ok(());
        }
        let position_ms = match order {
            Order::Seek { position_ms } => {
                let end = self.controls.as_ref().and_then(|c| c.seek_max_ms);
                Some(u64::from(position_ms).min(end.unwrap_or(u64::MAX)))
            }
            _ => None,
        };
        if order == Order::Pause {
            // Silence comes at once, and it stays silent even if the server doesn't pause.
            self.player.stop(&self.sound);
            self.pausing = Some(Instant::now());
        }
        let controller = ControllerCommand {
            command: name,
            position_ms,
        };
        self.link
            .send(OutgoingMessage::ClientCommand(ClientCommand { controller }))
    }

    /// Whether the server takes this command right now.
    fn can(&self, command: &str) -> bool {
        let controls = self.controls.as_ref();
        controls.is_some_and(|c| c.supported_commands.iter().any(|s| s == command))
    }

    /// It must be silent here now. The other speakers of the group go on without this one.
    fn leave(&mut self) -> Result<()> {
        if !self.is_playing() {
            return Ok(());
        }
        self.player.stop(&self.sound);
        let group = self.group.as_ref();
        self.left = Some(group.map(|g| g.group_id.clone()).unwrap_or_default());
        self.show();
        self.link.send(OutgoingMessage::ClientLeave(ClientLeave {}))
    }

    /// Everything that is due now and then.
    fn look_around(&mut self) -> Result<()> {
        let now = self.time.compute_server_time(self.clock.now_micros());
        let is_due = |m: &mut MetadataState| now.is_some_and(|now| now >= m.timestamp);
        if let Some(metadata) = self.coming.take_if(is_due) {
            self.metadata = Some(metadata);
        }
        self.show_due_cover();
        if self.pausing.take_if(|at| at.elapsed() > PAUSING).is_some() {
            self.leave()?;
        }
        self.show();

        self.burst.check_timeout(self.clock.now_micros());
        if !self.burst.is_active() && self.next_burst <= Instant::now() {
            self.next_burst = Instant::now()
                + if self.time.is_settled() {
                    BURST_INTERVAL_STEADY
                } else {
                    BURST_INTERVAL_SETTLING
                };
            self.ask_time()?;
        }
        Ok(())
    }

    // ── What people get to see ──

    fn show_due_cover(&mut self) {
        let now = self.time.compute_server_time(self.clock.now_micros());
        if let Some(due) = self.covers.poll_promote(now) {
            self.cover = self.show.cover(due.image);
            self.show();
        }
    }

    fn show(&self) {
        self.show.playing(self.playing());
    }

    fn playing(&self) -> Playing {
        let is_playing = self.is_playing();
        let metadata = self.metadata.as_ref().filter(|_| self.left.is_none());
        let text = |text: &Option<String>| text.clone().filter(|t| !t.is_empty());
        let title = metadata.and_then(|m| text(&m.title));
        // Radio doesn't always say what it plays.
        let title = title.or_else(|| is_playing.then(|| self.name.clone()));
        let progress = metadata.and_then(|m| m.progress.as_ref());
        let duration_ms = progress.map_or(0, |p| in_u32(p.track_duration));
        let track = title.map(|title| Track {
            title,
            artist: metadata
                .and_then(|m| text(&m.artist).or(text(&m.album_artist)))
                .unwrap_or_default(),
            album: metadata.and_then(|m| text(&m.album)).unwrap_or_default(),
            duration_ms,
            cover: self.cover.clone(),
            ..Default::default()
        });
        let controls = self.controls.as_ref();
        Playing {
            may_be_brief: false,
            is_playing,
            position_ms: metadata.map_or(0, |m| self.position_ms(m)),
            shuffle: controls.is_some_and(|c| c.shuffle),
            repeat: match controls.map(|c| c.repeat.as_str()) {
                Some("one") => Repeat::One,
                Some("all") => Repeat::All,
                _ => Repeat::Off,
            },
            can: Can {
                play: self.available && self.can("play"),
                pause: self.can("pause") || self.can("stop"),
                next: self.can("next"),
                previous: self.can("previous"),
                seek: self.can("seek") && duration_ms > 0,
                shuffle: self.can("shuffle") || self.can("unshuffle"),
                repeat: self.can("repeat_all"),
                step_ms: 0,
            },
            note: match self.player.format() {
                Some(format) if is_playing => describe(format),
                _ => String::new(),
            },
            prompt: match track {
                Some(_) => Prompt::default(),
                None => self.prompt(),
            },
            track,
        }
    }

    fn prompt(&self) -> Prompt {
        let title = format!("Connected to {}", self.name);
        let text = "Choose this speaker there and play something.";
        Prompt::new(&title, text, &[])
    }

    fn position_ms(&self, metadata: &MetadataState) -> u32 {
        let Some(progress) = &metadata.progress else {
            return 0;
        };
        let now = self.time.compute_server_time(self.clock.now_micros());
        let passed_us = now.unwrap_or(metadata.timestamp) as f64 - metadata.timestamp as f64;
        let passed_ms = passed_us * f64::from(progress.playback_speed) / 1_000_000.0;
        let position = progress.track_progress as f64 + passed_ms;
        let end = match in_u32(progress.track_duration) {
            0 => u32::MAX,
            end => end,
        };
        position.clamp(0.0, f64::from(end)) as u32
    }
}

/// Without a list, a message is for all roles.
fn concerns(roles: &Option<Vec<String>>, role: &str) -> bool {
    roles.as_ref().is_none_or(|r| r.iter().any(|r| r == role))
}

fn in_u32(ms: i64) -> u32 {
    ms.clamp(0, i64::from(u32::MAX)) as u32
}

/// The quality of the sound, in a few words.
fn describe(format: &AudioFormat) -> String {
    let rate = f64::from(format.sample_rate) / 1000.0;
    format!("{rate} kHz, {} bit", format.bit_depth)
}
