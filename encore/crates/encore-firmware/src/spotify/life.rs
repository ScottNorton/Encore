//! Soloist's life on this speaker, from an empty folder to playing music.
//!
//! ```text
//! no key ─► internet and clock ─► download into RAM ─► start ─► play ──┐
//!                 ▲                                      ▲             │ ended, stuck,
//!                 └── expired, a week old ───────────────┴─── again ◄──┘ new name or key
//! ```
//!
//! Whatever goes wrong ends in one of two ways: it is tried again after a pause that grows, or the
//! dashboard says what is wrong and offers to try again.

use super::api::{self, Event};
use super::audio::{Listener, Sound};
use super::focus::{Focus, Now, Order};
use super::keeper::{self, Ended, Running};
use super::login::{self, Login, Safe};
use super::playback::{Playback, Volume};
use super::room::{self, Room, UID};
use super::system::{self, Clue};
use super::{download, Screen, Settings, SetupRequest, FOLDER};
use crate::audio::mixer::MixerSlot;
use crate::group::GroupCmd;
use crate::network::{ntp, NetworkCmd};
use crate::subsystem::{Subsystem, SubsystemContext, SubsystemHealth};
use anyhow::Result;
use encore_common::protocol::{
    BtAction, SpotifyAction, SpotifyStage as Stage, SpotifyTrouble as Trouble, SubsystemState,
};
use futures::{SinkExt, StreamExt};
use std::collections::VecDeque;
use std::ffi::CStr;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::{spawn_blocking, JoinHandle};
use tokio::time::{interval, sleep, timeout, MissedTickBehavior};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tracing::{info, warn};

/// The libraries Soloist needs, packed by `scripts/build/build_spotify_runtime.py`. Empty in a
/// build that was made without them.
#[cfg(spotify_runtime)]
const LIBRARIES: &[u8] = include_bytes!(env!("ENCORE_SPOTIFY_RUNTIME"));
#[cfg(not(spotify_runtime))]
const LIBRARIES: &[u8] = &[];

/// Free memory it takes to begin: 34 MB for the program and its libraries, and room to work.
const NEEDED_MB: u64 = 70;
/// Below this, Soloist has to go so that the rest of the speaker keeps working.
const LEAST_MB: u64 = 10;

/// Seconds between attempts to download.
const RETRY_DOWNLOAD: [u64; 4] = [5, 20, 60, 300];
/// After running this long, earlier failures don't count any more.
const STABLE: Duration = Duration::from_secs(600);
/// A problem that needs a person is looked at again after this long anyway.
const RETRY_TROUBLE: Duration = Duration::from_secs(3600);
/// How often to look for a new version. A build lasts 90 days.
const FRESH: Duration = Duration::from_secs(7 * 24 * 3600);
/// Don't change the version while someone may still be in the mood for music.
const QUIET: Duration = Duration::from_secs(1800);

/// Time for Soloist to open its two ports.
const OPENING: Duration = Duration::from_secs(60);
/// Music that is said to play but doesn't arrive for this long isn't coming.
const SILENT: Duration = Duration::from_secs(if cfg!(test) { 6 } else { 30 });
/// A login changes when someone new chooses the speaker. Give Soloist time to write it down.
const SETTLE: Duration = Duration::from_secs(15);
/// Otherwise Soloist only updates small things, which can wait.
const SAVE_EVERY: Duration = Duration::from_secs(24 * 3600);
/// Everyone at a party choosing the speaker in turn shouldn't wear out the flash.
const SAVE_AT_MOST: Duration = Duration::from_secs(600);
/// Encore itself has five seconds to end.
const PATIENCE: Duration = Duration::from_millis(2500);

const TICK: Duration = Duration::from_millis(100);
const CHECK: Duration = Duration::from_secs(5);
/// Until the speaker shows up in the app, someone is probably waiting for it.
const HURRY: Duration = Duration::from_secs(1);

/// Everything this module is connected to.
pub struct Links {
    /// Where the music goes, and the other two that make sound.
    pub music: Arc<MixerSlot>,
    pub bluetooth: Arc<MixerSlot>,
    pub voice: Arc<MixerSlot>,
    pub actions: mpsc::Receiver<SpotifyAction>,
    pub setup: mpsc::Receiver<SetupRequest>,
    pub settings: watch::Receiver<Settings>,
    pub screen: Arc<Screen>,
    /// The speaker's volume, and how to change it with everything that goes with it.
    pub volume: watch::Receiver<u8>,
    pub set_volume: Box<dyn Fn(u8) + Send + Sync>,
    pub network: mpsc::Sender<NetworkCmd>,
    pub group: mpsc::Sender<GroupCmd>,
    pub phone: mpsc::Sender<BtAction>,
    /// `true` while another speaker of the group decides what plays.
    pub suspend: watch::Receiver<bool>,
}

type Fetched = Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send>>;

