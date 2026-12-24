//! Soloist's whole life on Linux, with a stand-in for Soloist (`examples/pretend_soloist.rs`) and
//! for everything around it. It takes root to lock a program in, so run them with
//! `make test-spotify`.

use super::super::archive::tests::{plain, tgz};
use super::super::login::Key;
use super::super::room::processes;
use super::super::room::tests::libraries_for;
use super::super::screen::Shown;
use super::*;
use crate::audio::mixer::{mix, MixerSlot};
use crate::audio::{MIXER_RATE, PERIOD_FRAMES};
use crate::group::GroupCmd;
use crate::plugin::desk::{Asker, Desk, Referee};
use crate::plugin::settings::tests::Scratch;
use crate::plugin::Volume;
use crate::subsystem::{Subsystem, SubsystemContext, SubsystemHealth};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::{Mutex, OnceLock};
use tokio::sync::{broadcast, oneshot};

static FETCHED: AtomicU32 = AtomicU32::new(0);
static OFFLINE: AtomicBool = AtomicBool::new(false);
/// The next download breaks off halfway.
static CUT: AtomicBool = AtomicBool::new(false);

/// What `cargo test` built next to this program.
fn built() -> PathBuf {
    let me = std::env::current_exe().unwrap();
    me.parent().unwrap().to_path_buf()
}

/// The stand-in for Soloist. It may have to come from another build: on ARM, this program is made
/// for musl like Encore, and that one for glibc like the real one.
fn soloist() -> PathBuf {
    let here = || built().with_file_name("examples").join("pretend_soloist");
    std::env::var_os("ENCORE_TEST_SOLOIST").map_or_else(here, PathBuf::from)
}

fn fetch_here(room: Arc<Room>, screen: Arc<Screen>) -> Fetched {
    static ARCHIVE: OnceLock<Vec<u8>> = OnceLock::new();
    Box::pin(async move {
        FETCHED.fetch_add(1, SeqCst);
        if OFFLINE.load(SeqCst) {
            return Err("no connection".to_string());
        }
        screen.change(|s| s.percent = 50);
        let unpack = move || {
            let archive = ARCHIVE.get_or_init(|| {
                let program = std::fs::read(soloist()).unwrap();
                tgz(&[plain("soloist", &program), plain("CHANGELOG.md", b"-")])
            });
            let part = if CUT.swap(false, SeqCst) {
                &archive[..archive.len() / 2]
            } else {
                &archive[..]
            };
            room.add_soloist(part).map_err(|e| e.to_string())
        };
        spawn_blocking(unpack).await.unwrap()?;
        Ok(Some("v1".to_string()))
    })
}

fn site(name: &str) -> Site {
    static LIBRARIES: OnceLock<Vec<u8>> = OnceLock::new();
    let libraries = LIBRARIES.get_or_init(|| match std::env::var_os("ENCORE_TEST_RUNTIME") {
        Some(pack) => std::fs::read(pack).unwrap(),
        None => {
            let pulse = built().join("libencore_pulse.so");
            libraries_for(&soloist(), &[("libpulse.so.0", &pulse)])
        }
    });
    let folder = format!("/run/encore-test-login-{name}");
    let _ = std::fs::remove_dir_all(&folder);
    Site {
        room: "/run/encore-test-life",
        folder: Box::leak(folder.into_boxed_str()),
        libraries,
        interface: c"lo",
        fetch: fetch_here,
        pauses: &[0, 0, 1],
    }
}

/// Everything around Soloist.
struct House {
    site: Site,
    screen: Arc<Screen>,
    desk: Arc<Desk>,
    file: Scratch,
    setup: mpsc::Sender<SetupRequest>,
    volume: watch::Sender<u8>,
    wanted_volume: Arc<Mutex<Vec<u8>>>,
    following: watch::Sender<bool>,
    zone: watch::Sender<Zone>,
    network: mpsc::Receiver<NetworkCmd>,
    group: mpsc::Receiver<GroupCmd>,
    /// Someone's phone that is connected over Bluetooth.
    phone: Plug,
    voice: Arc<MixerSlot>,
    /// Frames of Soloist's tone that were heard, and whether anything else was heard with it.
    heard: Arc<AtomicU32>,
    door: Option<(u16, String)>,
    stop: broadcast::Sender<()>,
    life: JoinHandle<()>,
    quiet: Arc<AtomicBool>,
}

