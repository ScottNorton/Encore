//! The socket Soloist's sound comes in through.
//!
//! It lives inside Soloist's locked folder, where `encore-pulse` finds it. Only Soloist's own
//! user may connect, and what it sends is treated as untrusted: a client that breaks the rules
//! is cut off, and nothing it sends can take up more than a few megabytes.

use super::deck::{Decks, Misbehaved};
use super::system::LOG;
use crate::audio::mixer::MixerSlot;
use encore_audio_link::wire::{Inbox, ToEncore};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

/// More streams than Soloist ever has open at once.
const MOST_CLIENTS: usize = 4;
/// How often to keep the mixer supplied while something plays, and otherwise to check for a stop.
const BUSY: Duration = Duration::from_millis(10);
const IDLE: Duration = Duration::from_millis(250);
/// Read this much from one client before looking at the others.
const AT_ONCE: usize = 128 * 1024;

/// What the rest of Encore may want to know about the sound.
#[derive(Default)]
pub struct Sound {
    playing: AtomicBool,
    /// Bytes received so far. Standing still while Spotify says it plays means trouble.
    received: AtomicU64,
}

impl Sound {
    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    pub fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }
}

/// Listens until it is dropped.
pub struct Listener {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    /// The same socket as the thread's, to wake it.
    bell: UnixListener,
    thread: Option<JoinHandle<()>>,
    sound: Arc<Sound>,
}

impl Listener {
    /// Accepts sound from processes of `uid` at `path`, and plays it through `slot`.
    pub fn start(path: &Path, uid: u32, slot: Arc<MixerSlot>) -> io::Result<Listener> {
        let _ = std::fs::remove_file(path);
        let socket = UnixListener::bind(path)?;
        socket.set_nonblocking(true)?;
        std::os::unix::fs::chown(path, Some(uid), Some(uid))?;
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        let bell = socket.try_clone()?;
        let (stop, sound) = (Arc::new(AtomicBool::new(false)), Arc::<Sound>::default());
        let mut room = Server {
            socket,
            uid,
            clients: Vec::new(),
            next_key: 0,
            decks: Decks::new(slot),
            start: Instant::now(),
            sound: sound.clone(),
        };
        let stopped = stop.clone();
        let thread = std::thread::Builder::new()
            .name("spotify-sound".into())
            .spawn(move || {
                while !stopped.load(Ordering::Acquire) {
                    room.turn();
                }
            })?;
        Ok(Listener {
            path: path.to_path_buf(),
            stop,
            bell,
            thread: Some(thread),
            sound,
        })
    }