/// Where things are and where they come from. Only tests have anything else than [`SPEAKER`].
#[derive(Clone, Copy)]
struct Site {
    /// The locked folder. It is a RAM disk of its own.
    room: &'static str,
    /// The saved login.
    folder: &'static str,
    libraries: &'static [u8],
    /// The network that Spotify apps are on.
    interface: &'static CStr,
    fetch: fn(Arc<Room>, Arc<Screen>) -> Fetched,
    /// Seconds to wait before starting it again.
    pauses: &'static [u64],
}

const SPEAKER: Site = Site {
    room: "/run/encore-spotify",
    folder: FOLDER,
    libraries: LIBRARIES,
    interface: c"wlan0",
    fetch: |room, screen| Box::pin(fetch(room, screen)),
    pauses: &[2, 5, 15, 60, 120],
};

pub struct SpotifySubsystem {
    links: Links,
    site: Site,
    safe: Safe,
    saved_at: Option<Instant>,
    /// Failed attempts to sign in with the saved login, in a row.
    refused: u8,
    /// Someone may be signed in, so what Soloist says can be about them.
    in_use: bool,
    health: Option<Arc<SubsystemHealth>>,
}

/// Why the current activity has to end.
#[derive(Debug, PartialEq)]
enum Break {
    Shutdown,
    /// Look at everything afresh, from the settings on.
    Again,
    Trouble(Trouble),
}

/// How a run of Soloist ended.
enum Over {
    Ended(Ended),
    /// It runs, but doesn't do what it should.
    Stuck(&'static str),
    /// It has to start again to take over a change. Not a failure.
    Restart,
    Break(Break),
}

impl From<io::Error> for Over {
    fn from(e: io::Error) -> Self {
        warn!("Spotify: {e}");
        Over::Stuck("could not be started")
    }
}

type Shutdown = broadcast::Receiver<()>;
type Socket = WebSocketStream<TcpStream>;

impl SpotifySubsystem {
    pub fn new(links: Links) -> SpotifySubsystem {
        SpotifySubsystem::at(SPEAKER, links)
    }

    fn at(site: Site, links: Links) -> SpotifySubsystem {
        SpotifySubsystem {
            links,
            site,
            safe: Safe::open(Path::new(site.folder).join("login")),
            saved_at: None,
            refused: 0,
            in_use: false,
            health: None,
        }
    }

    fn show(&self, stage: Stage, trouble: Option<Trouble>) {
        self.links.screen.setup(|s| {
            s.stage = stage;
            s.trouble = trouble;
            s.percent = 0;
        });
    }

    /// Does `work`, unless something more important comes up.
    async fn during<T>(
        &mut self,
        shutdown: &mut Shutdown,
        work: impl Future<Output = T>,
    ) -> Result<T, Break> {
        tokio::pin!(work);
        loop {
            let request = tokio::select! {
                done = &mut work => return Ok(done),
                _ = shutdown.recv() => return Err(Break::Shutdown),
                Ok(()) = self.links.settings.changed() => return Err(Break::Again),
                Some(request) = self.links.setup.recv() => request,
                Some(action) = self.links.actions.recv() => {
                    // There is no Spotify to control yet, but the button also stops a phone.
                    if matches!(action, SpotifyAction::PlayPause) && self.links.bluetooth.is_active() {
                        pause_phone(&self.links);
                    }
                    continue;
                }
            };
            self.answer(request);
            return Err(Break::Again);
        }
    }

    /// Carries out what someone asked for on the dashboard.
    fn answer(&mut self, request: SetupRequest) {
        let (result, answer) = match request {
            SetupRequest::Retry => return,
            SetupRequest::UseKey(key, answer) => {
                info!("Spotify: a new key was entered");
                let login = self.safe.login().cloned().unwrap_or_default();
                (self.safe.save(login.with_key(key)).map(|_| ()), answer)
            }
            SetupRequest::Forget(answer) => {
                info!("Spotify: removed from this speaker");
                let forgotten = self.safe.forget();
                if forgotten.is_ok() {
                    // At once, although it takes a moment to clear up.
                    self.show(Stage::NeedsKey, None);
                }
                (forgotten, answer)
            }
        };
        if let Err(e) = &result {
            warn!("Spotify: {e}");
        }
        let _ = answer.send(result.map_err(|e| e.to_string()));
    }

    /// Everything from here to the next problem.
    async fn live(&mut self, shutdown: &mut Shutdown) -> Break {
        self.show(Stage::WaitingForInternet, None);
        let interface = self.site.interface;
        let online = async move {
            while address_on(interface).is_none() || !ntp::is_time_synced() {
                sleep(Duration::from_secs(2)).await;
            }
        };
        if let Err(b) = self.during(shutdown, online).await {
            return b;
        }
        let free = free_memory();
        if free < NEEDED_MB {
            warn!("Spotify: {free} MB of memory is free, and it takes {NEEDED_MB}");
            return Break::Trouble(Trouble::Memory);
        }
        self.show(Stage::Downloading, None);
        let place = Path::new(self.site.room);
        let room = match blocking(|| Room::new(place)).await {
            Ok(room) => Arc::new(room),
            Err(e) => {
                warn!("Spotify: no place to run: {e}");
                return Break::Trouble(Trouble::Other);
            }
        };
        let mut end = match self.move_in(&room, shutdown).await {
            Ok(tag) => self.keep_playing(&room, tag, shutdown).await,
            Err(b) => b,
        };
        if room.was_breached() && end != Break::Shutdown {
            end = Break::Trouble(Trouble::Other);
        }
        self.close_down(room).await;
        end
    }