async fn until<T>(what: &str, seconds: u64, mut look: impl FnMut() -> Option<T>) -> T {
    let limit = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < limit, "waited in vain: {what}");
        sleep(Duration::from_millis(20)).await;
    }
}

impl House {
    fn new(site: Site) -> House {
        // Shown when a test fails.
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let slots = [(); 3].map(|()| MixerSlot::new());
        let [music, bluetooth, voice] = slots.clone();
        voice.set_voice(true);
        let file = Scratch::new(site.room.rsplit('/').next().unwrap());
        let (group_tx, group) = mpsc::channel(64);
        let (following, following_rx) = watch::channel(false);
        let (volume, level) = watch::channel(30);
        let wanted_volume = Arc::new(Mutex::new(Vec::new()));
        let wanted = wanted_volume.clone();
        let desk = Desk::open(
            file.0.clone(),
            broadcast::channel(64).0,
            group_tx,
            following_rx,
            Volume {
                level,
                here: Arc::new(move |v| wanted.lock().unwrap().push(v)),
                elsewhere: Arc::new(|_| {}),
            },
            |_| false,
        );
        let (setup, setup_rx) = mpsc::channel(4);
        let (network_tx, network) = mpsc::channel(64);
        let (zone, zone_rx) = watch::channel(Zone::Alone);
        let links = Links {
            setup: setup_rx,
            settings: file.0.follow(Settings::from),
            zone: zone_rx,
            network: network_tx,
        };
        let mut screen = None;
        let mut runner = desk.join(&CARD, music).runner(|plug| {
            let spotify = Spotify::at(site, plug, links);
            screen = Some(spotify.screen.clone());
            spotify
        });
        let phone = desk.join(&crate::bluetooth::CARD, bluetooth);
        let (stop, shutdown) = broadcast::channel(1);
        let context = |shutdown| SubsystemContext {
            name: "spotify",
            shutdown,
            health: Arc::new(SubsystemHealth::new()),
        };
        let (ctx, ctx_referee) = (context(shutdown), context(stop.subscribe()));
        let life = tokio::spawn(async move { runner.run(ctx).await.unwrap() });
        let mut referee = Referee {
            desk: desk.clone(),
            voice: voice.clone(),
        };
        tokio::spawn(async move { referee.run(ctx_referee).await });
        let (heard, quiet) = (
            Arc::new(AtomicU32::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let (count, end) = (heard.clone(), quiet.clone());
        std::thread::spawn(move || {
            let period = Duration::from_secs(1) * PERIOD_FRAMES / MIXER_RATE;
            let mut due = Instant::now();
            while !end.load(SeqCst) {
                let mut out = [0; PERIOD_FRAMES as usize * 2];
                mix(&slots, 0, &mut out);
                count.fetch_add(
                    out.iter().filter(|s| **s > 1 << 29).count() as u32 / 2,
                    SeqCst,
                );
                due += period;
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
            }
        });
        House {
            site,
            screen: screen.unwrap(),
            desk,
            file,
            setup,
            volume,
            wanted_volume,
            following,
            zone,
            network,
            group,
            phone,
            voice,
            heard,
            door: None,
            stop,
            life,
            quiet,
        }
    }

    fn shown(&self) -> Shown {
        self.screen.shown()
    }

    fn press(&self) {
        self.desk.press();
    }

    fn order(&self, order: Order) {
        self.desk.order(Some(CARD.id), order, Asker::Person);
    }

    /// The phone starts to play, or stops.
    fn phone_plays(&self, is_playing: bool) {
        if is_playing {
            sound(&self.phone.sound, 100);
        }
        self.phone.sound.set_active(is_playing);
        self.phone.show.playing(Playing {
            is_playing,
            ..Default::default()
        });
    }

    async fn stage(&self, stage: Stage, trouble: Option<Trouble>) {
        let limit = Instant::now() + Duration::from_secs(30);
        loop {
            let s = self.shown();
            if s.stage == stage && s.trouble == trouble {
                return;
            }
            assert!(
                Instant::now() < limit,
                "{s:?} instead of {stage:?} {trouble:?}"
            );
            sleep(Duration::from_millis(20)).await;
        }
    }

    fn switch(&self, on: bool) {
        self.file.0.change(|c| c.spotify.enabled = on).unwrap();
    }

    async fn use_key(&self, key: &str) {
        let (tx, rx) = oneshot::channel();
        let request = SetupRequest::UseKey(Key::new(key).unwrap(), tx);
        self.setup.send(request).await.unwrap();
        assert_eq!(rx.await.unwrap(), Ok(()));
    }

    async fn playing(&self, playing: bool) {
        let is = || (self.shown().playing.is_playing == playing).then_some(());
        until(&format!("playing: {playing}"), 10, is).await;
    }

    async fn hears_music(&self) {
        let before = self.heard.load(SeqCst);
        let enough = || (self.heard.load(SeqCst) > before + 24_000).then_some(());
        until("half a second of music", 10, enough).await;
    }

    /// Waits until the speaker is announced as `name`.
    async fn announced(&mut self, name: &str) -> u16 {
        let network = &mut self.network;
        let door = &mut self.door;
        let look = || {
            while let Ok(NetworkCmd::Announce(kind, service)) = network.try_recv() {
                assert_eq!(kind, ANNOUNCED_AS);
                *door = service.map(|s| (s.port, s.instance_name));
            }
            door.clone().filter(|(_, n)| n == name).map(|(p, _)| p)
        };
        until(&format!("announced as {name}"), 30, look).await
    }

    async fn group_heard(&mut self, playing: bool) {
        let group = &mut self.group;
        let look = || match group.try_recv() {
            Ok(GroupCmd::LocalAudioStarted { .. }) if playing => Some(()),
            Ok(GroupCmd::LocalAudioStopped { .. }) if !playing => Some(()),
            Ok(other) => panic!("the group was told {other:?}"),
            Err(_) => None,
        };
        until("news for the group", 5, look).await;
    }

    async fn leave(self) -> Site {
        let _ = self.stop.send(());
        let ended = timeout(Duration::from_secs(5), self.life).await;
        ended.expect("doesn't stop in time").unwrap();
        self.quiet.store(true, SeqCst);
        assert!(!Path::new(self.site.room).exists() && processes().unwrap().is_empty());
        self.site
    }
}

/// A Spotify app on the network.
fn app(port: u16, request: &str) -> String {
    let mut link = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let request = format!("{request} HTTP/1.1\r\nHost: x\r\n\r\n");
    link.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    link.read_to_string(&mut answer).unwrap();
    answer
}

fn choose_speaker(port: u16) {
    assert!(app(port, "GET /zc?action=getInfo").contains("Encore"));
    assert!(app(port, "POST /zc?action=addUser").contains("200 OK"));
}

/// Something that plays without a pause for as long as `periods` last.
fn sound(slot: &MixerSlot, periods: usize) {
    let samples = vec![7; PERIOD_FRAMES as usize * 2 * periods];
    slot.set_active(true);
    assert_eq!(slot.push(&samples), samples.len());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs root"]
async fn from_a_key_to_music_and_out_again() {
    let before = FETCHED.load(SeqCst);
    let fetched = || FETCHED.load(SeqCst) - before;
    let mut h = House::new(site("music"));
    h.stage(Stage::NeedsKey, None).await;
    h.phone_plays(true);
    h.group_heard(true).await;
    sleep(TICK * 3).await;
    h.press();
    assert_eq!(h.phone.orders.try_recv(), Ok(Order::Pause));
    h.phone_plays(false);
    h.group_heard(false).await;
    assert!(
        !Path::new(h.site.room).exists(),
        "nothing runs without a key"
    );
    h.use_key("spak_good").await;
    h.stage(Stage::Ready, None).await;
    assert_eq!(h.shown().name, "Encore");
    let greeting = h.desk.greeting();
    assert!(greeting[0].contains("Soloist 2.1.0.999"), "{greeting:?}");
    let door = h.announced("Encore").await;
    assert!(!h.shown().signed_in);

    choose_speaker(door);
    h.playing(true).await;
    h.group_heard(true).await;
    h.hears_music().await;
    let shown = h.shown();
    let can = shown.playing.can;
    assert!(shown.signed_in && can.pause && !can.shuffle);
    assert_eq!(shown.playing.track.unwrap().title, "Song 1");

    let ws = std::fs::read_to_string(Path::new(h.site.room).join("rw/data/ws.port")).unwrap();
    let (mut other, _) = tokio_tungstenite::client_async(
        format!("ws://127.0.0.1:{ws}/"),
        TcpStream::connect(("127.0.0.1", ws.parse().unwrap()))
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    // The ring tells Spotify, and doesn't hear its own echo.
    h.volume.send(55).unwrap();
    let told = async {
        while let Some(Ok(message)) = other.next().await {
            if message.to_string().contains("volume_changed") {
                break;
            }
        }
    };
    timeout(Duration::from_secs(5), told)
        .await
        .expect("the ring's volume");
    sleep(Duration::from_millis(500)).await;
    assert!(h.wanted_volume.lock().unwrap().is_empty());
    // The app's slider arrives at the ring.
    let slider = Message::text(api::set_volume(20).to_string());
    other.send(slider).await.unwrap();
    until("the app's volume", 5, || {
        (h.wanted_volume.lock().unwrap().last() == Some(&20)).then_some(())
    })
    .await;
    h.volume.send(20).unwrap();

    h.order(Order::Next);
    let title = || h.shown().playing.track.filter(|t| t.title == "Song 2");
    until("the next song", 5, title).await;
    h.press();
    h.playing(false).await;
    h.group_heard(false).await;
    h.press();
    h.playing(true).await;
    h.group_heard(true).await;
    h.hears_music().await;

    // The assistant answers: Spotify steps aside for as long as it takes.
    sound(&h.voice, 100);
    h.playing(false).await;
    sleep(Duration::from_millis(700)).await;
    h.voice.set_active(false);
    h.playing(true).await;
    h.hears_music().await;

    // A phone starts to play: it takes over.
    h.phone_plays(true);
    h.playing(false).await;
    sleep(Duration::from_millis(700)).await;
    h.phone_plays(false);
    sleep(Duration::from_millis(1500)).await;
    let barges_in = h.shown().playing.is_playing;
    assert!(!barges_in, "Spotify stays quiet afterwards");
    assert!(h.phone.orders.try_recv().is_err());

    // Soloist dies.
    let running = processes().unwrap();
    assert_eq!(running.len(), 1);
    unsafe { libc::kill(running[0], libc::SIGKILL) };
    until("it is gone from the app", 10, || {
        matches!(h.network.try_recv(), Ok(NetworkCmd::Announce(_, None))).then_some(())
    })
    .await;
    h.door = None;
    let door = h.announced("Encore").await;
    h.stage(Stage::Ready, None).await;
    until("it still knows who it belongs to", 5, || {
        h.shown().signed_in.then_some(())
    })
    .await;
    assert_eq!(fetched(), 1, "the program was still there");

    // Another speaker of the group takes the lead.
    choose_speaker(door);
    h.playing(true).await;
    h.following.send(true).unwrap();
    h.playing(false).await;
    h.order(Order::Play);
    sleep(Duration::from_millis(500)).await;
    assert!(!h.shown().playing.is_playing);
    h.following.send(false).unwrap();

    // The speaker restarts. Only the login has been kept, and nobody else can read it.
    let site = h.leave().await;
    let folder = Path::new(site.folder);
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let files: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|f| f.unwrap().path())
        .collect();
    assert_eq!(
        (mode(folder), files.len(), mode(&files[0])),
        (0o700, 1, 0o600)
    );
    let size = std::fs::metadata(&files[0]).unwrap().len();
    assert!(size < 1000, "{size} bytes: more than a login");

    let mut h = House::new(site);
    h.announced("Encore").await;
    until("signed in", 5, || h.shown().signed_in.then_some(())).await;
    assert_eq!(fetched(), 2, "fetched again, because it lives in RAM");

    // A new name takes effect once it is quiet.
    h.file
        .0
        .change(|c| c.device.name = "Kitchen".into())
        .unwrap();
    h.announced("Kitchen").await;

    // It joins a group, first as the one who stands for all of them.
    h.zone.send(Zone::Group("Downstairs".into())).unwrap();
    h.announced("Downstairs").await;
    let soloist = processes().unwrap();
    h.zone.send(Zone::Hidden).unwrap();
    until("it is gone from the app", 10, || {
        matches!(h.network.try_recv(), Ok(NetworkCmd::Announce(_, None))).then_some(())
    })
    .await;
    assert_eq!(processes().unwrap(), soloist, "that takes no restart");
    h.door = None;
    h.zone.send(Zone::Alone).unwrap();
    h.announced("Kitchen").await;

    // Switched off, and on again.
    h.switch(false);
    until("nothing is left of it", 10, || {
        (!Path::new(h.site.room).exists() && processes().unwrap().is_empty()).then_some(())
    })
    .await;
    let off = || {
        let mut greeting = h.desk.greeting().into_iter();
        greeting.find(|message| message.contains("Spotify is off"))
    };
    until("the dashboard says so", 5, off).await;
    // A new key doesn't start anything by itself.
    h.use_key("spak_good").await;
    sleep(Duration::from_millis(300)).await;
    assert!(!Path::new(h.site.room).exists());
    h.switch(true);
    h.stage(Stage::Ready, None).await;

    // Out of the house.
    let (tx, rx) = oneshot::channel();
    h.setup.send(SetupRequest::Forget(tx)).await.unwrap();
    assert_eq!(rx.await.unwrap(), Ok(()));
    h.stage(Stage::NeedsKey, None).await;
    let left = std::fs::read_dir(h.site.folder).map_or(0, |d| d.count());
    assert_eq!(left, 0, "key and login are gone");
    h.leave().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs root"]
async fn whatever_goes_wrong_has_a_way_out() {
    let mut h = House::new(site("trouble"));

    // No internet.
    OFFLINE.store(true, SeqCst);
    h.use_key("spak_wrong").await;
    h.stage(Stage::Downloading, Some(Trouble::Download)).await;
    // It comes back, but breaks down in the middle of the download. The speaker tries again.
    CUT.store(true, SeqCst);
    OFFLINE.store(false, SeqCst);
    h.order(Order::Retry);
    until("the download breaks off", 10, || {
        (!CUT.load(SeqCst)).then_some(())
    })
    .await;
    h.stage(Stage::Ready, None).await;
    let fetched = FETCHED.load(SeqCst);

    // The key turns out to be wrong when someone chooses the speaker.
    let door = h.announced("Encore").await;
    choose_speaker(door);
    h.stage(Stage::Stopped, Some(Trouble::Key)).await;
    assert!(processes().unwrap().is_empty());
    h.use_key("spak_good").await;
    h.stage(Stage::Ready, None).await;
    assert_eq!(FETCHED.load(SeqCst), fetched, "only the key was wrong");

    // It never gets going.
    h.use_key("spak_broken").await;
    h.stage(Stage::Stopped, Some(Trouble::KeepsStopping)).await;
    assert!(!Path::new(h.site.room).exists(), "the memory is free again");
    // A version that has expired although it is new: the clock must be wrong.
    h.use_key("spak_expired").await;
    h.stage(Stage::Stopped, Some(Trouble::Other)).await;

    // It says that it plays, but doesn't.
    h.use_key("spak_mute").await;
    h.stage(Stage::Ready, None).await;
    h.door = None;
    let door = h.announced("Encore").await;
    choose_speaker(door);
    h.playing(true).await;
    h.stage(Stage::Starting, None).await;
    h.use_key("spak_good").await;
    h.stage(Stage::Ready, None).await;

    // Someone turns the speaker off in the middle of a start.
    h.use_key("spak_good").await;
    sleep(Duration::from_millis(150)).await;
    h.leave().await;
}

/// Everything that runs as Soloist's user, found in another way than Encore does it.
fn anyone() -> usize {
    let user = format!("\nUid:\t{UID}\t");
    let runs = |p: PathBuf| {
        let status = std::fs::read(p.join("status")).unwrap_or_default();
        String::from_utf8_lossy(&status).contains(&user)
    };
    let all = std::fs::read_dir("/proc").unwrap().flatten();
    all.filter(|p| runs(p.path())).count()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs root"]
async fn a_hostile_player_gets_nowhere() {
    let mut h = House::new(site("hostile"));

    // It hides, and multiplies.
    h.use_key("spak_ghost").await;
    h.announced("Encore").await;
    until("ghosts", 5, || (anyone() > 5).then_some(())).await;
    h.door = None;
    h.use_key("spak_good").await;
    h.announced("Encore").await;
    // One look isn't enough to see something that keeps changing its number.
    for _ in 0..100 {
        assert_eq!(anyone(), 1, "only the new one is left");
        sleep(Duration::from_millis(5)).await;
    }

    // It tries to get into something else that runs on this speaker, and ignores being asked to
    // stop. Once while it plays, and once before Encore even has a connection to it.
    for how in ["spak_burglar", "spak_early_burglar"] {
        let (port, visitor) = service();
        h.use_key(&format!("{how}_{port}")).await;
        until("a new start", 10, || {
            (h.shown().stage != Stage::Stopped).then_some(())
        })
        .await;
        h.stage(Stage::Stopped, Some(Trouble::Other)).await;
        assert_eq!(anyone(), 0);
        let stayed = visitor.join().unwrap();
        assert!(stayed < Duration::from_secs(1), "{how} had {stayed:?}");
    }

    // Everyone else may come in, from here and from outside. Only whoever gets a port that somebody has
    // just used is turned away, because nobody knows any more who that was.
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let friend_comes_in = || {
        let _friend = std::net::TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let (_link, from) = server.accept().unwrap();
        room::is_welcome(from)
    };
    assert!((0..3).any(|_| friend_comes_in()));
    assert!(room::is_welcome("192.0.2.7:50000".parse().unwrap()));

    // Encore ends at the same moment.
    let (port, visitor) = service();
    h.use_key(&format!("spak_early_burglar_{port}")).await;
    visitor.join().unwrap();
    h.leave().await;
}

/// Something else that runs on this speaker. Tells how long its only visitor could stay.
fn service() -> (u16, std::thread::JoinHandle<Duration>) {
    let service = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = service.local_addr().unwrap().port();
    let visitor = std::thread::spawn(move || {
        let (mut link, from) = service.accept().unwrap();
        let (since, welcome) = (Instant::now(), room::is_welcome(from));
        let _ = link.read(&mut [0]);
        let stayed = since.elapsed();
        assert!(!welcome, "Encore's own servers would have turned it away");
        assert!(!room::is_welcome(from), "and still do when it is gone");
        stayed
    });
    (port, visitor)
}