    pub fn sound(&self) -> Arc<Sound> {
        self.sound.clone()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Wakes the thread, so that this doesn't take longer than a moment.
        unsafe { libc::shutdown(self.bell.as_raw_fd(), libc::SHUT_RDWR) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

struct Client {
    key: u32,
    link: UnixStream,
    inbox: Inbox,
    open: bool,
}

struct Server {
    socket: UnixListener,
    uid: u32,
    clients: Vec<Client>,
    next_key: u32,
    decks: Decks<u32>,
    start: Instant,
    sound: Arc<Sound>,
}

impl Server {
    /// Waits for something to happen, for a short while at most, and deals with it.
    fn turn(&mut self) {
        let entry = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut fds = vec![entry(self.socket.as_raw_fd())];
        fds.extend(self.clients.iter().map(|c| entry(c.link.as_raw_fd())));
        let pause = if self.decks.is_busy() { BUSY } else { IDLE };
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, pause.as_millis() as _) };

        let now = self.start.elapsed();
        let mut gone = Vec::new();
        for (client, polled) in self.clients.iter_mut().zip(&fds[1..]) {
            if polled.revents == 0 {
                continue;
            }
            match serve(client, &mut self.decks, &self.sound, now) {
                Ok(true) => {}
                Ok(false) => gone.push(client.key),
                Err(e) => {
                    complain(format_args!("closed a sound connection: {e}"));
                    gone.push(client.key);
                }
            }
        }
        if fds[0].revents != 0 {
            self.accept();
        }
        for (key, report) in self.decks.tick(now) {
            let Some(client) = self.clients.iter().find(|c| c.key == key) else {
                continue;
            };
            let bytes = report.encode();
            let sent = unsafe {
                let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
                let fd = client.link.as_raw_fd();
                libc::send(fd, bytes.as_ptr().cast(), bytes.len(), flags)
            };
            // The library reads at once, so its queue is never full unless it is stuck.
            if sent != bytes.len() as isize {
                gone.push(key);
            }
        }
        for key in gone {
            self.clients.retain(|c| c.key != key);
            self.decks.close(key);
        }
        let playing = self.decks.is_playing();
        self.sound.playing.store(playing, Ordering::Relaxed);
    }

    fn accept(&mut self) {
        let Ok((link, _)) = self.socket.accept() else {
            return;
        };
        match owner(&link) {
            Ok(uid) if uid == self.uid => {}
            other => return complain(format_args!("refused a sound connection from {other:?}")),
        }
        if self.clients.len() >= MOST_CLIENTS || link.set_nonblocking(true).is_err() {
            return complain(format_args!("too many sound connections"));
        }
        self.next_key = self.next_key.wrapping_add(1);
        self.clients.push(Client {
            key: self.next_key,
            link,
            inbox: Inbox::default(),
            open: false,
        });
    }
}

fn complain(what: std::fmt::Arguments) {
    if LOG.take() {
        warn!("Spotify: {what}");
    }
}

/// Takes in what a client sent. `false` when it has hung up.
fn serve(
    client: &mut Client,
    decks: &mut Decks<u32>,
    sound: &Sound,
    now: Duration,
) -> Result<bool, Box<dyn std::error::Error>> {
    let mut buf = [0u8; 16 * 1024];
    let mut left = AT_ONCE;
    while left > 0 {
        let n = match client.link.read(&mut buf) {
            Ok(0) => return Ok(false),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        left = left.saturating_sub(n);
        client.inbox.push(&buf[..n]);
        while let Some(message) = client.inbox.next_for_encore()? {
            match message {
                ToEncore::Open { format, corked } if !client.open => {
                    debug!("Spotify: sound at {} Hz", format.rate);
                    decks.open(client.key, format, corked, now);
                    client.open = true;
                }
                message => {
                    if let ToEncore::Audio(data) = &message {
                        sound
                            .received
                            .fetch_add(data.len() as u64, Ordering::Relaxed);
                    }
                    decks
                        .take(client.key, message, now)
                        .map_err(|Misbehaved(why)| why)?;
                }
            }
        }
    }
    Ok(true)
}

/// The user on the other end, as the kernel knows it.
fn owner(link: &UnixStream) -> io::Result<u32> {
    let mut who: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe {
        libc::getsockopt(
            link.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut who).cast(),
            &mut len,
        )
    };
    if r == 0 {
        Ok(who.uid)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::mixer::mix;
    use crate::audio::{MIXER_RATE, PERIOD_FRAMES};
    use encore_audio_link::wire::Format;
    use encore_pulse::abi::*;
    use encore_pulse::context::*;
    use encore_pulse::mainloop::*;
    use encore_pulse::stream::*;
    use std::ffi::c_void;
    use std::io::Write;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::AtomicU32;

    fn me() -> u32 {
        unsafe { libc::getuid() }
    }

    fn path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("encore-sound-{name}-{}.sock", std::process::id()))
    }

    /// Takes sound from the slot at the speaker's pace and counts the frames that weren't silent.
    struct Speaker {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<u64>>,
    }

    impl Speaker {
        fn new(slot: Arc<MixerSlot>) -> Speaker {
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let thread = std::thread::spawn(move || {
                let period = Duration::from_secs(1) * PERIOD_FRAMES / MIXER_RATE;
                let (mut due, mut frames) = (Instant::now(), 0);
                while !stopped.load(Ordering::Relaxed) {
                    let mut out = [0; PERIOD_FRAMES as usize * 2];
                    mix(std::slice::from_ref(&slot), 0, &mut out);
                    frames += out.chunks(2).filter(|f| f[0] > 1 << 29).count() as u64;
                    due += period;
                    std::thread::sleep(due.saturating_duration_since(Instant::now()));
                }
                frames
            });
            Speaker {
                stop,
                thread: Some(thread),
            }
        }

        fn frames(mut self) -> u64 {
            self.stop.store(true, Ordering::Relaxed);
            self.thread.take().unwrap().join().unwrap()
        }
    }

    static UNDERFLOWS: AtomicU32 = AtomicU32::new(0);
    unsafe extern "C" fn on_underflow(_: *mut pa_stream, _: *mut c_void) {
        UNDERFLOWS.fetch_add(1, Ordering::SeqCst);
    }
    unsafe extern "C" fn on_change<T>(_: *mut T, m: *mut c_void) {
        pa_threaded_mainloop_signal(m.cast(), 0);
    }