    /// Fills the folder: libraries, Soloist, login. Returns Spotify's tag for this version.
    async fn move_in(
        &mut self,
        room: &Arc<Room>,
        shutdown: &mut Shutdown,
    ) -> Result<Option<String>, Break> {
        let (to, libraries) = (room.clone(), self.site.libraries);
        let added = blocking(move || to.add_libraries(libraries).map_err(io::Error::other)).await;
        if let Err(e) = added {
            warn!("Spotify: the libraries: {e}");
            return Err(Break::Trouble(Trouble::Other));
        }
        let mut pauses = RETRY_DOWNLOAD.iter();
        let mut pause = 0;
        let tag = loop {
            let fetched = (self.site.fetch)(room.clone(), self.links.screen.clone());
            match self.during(shutdown, fetched).await? {
                Ok(tag) => break tag,
                Err(e) => warn!("Spotify: download failed: {e}"),
            }
            pause = *pauses.next().unwrap_or(&pause);
            self.show(Stage::Downloading, Some(Trouble::Download));
            self.during(shutdown, sleep(Duration::from_secs(pause)))
                .await?;
        };
        self.show(Stage::Starting, None);
        // This writes as root, so it has to come before anything of Soloist's runs in there.
        self.in_use = false;
        if let Some(login) = self.safe.login().cloned() {
            self.in_use = login.may_have_account();
            let data = room.data();
            let restored = blocking(move || login.restore(&data, room::hand_over)).await;
            if let Err(e) = restored {
                // Choosing the speaker in the app again puts this right.
                warn!("Spotify: the saved login could not be restored: {e}");
            }
        }
        let at = room.clone();
        let tried = blocking(move || {
            at.seal()?;
            keeper::version(&at)
        });
        match self.during(shutdown, tried).await? {
            Ok(answer) if answer.end == Ended::Fine => {
                let version = system::version(&answer.text).unwrap_or_default();
                info!("Spotify: Soloist {version} is ready in RAM");
                self.links.screen.setup(|s| s.version = version);
            }
            Ok(answer) if answer.end == Ended::Expired => {
                warn!("Spotify: Soloist says it has expired. Is the speaker's clock right?");
                return Err(Break::Trouble(Trouble::Other));
            }
            Ok(answer) => {
                let (end, why) = (answer.end, answer.problem.unwrap_or_default());
                warn!("Spotify: Soloist can't run here. It ended {end}. {why}");
                return Err(Break::Trouble(Trouble::WontRun));
            }
            Err(e) => {
                warn!("Spotify: Soloist can't run here: {e}");
                return Err(Break::Trouble(Trouble::WontRun));
            }
        }
        Ok(tag)
    }

    /// Hands a new key to Soloist, which keeps it together with the login.
    async fn hand_in_key(&mut self, room: &Arc<Room>) -> Result<(), Break> {
        let Some(key) = self.safe.login().and_then(|l| l.new_key()).cloned() else {
            return Ok(());
        };
        let at = room.clone();
        let stored = blocking(move || keeper::store_key(&at, key.reveal())).await;
        if room.was_breached() {
            return Err(Break::Trouble(Trouble::Other));
        }
        match stored {
            Ok(Ended::Fine) => {}
            Ok(end) => {
                warn!("Spotify: Soloist didn't take the key. It ended {end}");
                return Err(Break::Trouble(Trouble::Key));
            }
            Err(e) => {
                warn!("Spotify: Soloist didn't take the key: {e}");
                return Err(Break::Trouble(Trouble::Other));
            }
        }
        let login = settled_login(room.data()).await;
        self.store(login, true);
        Ok(())
    }

    /// Copies a login to flash if it has changed.
    fn store(&mut self, login: io::Result<Login>, handed_in: bool) {
        self.saved_at = Some(Instant::now());
        let saved = login.and_then(|login| match self.safe.login() {
            // Someone has removed Spotify in the meantime. There is nothing to keep.
            None => Ok(false),
            Some(old) => {
                // A key that was entered in the meantime still has to reach Soloist.
                let key = old.new_key().filter(|_| !handed_in).cloned();
                self.safe.save(match key {
                    Some(key) => login.with_key(key),
                    None => login,
                })
            }
        });
        match saved {
            Ok(true) => info!("Spotify: login saved"),
            Ok(false) => {}
            Err(e) => warn!("Spotify: the login could not be saved: {e}"),
        }
    }

    async fn keep_playing(
        &mut self,
        room: &Arc<Room>,
        tag: Option<String>,
        shutdown: &mut Shutdown,
    ) -> Break {
        let moved_in = Instant::now();
        let mut failures = 0;
        loop {
            match self.hand_in_key(room).await {
                Ok(()) => {}
                Err(Break::Trouble(Trouble::Key)) => {
                    if let Err(b) = self.wait_for_key(shutdown).await {
                        return b;
                    }
                    continue;
                }
                Err(b) => return b,
            }
            let started = Instant::now();
            let version = (moved_in, tag.as_deref());
            let over = self.play(room, version, shutdown).await;
            if !matches!(over, Over::Break(_)) {
                self.show(Stage::Starting, None);
            }
            self.leave();
            let at = room.clone();
            let stopped = blocking(move || Ok(at.stop_all(PATIENCE))).await;
            let stopped = matches!(stopped, Ok(true));
            if !stopped {
                warn!("Spotify: Soloist can't be stopped");
            }
            // When Encore ends, this has to end too, whatever else has happened.
            let leaving = matches!(over, Over::Break(Break::Shutdown));
            if !leaving && (!stopped || room.was_breached()) {
                return Break::Trouble(Trouble::Other);
            }
            match over {
                Over::Restart => continue,
                // Everything else is ready, so it can wait for the right one here.
                Over::Break(Break::Trouble(Trouble::Key)) => {
                    if let Err(b) = self.wait_for_key(shutdown).await {
                        return b;
                    }
                    continue;
                }
                Over::Break(b) => {
                    // The folder goes, so this is the last chance to keep what is in it.
                    if !room.was_breached() {
                        let login = settled_login(room.data()).await;
                        self.store(login, false);
                    }
                    return b;
                }
                Over::Ended(Ended::Expired) if moved_in.elapsed() < STABLE => {
                    warn!("Spotify: Soloist says it has expired. Is the speaker's clock right?");
                    return Break::Trouble(Trouble::Other);
                }
                Over::Ended(Ended::Expired) => {
                    info!("Spotify: this version of Soloist has expired, fetching a new one");
                    return Break::Again;
                }
                Over::Ended(end) => warn!("Spotify: Soloist ended {end}"),
                Over::Stuck(what) => warn!("Spotify: Soloist {what}, starting it again"),
            }
            if started.elapsed() > STABLE {
                failures = 0;
            }
            let Some(pause) = self.site.pauses.get(failures) else {
                return Break::Trouble(Trouble::KeepsStopping);
            };
            failures += 1;
            self.show(Stage::Starting, None);
            let pause = sleep(Duration::from_secs(*pause));
            if let Err(b) = self.during(shutdown, pause).await {
                return b;
            }
        }
    }

    /// Waits until someone enters another key, or wants to try the same one again.
    async fn wait_for_key(&mut self, shutdown: &mut Shutdown) -> Result<(), Break> {
        self.show(Stage::Stopped, Some(Trouble::Key));
        match self.during(shutdown, sleep(RETRY_TROUBLE)).await {
            Err(Break::Again) if self.safe.login().is_some() => Ok(()),
            other => other,
        }
    }

    /// Takes the speaker out of the Spotify apps and hands back what Spotify was using.
    fn leave(&self) {
        let _ = self
            .links
            .network
            .try_send(NetworkCmd::SetSpotifyDoor(None));
        self.links.bluetooth.set_paused(false);
        let volume = *self.links.volume.borrow();
        let nothing = Playback::default().status(wall_clock(), volume);
        self.links.screen.status(nothing);
    }

    async fn close_down(&self, mut room: Arc<Room>) {
        // A thread may still be busy unpacking its last piece, or asking Soloist for its version.
        let at = room.clone();
        let _ = blocking(move || Ok(at.stop_all(Duration::ZERO))).await;
        for _ in 0..500 {
            match Arc::try_unwrap(room) {
                Ok(room) => {
                    let gone = blocking(move || {
                        drop(room);
                        Ok(())
                    });
                    let _ = gone.await;
                    return;
                }
                Err(still) => room = still,
            }
            sleep(Duration::from_millis(20)).await;
        }
        // The next start clears it away before anything else.
        warn!("Spotify: something still uses Soloist's folder");
        std::mem::forget(room);
    }