    /// The whole way: the library Soloist loads, this listener, and the mixer.
    #[test]
    fn a_track_from_the_library_reaches_the_speaker_in_full() {
        let slot = MixerSlot::new();
        let at = path("whole-way");
        std::env::set_var(encore_audio_link::SOCKET_ENV, &at);
        let listener = Listener::start(&at, me(), slot.clone()).unwrap();
        let speaker = Speaker::new(slot);
        const FRAMES: usize = 60_001;
        unsafe {
            let m = pa_threaded_mainloop_new();
            let c = pa_context_new(pa_threaded_mainloop_get_api(m), null());
            pa_context_set_state_callback(c, Some(on_change), m.cast());
            pa_threaded_mainloop_lock(m);
            pa_threaded_mainloop_start(m);
            assert_eq!(pa_context_connect(c, null(), 0, null()), 0);
            while pa_context_get_state(c) != PA_CONTEXT_READY {
                pa_threaded_mainloop_wait(m);
            }
            let spec = pa_sample_spec {
                format: PA_SAMPLE_FLOAT32LE,
                rate: 44_100,
                channels: 2,
            };
            let s = pa_stream_new(c, null(), &spec, null());
            pa_stream_set_state_callback(s, Some(on_change), m.cast());
            pa_stream_set_underflow_callback(s, Some(on_underflow), null_mut());
            let flags = PA_STREAM_START_CORKED;
            let r = pa_stream_connect_playback(s, null(), null(), flags, null(), null_mut());
            assert_eq!(r, 0);
            while pa_stream_get_state(s) != PA_STREAM_READY {
                pa_threaded_mainloop_wait(m);
            }
            pa_threaded_mainloop_unlock(m);

            // Soloist's way of playing: fill up while paused, start, then top up as room appears.
            let music = 0.5f32.to_le_bytes().repeat(FRAMES * 2);
            let mut rest = &music[..];
            let limit = Instant::now() + Duration::from_secs(15);
            let mut started = false;
            while !rest.is_empty() {
                assert!(Instant::now() < limit, "{} bytes never fitted", rest.len());
                pa_threaded_mainloop_lock(m);
                let n = pa_stream_writable_size(s).min(32 * 1024).min(rest.len());
                if n > 0 {
                    let r = pa_stream_write(s, rest.as_ptr().cast(), n, None, 0, 0);
                    assert_eq!(r, 0);
                    rest = &rest[n..];
                } else if !started {
                    pa_operation_unref(pa_stream_cork(s, 0, None, null_mut()));
                    started = true;
                }
                pa_threaded_mainloop_unlock(m);
                std::thread::sleep(Duration::from_millis(if n > 0 { 0 } else { 5 }));
            }
            while UNDERFLOWS.load(Ordering::SeqCst) == 0 {
                assert!(Instant::now() < limit, "the end never came");
                std::thread::sleep(Duration::from_millis(5));
            }
            pa_threaded_mainloop_lock(m);
            let t = pa_stream_get_timing_info(s).as_ref().unwrap();
            assert_eq!((t.read_index, t.write_index), (480_008, 480_008));
            pa_stream_disconnect(s);
            pa_stream_unref(s);
            pa_context_disconnect(c);
            pa_context_unref(c);
            pa_threaded_mainloop_unlock(m);
            pa_threaded_mainloop_stop(m);
            pa_threaded_mainloop_free(m);
        }
        assert_eq!(UNDERFLOWS.load(Ordering::SeqCst), 1, "no gap on the way");
        assert_eq!(listener.sound().received(), 480_008);
        let expected = FRAMES as u64 * 48_000 / 44_100;
        // The first few periods are quiet, because a stream that was paused fades in.
        let heard = speaker.frames();
        assert!(
            heard <= expected + 60 && heard + 2_048 > expected,
            "{heard} of {expected}"
        );
        drop(listener);
        assert!(!at.exists(), "the socket is gone");
    }

    #[test]
    fn strangers_and_nonsense_are_turned_away() {
        let at = path("strangers");
        let slot = MixerSlot::new();
        let hung_up = |mut link: UnixStream| {
            link.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut rest = Vec::new();
            // Either end of file or "connection reset", depending on what was still unread.
            let r = link.read_to_end(&mut rest);
            assert!(!matches!(&r, Err(e) if e.kind() == io::ErrorKind::WouldBlock));
            rest.len()
        };
        {
            let _listener = Listener::start(&at, me() + 1, slot.clone());
            // Handing the socket to another user needs root, so this half may not run.
            if _listener.is_ok() {
                assert_eq!(hung_up(UnixStream::connect(&at).unwrap()), 0);
            }
        }
        let _listener = Listener::start(&at, me(), slot.clone()).unwrap();
        let mut nonsense = UnixStream::connect(&at).unwrap();
        nonsense.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!(hung_up(nonsense), 0);
        let mut early = UnixStream::connect(&at).unwrap();
        early.write_all(&ToEncore::Cork(true).encode()).unwrap();
        assert_eq!(hung_up(early), 0, "nothing goes before opening");

        // One bad client doesn't take a good one down with it.
        let mut good = UnixStream::connect(&at).unwrap();
        let format = Format {
            rate: 48_000,
            channels: 2,
        };
        let open = ToEncore::Open {
            format,
            corked: true,
        };
        good.write_all(&open.encode()).unwrap();
        good.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut answer = [0; 20];
        good.read_exact(&mut answer).unwrap();
        good.write_all(&open.encode()).unwrap();
        assert_eq!(hung_up(good), 0, "opening twice is an error too");
    }
}