    /// One run of Soloist.
    async fn play(
        &mut self,
        room: &Arc<Room>,
        version: (Instant, Option<&str>),
        shutdown: &mut Shutdown,
    ) -> Over {
        self.show(Stage::Starting, None);
        let settings = self.links.settings.borrow_and_update().clone();
        if !settings.enabled {
            return Over::Break(Break::Again);
        }
        let name = settings.name().to_string();
        self.links.screen.setup(|s| s.name = name.clone());
        let listener = Listener::start(&room.socket(), UID, self.links.music.clone());
        let listener = match listener {
            Ok(l) => l,
            Err(e) => return e.into(),
        };
        login::tidy(&room.data());
        let volume = *self.links.volume.borrow_and_update();
        let command = room.soloist(&[
            "--device-name",
            &name,
            "--data-dir",
            "/rw/data",
            "--cache-dir",
            "/cache",
            "--cache-size",
            "100",
            "--ws",
            "127.0.0.1:0",
            "--volume-passthrough",
            "--initial-volume",
            &volume.min(100).to_string(),
            "--volume-normalization",
            settings.loudness,
            "--integrator-name",
            "encore",
        ]);
        let mut running = match command.and_then(|c| Running::start(c, self.in_use)) {
            Ok(r) => r,
            Err(e) => return e.into(),
        };
        let connected = connect(room.data(), &running);
        let (control, socket) = match self.during(shutdown, connected).await {
            Ok(Some(c)) => c,
            Ok(None) => return explain(&running, "never opened its control port"),
            Err(b) => return Over::Break(b),
        };
        let interface = self.site.interface;
        let mut session = Session::new(&self.links, listener.sound(), volume, control, interface);
        let run = (&settings, version);
        let over = self
            .follow(room, run, shutdown, &mut running, socket, &mut session)
            .await;
        session.end(&self.links);
        match over {
            // It hasn't got as far as playing anything, so what it said is about the start.
            Over::Ended(end) if !session.playback.is_signed_in() => {
                match explain(&running, "ended") {
                    Over::Stuck(_) => Over::Ended(end),
                    known => known,
                }
            }
            over => over,
        }
    }

    async fn follow(
        &mut self,
        room: &Arc<Room>,
        (settings, (moved_in, tag)): (&Settings, (Instant, Option<&str>)),
        shutdown: &mut Shutdown,
        running: &mut Running,
        mut socket: Socket,
        session: &mut Session,
    ) -> Over {
        let [mut tick, mut check] = [TICK, CHECK].map(|every| {
            let mut i = interval(every);
            i.set_missed_tick_behavior(MissedTickBehavior::Delay);
            i
        });
        let mut search: Option<JoinHandle<Option<Door>>> = None;
        let mut update: Option<JoinHandle<bool>> = None;
        let mut saving: Option<JoinHandle<io::Result<Login>>> = None;
        let mut next_update = moved_in + FRESH;
        let started = Instant::now();
        let mut save_at = started + SETTLE;
        // A change that has to wait until the music stops.
        let mut restart = false;
        loop {
            tokio::select! {
                _ = shutdown.recv() => return Over::Break(Break::Shutdown),
                end = running.ended() => return Over::Ended(end),
                message = socket.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        let was = session.playback.is_signed_in();
                        if let Some(event) = api::parse(&text) {
                            session.event(event, &self.links);
                        }
                        if !was && session.playback.is_signed_in() {
                            info!("Spotify: signed in");
                            self.in_use = true;
                            running.notes().in_use = true;
                            self.refused = 0;
                            let recent = self.saved_at.map_or(Duration::ZERO, |t| {
                                SAVE_AT_MOST.saturating_sub(t.elapsed())
                            });
                            save_at = Instant::now() + recent.max(SETTLE);
                        }
                    }
                    Some(Ok(_)) => {}
                    _ => return explain(running, "closed its control port"),
                },
                Some(action) = self.links.actions.recv() => session.action(action, &self.links),
                Some(request) = self.links.setup.recv() => {
                    self.answer(request);
                    match self.safe.login() {
                        None => return Over::Break(Break::Again),
                        Some(l) if l.new_key().is_some() => return Over::Restart,
                        Some(_) => {}
                    }
                }
                Ok(()) = self.links.settings.changed() => {
                    let new = self.links.settings.borrow_and_update().clone();
                    if !new.enabled {
                        self.show(Stage::Off, None);
                        return Over::Break(Break::Again);
                    }
                    restart = new != *settings;
                }
                Ok(()) = self.links.volume.changed() => {
                    let level = *self.links.volume.borrow_and_update();
                    session.changed |= session.volume.speaker_changed(level);
                }
                Ok(()) = self.links.suspend.changed() => {
                    session.suspended = *self.links.suspend.borrow_and_update();
                    if session.suspended {
                        session.say.push_back(api::give_up_device());
                    }
                }
                Ok(found) = result(&mut search), if search.is_some() => {
                    search = None;
                    if session.door.is_none() && found.is_some() {
                        info!("Spotify: ready as {:?}", settings.name());
                        self.show(Stage::Ready, None);
                    }
                    session.door = found;
                    let door = found.map(|d| (d.port, settings.name().to_string()));
                    let _ = self.links.network.try_send(NetworkCmd::SetSpotifyDoor(door));
                }
                Ok(newer) = result(&mut update), if update.is_some() => {
                    update = None;
                    if newer {
                        info!("Spotify: there is a new version of Soloist");
                        return Over::Break(Break::Again);
                    }
                }
                Ok(login) = result(&mut saving), if saving.is_some() => {
                    saving = None;
                    self.store(login, false);
                }
                _ = tick.tick() => session.tick(&self.links),
                _ = check.tick() => {
                    self.beat();
                    let free = free_memory();
                    if free < LEAST_MB {
                        warn!("Spotify: only {free} MB of memory is left, making room");
                        return Over::Break(Break::Trouble(Trouble::Memory));
                    }
                    if let Err(e) = room.refresh_dns() {
                        warn!("Spotify: the DNS server's address: {e}");
                    }
                    if let Some(what) = session.look_closer(&self.links) {
                        return Over::Stuck(what);
                    }
                    if !session.playback.is_signed_in() {
                        // It only tries the key when someone signs in, and stays up if it's wrong.
                        if running.clue() == Some(Clue::Key) {
                            return explain(running, "doesn't accept the key");
                        }
                        if self.was_refused(running, started) {
                            return Over::Stuck("could not sign in");
                        }
                    }
                    if search.is_none() && session.needs_door() {
                        if session.without_door.elapsed() > OPENING {
                            return explain(running, "can't be reached by the Spotify app");
                        }
                        let interface = self.site.interface;
                        search = Some(tokio::spawn(find_door(interface, session.control)));
                    }
                    let (now, quiet) = (Instant::now(), session.quiet_for());
                    if restart && quiet > CHECK {
                        return Over::Restart;
                    }
                    if now >= next_update && quiet > QUIET && update.is_none() {
                        next_update = now + FRESH;
                        let ours = tag.map(str::to_string);
                        update = Some(tokio::spawn(async move {
                            let current = download::open().await.ok().and_then(|d| d.tag);
                            current.is_some() && current != ours
                        }));
                    }
                    if now >= save_at && saving.is_none() {
                        save_at = now + SAVE_EVERY;
                        saving = Some(tokio::spawn(settled_login(room.data())));
                    }
                    if session.door.is_none() {
                        check.reset_after(HURRY);
                    }
                }
            }
            while let Some(message) = session.say.pop_front() {
                let sent = socket.send(Message::text(message.to_string()));
                if !matches!(timeout(CHECK, sent).await, Ok(Ok(()))) {
                    return explain(running, "stopped listening");
                }
            }
        }
    }

    /// The first login after a start sometimes fails, and Soloist never tries again by itself.
    /// Starting it again usually helps. If it doesn't, it stays up, because choosing the speaker
    /// in the app puts it right.
    fn was_refused(&mut self, running: &Running, started: Instant) -> bool {
        let failed = running.clue() == Some(Clue::LoginFailed);
        if !failed || self.refused >= 2 || started.elapsed() < SETTLE {
            return false;
        }
        self.refused += 1;
        true
    }

    fn beat(&self) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        if let Some(health) = &self.health {
            health.beat(now.unwrap_or_default().as_secs());
        }
    }
}

/// Puts what Soloist said last into the log and draws conclusions from it.
fn explain(running: &Running, what: &'static str) -> Over {
    for line in running.notes().lines() {
        if system::LOG.take() {
            warn!("Soloist: {line}");
        }
    }
    match (running.clue(), running.has_ended()) {
        (Some(Clue::Key), _) => Over::Break(Break::Trouble(Trouble::Key)),
        (_, Some(end)) => Over::Ended(end),
        _ => Over::Stuck(what),
    }
}

/// Where Spotify apps can reach Soloist.
#[derive(Clone, Copy, PartialEq)]
struct Door {
    address: Ipv4Addr,
    port: u16,
}

/// What is known about Spotify while Soloist runs.
struct Session {
    playback: Playback,
    volume: Volume,
    focus: Focus,
    sound: Arc<Sound>,
    since: Instant,
    /// Messages for Soloist, sent as soon as possible.
    say: VecDeque<serde_json::Value>,
    /// The dashboards should hear about it.
    changed: bool,
    was_playing: bool,
    last_music: Instant,
    /// Sound received by then, to notice when no more comes.
    received: (u64, Instant),
    asked_again: bool,
    suspended: bool,
    /// Soloist's port for Encore.
    control: u16,
    door: Option<Door>,
    /// How long there hasn't been one, not counting time without a network.
    without_door: Instant,
    interface: &'static CStr,
}

impl Session {
    fn new(
        links: &Links,
        sound: Arc<Sound>,
        volume: u8,
        control: u16,
        interface: &'static CStr,
    ) -> Session {
        let now = Instant::now();
        let mut s = Session {
            playback: Playback::default(),
            volume: Volume::new(volume),
            focus: Focus::default(),
            sound,
            since: now,
            say: VecDeque::new(),
            changed: true,
            was_playing: false,
            last_music: now,
            received: (0, now),
            asked_again: false,
            suspended: *links.suspend.borrow(),
            control,
            door: None,
            without_door: now,
            interface,
        };
        s.volume.repeat();
        s
    }

    fn event(&mut self, event: Event, links: &Links) {
        if let Event::Error { message } = &event {
            if system::LOG.take() {
                let about = system::gist(message);
                warn!("Spotify: Soloist reports a problem with {about}");
            }
        }
        let effect = self.playback.apply(event);
        if effect.ask {
            self.say.push_back(api::get_state());
        }
        if let Some(level) = effect.volume {
            if let Some(level) = self.volume.spotify_reported(level, self.since.elapsed()) {
                (links.set_volume)(level);
                self.changed = true;
            }
        }
        if effect.changed {
            self.changed = true;
            self.report(links); // at once, so that buttons feel right
        }
    }

    fn action(&mut self, action: SpotifyAction, links: &Links) {
        let action = match action {
            SpotifyAction::SetVolume { level } => return (links.set_volume)(level.min(100)),
            SpotifyAction::PlayPause if self.playback.is_playing() => SpotifyAction::Pause,
            SpotifyAction::PlayPause if links.bluetooth.is_active() => {
                return pause_phone(links); // the button stops whatever plays
            }
            SpotifyAction::PlayPause => SpotifyAction::Play,
            other => other,
        };
        if !self.suspended {
            self.say.extend(api::commands(&action));
        }
    }

    fn report(&mut self, links: &Links) {
        self.changed = false;
        let status = self.playback.status(wall_clock(), self.volume.speaker());
        links.screen.status(status);
        let playing = self.playback.is_playing();
        if playing != self.was_playing {
            self.was_playing = playing;
            let source = "spotify".to_string();
            let _ = links.group.try_send(if playing {
                GroupCmd::LocalAudioStarted { source }
            } else {
                GroupCmd::LocalAudioStopped { source }
            });
        }
    }

    fn tick(&mut self, links: &Links) {
        let now = Now {
            spotify: self.playback.is_playing(),
            bluetooth: links.bluetooth.is_active(),
            voice: links.voice.is_active(),
        };
        for order in self.focus.look(now, self.since.elapsed()) {
            match order {
                Order::PauseSpotify => self.say.extend(api::commands(&SpotifyAction::Pause)),
                Order::ResumeSpotify => self.say.extend(api::commands(&SpotifyAction::Play)),
                Order::SilenceBluetooth(on) => links.bluetooth.set_paused(on),
                Order::PauseBluetooth => pause_phone(links),
            }
        }
        if let Some(level) = self.volume.due(self.since.elapsed()) {
            self.say.push_back(api::set_volume(level));
        }
        if self.changed {
            self.report(links);
        }
    }

    fn quiet_for(&mut self) -> Duration {
        if self.playback.is_playing() || self.sound.is_playing() {
            self.last_music = Instant::now();
        }
        self.last_music.elapsed()
    }

    /// Whether the way in for Spotify apps has to be looked for, at first or after the speaker
    /// has moved to another network.
    fn needs_door(&mut self) -> bool {
        let Some(address) = address_on(self.interface) else {
            self.without_door = Instant::now(); // no network, no door, and nobody's fault
            return false;
        };
        let open = self
            .door
            .is_some_and(|d| d.address == address && open_ports().contains(&d.port));
        if open {
            self.without_door = Instant::now();
        }
        !open
    }

    /// Notices when Soloist says that it plays while nothing comes. Returns what is wrong.
    fn look_closer(&mut self, links: &Links) -> Option<&'static str> {
        if self.suspended && self.playback.is_playing() {
            self.say.push_back(api::give_up_device());
        }
        let received = self.sound.received();
        // While another sound has its turn, Soloist can't send any more either.
        let expected = self.playback.claims_sound() && !links.music.is_waiting();
        if !expected || received != self.received.0 {
            self.received = (received, Instant::now());
            self.asked_again = false;
            return None;
        }
        let silent = self.received.1.elapsed();
        if silent > SILENT / 2 && !std::mem::replace(&mut self.asked_again, true) {
            self.say.push_back(api::get_state());
        }
        (silent > SILENT).then_some("says that it plays but sends no sound")
    }

    /// Other speakers of the group shouldn't wait for more.
    fn end(&mut self, links: &Links) {
        if std::mem::take(&mut self.was_playing) {
            let source = "spotify".into();
            let _ = links.group.try_send(GroupCmd::LocalAudioStopped { source });
        }
    }
}

fn pause_phone(links: &Links) {
    let key = "pause".into();
    let _ = links.phone.try_send(BtAction::Transport { key });
}

/// The result of a task that may not be running.
async fn result<T>(task: &mut Option<JoinHandle<T>>) -> Result<T, tokio::task::JoinError> {
    match task {
        Some(task) => task.await,
        None => std::future::pending().await,
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    spawn_blocking(work)
        .await
        .unwrap_or_else(|e| Err(io::Error::other(e)))
}

fn wall_clock() -> f64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_secs_f64() * 1000.0
}

fn free_memory() -> u64 {
    system::free_memory(&std::fs::read_to_string("/proc/meminfo").unwrap_or_default())
}

/// The speaker's own address on a network.
fn address_on(interface: &CStr) -> Option<Ipv4Addr> {
    let all = room::interfaces().ok()?.into_iter();
    let mut here = all.filter(|(name, _)| **name == *interface);
    here.find_map(|(_, address)| match address {
        IpAddr::V4(address) => Some(address),
        IpAddr::V6(_) => None,
    })
}

/// Downloads and unpacks Soloist at the same time.
async fn fetch(room: Arc<Room>, screen: Arc<Screen>) -> Result<Option<String>, String> {
    let download = download::open().await.map_err(|e| e.to_string())?;
    let tag = download.tag.clone();
    let (to, pieces) = download::pipe();
    let unpack = spawn_blocking(move || room.add_soloist(pieces));
    let progress = |percent| {
        screen.setup(|s| {
            s.percent = percent;
            s.trouble = None;
        })
    };
    let ((), unpacked) = tokio::join!(download.pump(to, progress), unpack);
    match unpacked {
        Ok(Ok(())) => Ok(tag),
        Ok(Err(e)) => Err(e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

fn open_ports() -> Vec<u16> {
    let tables = room::tcp_tables().unwrap_or_default();
    tables
        .iter()
        .flat_map(|table| system::listening_ports(table, UID))
        .collect()
}

/// The login, once Soloist has finished writing it. Two equal looks in a row mean that it has.
async fn settled_login(folder: PathBuf) -> io::Result<Login> {
    let mut before = None;
    for _ in 0..10 {
        let at = folder.clone();
        let now = blocking(move || Login::collect(&at)).await?;
        if before.as_ref() == Some(&now) {
            return Ok(now);
        }
        before = Some(now);
        sleep(Duration::from_millis(300)).await;
    }
    Err(io::Error::other("it keeps changing"))
}

/// Waits for Soloist's control port and connects to it. `None` if that never happens.
async fn connect(data: PathBuf, running: &Running) -> Option<(u16, Socket)> {
    let file = data.join("ws.port");
    let until = Instant::now() + OPENING;
    while Instant::now() < until && running.has_ended().is_none() {
        sleep(TICK).await;
        let port = login::read_small(&file).and_then(|p| p.parse().ok());
        // The file may be from the last run, so the port has to be Soloist's, now.
        let Some(port) = port.filter(|p| open_ports().contains(p)) else {
            continue;
        };
        let Ok(tcp) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await else {
            continue;
        };
        let limits = WebSocketConfig::default()
            .max_message_size(Some(1 << 20))
            .max_frame_size(Some(1 << 20));
        let address = format!("ws://127.0.0.1:{port}/");
        let hello = tokio_tungstenite::client_async_with_config(address, tcp, Some(limits));
        match timeout(CHECK, hello).await {
            Ok(Ok((socket, _))) => return Some((port, socket)),
            Ok(Err(e)) => warn!("Spotify: Soloist's control port: {e}"),
            Err(_) => warn!("Spotify: Soloist's control port doesn't answer"),
        }
    }
    None
}

/// Finds the port on which Soloist talks to the Spotify apps. It picks a new one at every start.
async fn find_door(interface: &CStr, control: u16) -> Option<Door> {
    let address = address_on(interface)?;
    for port in open_ports() {
        if port != control && matches!(timeout(CHECK, greets(address, port)).await, Ok(Ok(true))) {
            return Some(Door { address, port });
        }
    }
    None
}

/// Asks the way a Spotify app does.
async fn greets(address: Ipv4Addr, port: u16) -> io::Result<bool> {
    let mut tcp = TcpStream::connect((address, port)).await?;
    let question = format!(
        "GET /zc?action=getInfo HTTP/1.1\r\nHost: {address}:{port}\r\nConnection: close\r\n\r\n"
    );
    tcp.write_all(question.as_bytes()).await?;
    let mut answer = Vec::new();
    tcp.take(16 * 1024).read_to_end(&mut answer).await?;
    let answer = String::from_utf8_lossy(&answer);
    Ok(answer.starts_with("HTTP/1.1 200") && answer.contains("deviceID"))
}

#[async_trait::async_trait]
impl Subsystem for SpotifySubsystem {
    fn name(&self) -> &'static str {
        "spotify"
    }

    async fn run(&mut self, mut ctx: SubsystemContext) -> Result<()> {
        ctx.health.set_state(SubsystemState::Running);
        self.health = Some(ctx.health.clone());
        login::remove_librespot_login(Path::new(self.site.folder));
        loop {
            let settings = self.links.settings.borrow_and_update().clone();
            let name = settings.name().to_string();
            self.links.screen.setup(|s| s.name = name);
            let rest = std::future::pending::<()>();
            let end = if !settings.enabled {
                self.show(Stage::Off, None);
                self.during(&mut ctx.shutdown, rest).await.err()
            } else if self.site.libraries.is_empty() {
                Some(Break::Trouble(Trouble::NotIncluded))
            } else if self.safe.login().is_none() {
                self.show(Stage::NeedsKey, None);
                self.during(&mut ctx.shutdown, rest).await.err()
            } else {
                Some(self.live(&mut ctx.shutdown).await)
            };
            let end = match end {
                Some(Break::Trouble(what)) => {
                    warn!("Spotify: stopped: {what:?}");
                    self.show(Stage::Stopped, Some(what));
                    let pause = sleep(RETRY_TROUBLE);
                    self.during(&mut ctx.shutdown, pause).await.err()
                }
                other => other,
            };
            if end == Some(Break::Shutdown) {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
#[path = "life_tests.rs"]
mod tests;
