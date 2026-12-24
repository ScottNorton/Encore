//! Uses the library the way Soloist does, against a stand-in for Encore's end of the socket.

#![cfg(target_os = "linux")]

use encore_audio_link::wire::{Format, Inbox, ToEncore, ToLibrary};
use encore_audio_link::SOCKET_ENV;
use encore_pulse::abi::*;
use encore_pulse::context::*;
use encore_pulse::mainloop::*;
use encore_pulse::misc::*;
use encore_pulse::stream::*;
use std::ffi::{c_int, c_void};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

const CD: pa_sample_spec = pa_sample_spec {
    format: PA_SAMPLE_FLOAT32LE,
    rate: 44_100,
    channels: 2,
};
const FRAME: usize = 8;

/// The tests share one socket path, so they take turns.
fn encore() -> (MutexGuard<'static, ()>, UnixListener) {
    static TURN: Mutex<()> = Mutex::new(());
    static PATH: OnceLock<std::path::PathBuf> = OnceLock::new();
    let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let path = PATH.get_or_init(|| {
        let p = std::env::temp_dir().join(format!("encore-pulse-{}.sock", std::process::id()));
        std::env::set_var(SOCKET_ENV, &p);
        p
    });
    let _ = std::fs::remove_file(path);
    (turn, UnixListener::bind(path).unwrap())
}

/// Encore's end of one stream.
struct Encore {
    link: UnixStream,
    inbox: Inbox,
}

#[derive(Debug, PartialEq)]
enum Got {
    Open(Format, bool),
    Sound(usize),
    Cork(bool),
    Flush(u32),
    Closed,
}

impl Encore {
    fn accept(from: &UnixListener) -> Encore {
        let (link, _) = from.accept().unwrap();
        link.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        Encore {
            link,
            inbox: Inbox::default(),
        }
    }

    fn next(&mut self) -> Got {
        loop {
            if let Some(m) = self.inbox.next_for_encore().unwrap() {
                return match m {
                    ToEncore::Open { format, corked } => Got::Open(format, corked),
                    ToEncore::Audio(d) => Got::Sound(d.len()),
                    ToEncore::Cork(c) => Got::Cork(c),
                    ToEncore::Flush { epoch } => Got::Flush(epoch),
                };
            }
            let mut buf = [0; 65536];
            match self.link.read(&mut buf).expect("the library sent nothing") {
                0 => return Got::Closed,
                n => self.inbox.push(&buf[..n]),
            }
        }
    }

    /// Reads until `bytes` of sound have come in.
    fn sound(&mut self, bytes: usize) {
        let mut got = 0;
        while got < bytes {
            match self.next() {
                Got::Sound(n) => got += n,
                other => panic!("expected sound, got {other:?}"),
            }
        }
        assert_eq!(got, bytes);
    }

    fn heard(&mut self, epoch: u32, frames: u64) {
        let m = ToLibrary::Played { epoch, frames }.encode();
        self.link.write_all(&m).unwrap();
    }
}

/// What the callbacks saw.
#[derive(Default)]
struct Seen {
    context: Mutex<Vec<c_int>>,
    stream: Mutex<Vec<c_int>>,
    events: Mutex<Vec<(c_int, u32)>>,
    started: AtomicU32,
    underflows: AtomicU32,
    done: AtomicU32,
    failed: AtomicU32,
    m: AtomicPointer,
}

#[derive(Default)]
struct AtomicPointer(std::sync::atomic::AtomicUsize);
impl AtomicPointer {
    fn signal(&self) {
        unsafe { pa_threaded_mainloop_signal(self.0.load(SeqCst) as *mut _, 0) }
    }
}

fn seen<'a>(data: *mut c_void) -> &'a Seen {
    unsafe { &*(data as *const Seen) }
}

unsafe extern "C" fn on_context(c: *mut pa_context, data: *mut c_void) {
    let s = seen(data);
    s.context.lock().unwrap().push(pa_context_get_state(c));
    s.m.signal();
}
unsafe extern "C" fn on_stream(p: *mut pa_stream, data: *mut c_void) {
    let s = seen(data);
    s.stream.lock().unwrap().push(pa_stream_get_state(p));
    s.m.signal();
}
unsafe extern "C" fn on_event(_: *mut pa_context, what: c_int, index: u32, data: *mut c_void) {
    seen(data).events.lock().unwrap().push((what, index));
}
unsafe extern "C" fn on_started(_: *mut pa_stream, data: *mut c_void) {
    seen(data).started.fetch_add(1, SeqCst);
}
unsafe extern "C" fn on_underflow(_: *mut pa_stream, data: *mut c_void) {
    seen(data).underflows.fetch_add(1, SeqCst);
}
unsafe extern "C" fn on_done(_: *mut pa_stream, ok: c_int, data: *mut c_void) {
    let s = seen(data);
    if ok == 1 { &s.done } else { &s.failed }.fetch_add(1, SeqCst);
    s.m.signal();
}
unsafe extern "C" fn on_context_done(_: *mut pa_context, ok: c_int, data: *mut c_void) {
    on_done(null_mut(), ok, data);
}

/// Soloist's side: a loop, a context that is ready, and what the callbacks see.
struct Player {
    m: *mut pa_threaded_mainloop,
    c: *mut pa_context,
    seen: &'static Seen,
}

impl Player {
    fn new() -> Player {
        let seen: &'static Seen = Box::leak(Box::default());
        unsafe {
            let m = pa_threaded_mainloop_new();
            seen.m.0.store(m as usize, SeqCst);
            assert_eq!(pa_threaded_mainloop_start(m), 0);
            pa_threaded_mainloop_lock(m);
            let c = pa_context_new(pa_threaded_mainloop_get_api(m), c"test".as_ptr());
            assert_eq!(pa_context_get_state(c), PA_CONTEXT_UNCONNECTED);
            pa_context_set_state_callback(c, Some(on_context), data(seen));
            pa_context_set_subscribe_callback(c, Some(on_event), data(seen));
            assert_eq!(pa_context_connect(c, null(), 0, null()), 0);
            while pa_context_get_state(c) != PA_CONTEXT_READY {
                pa_threaded_mainloop_wait(m);
            }
            assert_eq!(
                *seen.context.lock().unwrap(),
                [PA_CONTEXT_CONNECTING, PA_CONTEXT_READY]
            );
            let p = Player { m, c, seen };
            p.finish(pa_context_subscribe(
                c,
                PA_SUBSCRIPTION_MASK_SINK_INPUT,
                Some(on_context_done),
                data(seen),
            ));
            pa_threaded_mainloop_unlock(m);
            p
        }
    }

    fn locked<T>(&self, f: impl FnOnce() -> T) -> T {
        unsafe {
            pa_threaded_mainloop_lock(self.m);
            let r = f();
            pa_threaded_mainloop_unlock(self.m);
            r
        }
    }

    /// Waits for an operation with the lock held, as programs do.
    unsafe fn finish(&self, o: *mut pa_operation) {
        assert!(!o.is_null());
        while pa_operation_get_state(o) == PA_OPERATION_RUNNING {
            pa_threaded_mainloop_wait(self.m);
        }
        assert_eq!(pa_operation_get_state(o), PA_OPERATION_DONE);
        pa_operation_unref(o);
    }

    /// Opens a stream and waits until it is ready.
    fn open(&self, at: &UnixListener, corked: bool) -> (*mut pa_stream, Encore) {
        unsafe {
            pa_threaded_mainloop_lock(self.m);
            let s = pa_stream_new(self.c, c"music".as_ptr(), &CD, null());
            assert!(!s.is_null());
            assert_eq!(pa_stream_writable_size(s), usize::MAX, "not open yet");
            pa_stream_set_state_callback(s, Some(on_stream), data(self.seen));
            pa_stream_set_started_callback(s, Some(on_started), data(self.seen));
            pa_stream_set_underflow_callback(s, Some(on_underflow), data(self.seen));
            let attr = pa_buffer_attr {
                maxlength: u32::MAX,
                tlength: u32::MAX,
                prebuf: u32::MAX,
                minreq: u32::MAX,
                fragsize: u32::MAX,
            };
            let flags = if corked { PA_STREAM_START_CORKED } else { 0 };
            let r = pa_stream_connect_playback(s, null(), &attr, flags, null(), null_mut());
            assert_eq!(r, 0);
            assert_eq!(pa_stream_get_state(s), PA_STREAM_CREATING);
            let mut e = Encore::accept(at);
            let format = Format {
                rate: 44_100,
                channels: 2,
            };
            assert_eq!(e.next(), Got::Open(format, corked));
            e.heard(0, 0);
            while pa_stream_get_state(s) != PA_STREAM_READY {
                pa_threaded_mainloop_wait(self.m);
            }
            pa_threaded_mainloop_unlock(self.m);
            (s, e)
        }
    }

    fn write(&self, s: *mut pa_stream, bytes: usize) -> c_int {
        let sound = vec![0u8; bytes];
        self.locked(|| unsafe { pa_stream_write(s, sound.as_ptr().cast(), bytes, None, 0, 0) })
    }

    fn indexes(&self, s: *mut pa_stream) -> (i64, i64) {
        self.locked(|| unsafe {
            let t = pa_stream_get_timing_info(s).as_ref().unwrap();
            (t.write_index, t.read_index)
        })
    }

    fn close(self, streams: &[*mut pa_stream]) {
        unsafe {
            pa_threaded_mainloop_lock(self.m);
            streams.iter().for_each(|s| pa_stream_unref(*s));
            pa_context_disconnect(self.c);
            pa_context_unref(self.c);
            pa_threaded_mainloop_unlock(self.m);
            pa_threaded_mainloop_stop(self.m);
            pa_threaded_mainloop_free(self.m);
        }
        assert_eq!(
            self.seen.context.lock().unwrap().last(),
            Some(&PA_CONTEXT_TERMINATED)
        );
    }
}

fn data(s: &Seen) -> *mut c_void {
    s as *const Seen as *mut c_void
}

fn until(what: &str, f: impl Fn() -> bool) {
    let limit = Instant::now() + Duration::from_secs(5);
    while !f() {
        assert!(Instant::now() < limit, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_track_plays_to_its_very_last_frame() {
    let (_turn, listener) = encore();
    let p = Player::new();
    let (s, mut e) = p.open(&listener, true);

    // Paused, and still asking for sound: Soloist fills the buffer before it starts.
    let room = p.locked(|| unsafe { pa_stream_writable_size(s) });
    assert_eq!(room, 176_400, "half a second");
    assert_eq!(p.write(s, 32 * 1024), 0);
    let left = p.locked(|| unsafe { pa_stream_writable_size(s) });
    assert_eq!(left, 176_400 - 32 * 1024);
    e.sound(32 * 1024);
    assert_eq!(p.locked(|| unsafe { pa_stream_is_corked(s) }), 1);

    p.locked(|| unsafe {
        p.finish(pa_stream_cork(s, 0, Some(on_done), data(p.seen)));
    });
    assert_eq!(e.next(), Got::Cork(false));

    e.heard(0, 1000);
    until("started", || p.seen.started.load(SeqCst) == 1);
    assert_eq!(p.indexes(s), (32 * 1024, 1000 * FRAME as i64));

    // One frame short of the end isn't the end.
    e.heard(0, 4095);
    until("position", || p.indexes(s).1 == 4095 * FRAME as i64);
    assert_eq!(p.seen.underflows.load(SeqCst), 0);
    e.heard(0, 4096);
    until("the end", || p.seen.underflows.load(SeqCst) == 1);
    let (written, heard) = p.indexes(s);
    assert_eq!(written, heard);

    // The next track carries on from there.
    e.heard(0, 4096);
    assert_eq!(p.write(s, 800), 0);
    e.sound(800);
    e.heard(0, 4196);
    until("the end again", || p.seen.underflows.load(SeqCst) == 2);
    assert_eq!(p.seen.started.load(SeqCst), 2);
    p.close(&[s]);
    assert_eq!(e.next(), Got::Closed);
}

#[test]
fn skipping_drops_what_is_waiting() {
    let (_turn, listener) = encore();
    let p = Player::new();
    let (s, mut e) = p.open(&listener, false);
    p.write(s, 100 * FRAME);
    e.sound(100 * FRAME);
    e.heard(0, 25);
    until("position", || p.indexes(s).1 == 200);
    p.locked(|| unsafe {
        p.finish(pa_stream_flush(s, Some(on_done), data(p.seen)));
    });
    assert_eq!(p.indexes(s), (200, 200));
    p.write(s, 50 * FRAME);
    assert_eq!(e.next(), Got::Flush(1), "before the new sound");
    e.sound(50 * FRAME);
    e.heard(0, 99); // sent before Encore knew
    e.heard(1, 10);
    until("position", || p.indexes(s).1 == 280);
    assert_eq!(p.indexes(s), (600, 280));
    assert_eq!(p.seen.underflows.load(SeqCst), 0);
    p.close(&[s]);
}

#[test]
fn writes_larger_than_the_room_are_taken_and_split() {
    let (_turn, listener) = encore();
    let p = Player::new();
    let (s, mut e) = p.open(&listener, true);
    let reader = std::thread::spawn(move || {
        e.sound(400_000);
        e
    });
    assert_eq!(p.write(s, 400_000), 0);
    let mut e = reader.join().unwrap();
    assert_eq!(p.indexes(s).0, 400_000);
    let room = p.locked(|| unsafe { pa_stream_writable_size(s) });
    assert_eq!(room, 0);
    assert_eq!(p.write(s, 7), -PA_ERR_INVALID, "not whole frames");
    assert_eq!(
        p.locked(|| unsafe { pa_context_errno(p.c) }),
        PA_ERR_INVALID
    );
    e.heard(0, 0);
    p.close(&[s]);
}

#[test]
fn volume_is_remembered_but_not_applied() {
    unsafe extern "C" fn on_info(
        _: *mut pa_context,
        i: *const pa_sink_input_info,
        end: c_int,
        data: *mut c_void,
    ) {
        let got = &*(data as *const Mutex<Vec<(c_int, u32, u32)>>);
        let what = i
            .as_ref()
            .map_or((0, 0), |i| (i.volume.values[1], i.sample_spec.rate));
        got.lock().unwrap().push((end, what.0, what.1));
    }
    let (_turn, listener) = encore();
    let p = Player::new();
    let (s, _e) = p.open(&listener, true);
    let index = p.locked(|| unsafe { pa_stream_get_index(s) });
    let half = volume(2, PA_VOLUME_NORM / 2);
    let got = Mutex::new(Vec::<(c_int, u32, u32)>::new());
    p.locked(|| unsafe {
        let d = data(p.seen);
        p.finish(pa_context_set_sink_input_volume(
            p.c,
            index,
            &half,
            Some(on_context_done),
            d,
        ));
        for i in [index, index + 100] {
            let o = pa_context_get_sink_input_info(
                p.c,
                i,
                Some(on_info),
                &raw const got as *mut c_void,
            );
            while pa_operation_get_state(o) == PA_OPERATION_RUNNING {
                pa_threaded_mainloop_unlock(p.m);
                std::thread::sleep(Duration::from_millis(1));
                pa_threaded_mainloop_lock(p.m);
            }
            pa_operation_unref(o);
        }
    });
    assert_eq!(
        *got.lock().unwrap(),
        [(0, PA_VOLUME_NORM / 2, 44_100), (1, 0, 0), (-1, 0, 0)]
    );
    p.close(&[s]);
}

#[test]
fn events_tell_of_a_streams_life() {
    let (_turn, listener) = encore();
    let p = Player::new();
    let (s, mut e) = p.open(&listener, true);
    let index = p.locked(|| unsafe { pa_stream_get_index(s) });
    assert_eq!(p.locked(|| unsafe { pa_stream_disconnect(s) }), 0);
    assert_eq!(e.next(), Got::Closed, "the sound stops at once");
    until("terminated", || unsafe {
        pa_stream_get_state(s) == PA_STREAM_TERMINATED
    });
    assert_eq!(p.write(s, 8), -PA_ERR_BADSTATE);
    assert_eq!(
        p.locked(|| unsafe { pa_stream_disconnect(s) }),
        -PA_ERR_BADSTATE
    );
    assert_eq!(
        *p.seen.stream.lock().unwrap(),
        [PA_STREAM_CREATING, PA_STREAM_READY, PA_STREAM_TERMINATED]
    );
    let of = |what| (PA_SUBSCRIPTION_EVENT_SINK_INPUT | what, index);
    until("events", || p.seen.events.lock().unwrap().len() == 2);
    assert_eq!(
        *p.seen.events.lock().unwrap(),
        [
            of(PA_SUBSCRIPTION_EVENT_NEW),
            of(PA_SUBSCRIPTION_EVENT_REMOVE)
        ]
    );
    p.close(&[s]);
}

#[test]
fn losing_encore_ends_the_stream() {
    let (_turn, listener) = encore();
    let p = Player::new();
    let (s, e) = p.open(&listener, false);
    drop(e);
    until("failed", || unsafe {
        pa_stream_get_state(s) == PA_STREAM_FAILED
    });
    drop(listener);
    p.locked(|| unsafe {
        let t = pa_stream_new(p.c, null(), &CD, null());
        let r = pa_stream_connect_playback(t, null(), null(), 0, null(), null_mut());
        assert_eq!(r, -PA_ERR_CONNECTIONREFUSED);
        pa_stream_unref(t);
        let odd = pa_sample_spec { format: 3, ..CD };
        assert!(pa_stream_new(p.c, null(), &odd, null()).is_null());
        assert_eq!(pa_context_errno(p.c), PA_ERR_NOTSUPPORTED);
    });
    p.close(&[s]);
}

#[test]
fn the_loop_serves_events_of_the_programs_own() {
    struct Log {
        timer: AtomicU32,
        defer: AtomicU32,
        input: AtomicU32,
        gone: AtomicU32,
    }
    fn log<'a>(d: *mut c_void) -> &'a Log {
        unsafe { &*(d as *const Log) }
    }
    unsafe extern "C" fn on_time(
        _: *mut pa_mainloop_api,
        _: *mut pa_time_event,
        _: *const timeval,
        d: *mut c_void,
    ) {
        log(d).timer.fetch_add(1, SeqCst);
    }
    unsafe extern "C" fn on_defer(a: *mut pa_mainloop_api, e: *mut pa_defer_event, d: *mut c_void) {
        if log(d).defer.fetch_add(1, SeqCst) == 2 {
            ((*a).defer_free)(e); // from within its own callback
        }
    }
    unsafe extern "C" fn on_input(
        _: *mut pa_mainloop_api,
        _: *mut pa_io_event,
        fd: c_int,
        events: c_int,
        d: *mut c_void,
    ) {
        assert_eq!(events, PA_IO_EVENT_INPUT);
        let mut b = [0u8; 8];
        libc::read(fd, b.as_mut_ptr().cast(), 8);
        log(d).input.fetch_add(1, SeqCst);
    }
    unsafe extern "C" fn on_gone(_: *mut pa_mainloop_api, _: *mut pa_time_event, d: *mut c_void) {
        log(d).gone.fetch_add(1, SeqCst);
    }
    let l: &'static Log = Box::leak(Box::new(Log {
        timer: AtomicU32::new(0),
        defer: AtomicU32::new(0),
        input: AtomicU32::new(0),
        gone: AtomicU32::new(0),
    }));
    let d = l as *const Log as *mut c_void;
    unsafe {
        let m = pa_threaded_mainloop_new();
        let api = pa_threaded_mainloop_get_api(m);
        let a = api.as_ref().unwrap();
        let (mut out, into) = UnixStream::pair().unwrap();
        let mut soon = timeval::now();
        soon.tv_usec += 20_000;
        if soon.tv_usec >= 1_000_000 {
            soon.tv_sec += 1;
            soon.tv_usec -= 1_000_000;
        }
        let t = (a.time_new)(api, &soon, Some(on_time), d);
        (a.time_set_destroy)(t, Some(on_gone));
        (a.defer_new)(api, Some(on_defer), d);
        let io = (a.io_new)(
            api,
            std::os::fd::AsRawFd::as_raw_fd(&into),
            PA_IO_EVENT_INPUT,
            Some(on_input),
            d,
        );
        assert_eq!(pa_threaded_mainloop_start(m), 0);
        assert_eq!(pa_threaded_mainloop_start(m), -1, "only once");
        until("timer", || l.timer.load(SeqCst) == 1);
        until("defers", || l.defer.load(SeqCst) == 3);
        out.write_all(b"x").unwrap();
        until("input", || l.input.load(SeqCst) == 1);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(l.timer.load(SeqCst), 1, "a timer fires once");
        pa_threaded_mainloop_lock(m);
        (a.time_restart)(t, &timeval::now());
        (a.io_free)(io);
        pa_threaded_mainloop_unlock(m);
        until("timer again", || l.timer.load(SeqCst) == 2);
        // Holding the lock would hang PulseAudio itself here.
        pa_threaded_mainloop_lock(m);
        pa_threaded_mainloop_lock(m);
        pa_threaded_mainloop_stop(m);
        pa_threaded_mainloop_unlock(m);
        pa_threaded_mainloop_unlock(m);
        pa_threaded_mainloop_free(m);
        assert_eq!(l.gone.load(SeqCst), 1, "what was left is cleaned up");
    }
}

#[test]
fn the_position_does_not_jump_after_a_pause() {
    let (_turn, listener) = encore();
    let p = Player::new();
    let (s, mut e) = p.open(&listener, false);
    assert_eq!(p.write(s, 800), 0);
    e.sound(800);
    e.heard(0, 10);
    until("position", || p.indexes(s).1 == 10 * FRAME as i64);
    let cork = |on| {
        p.locked(|| unsafe { p.finish(pa_stream_cork(s, on, Some(on_done), data(p.seen))) });
    };
    cork(1);
    assert_eq!(e.next(), Got::Cork(true));
    std::thread::sleep(Duration::from_millis(400));
    cork(0);
    assert_eq!(e.next(), Got::Cork(false));
    // Programs add the time since then to the position while the stream plays.
    let age = p.locked(|| unsafe {
        let t = pa_stream_get_timing_info(s).as_ref().unwrap();
        let mut now: timeval = std::mem::zeroed();
        pa_gettimeofday(&mut now);
        now.micros() - t.timestamp.micros()
    });
    assert!((0..200_000).contains(&age), "{age} microseconds old");
    p.close(&[s]);
}

static FREED: AtomicU32 = AtomicU32::new(0);
unsafe extern "C" fn on_free(_: *mut c_void) {
    FREED.fetch_add(1, SeqCst);
}

#[test]
fn sound_that_was_freed_was_taken() {
    let (_turn, listener) = encore();
    let p = Player::new();
    let (s, e) = p.open(&listener, false);
    let sound = [0u8; 800];
    let write = |free| unsafe { pa_stream_write(s, sound.as_ptr().cast(), 800, free, 0, 0) };
    // With the lock held, the library can't notice before the next write that Encore has gone.
    p.locked(|| {
        drop(e);
        assert_eq!((write(Some(on_free)), FREED.load(SeqCst)), (0, 1));
        assert!(write(None) < 0);
    });
    let state = || p.locked(|| unsafe { pa_stream_get_state(s) });
    until("the stream fails", || state() == PA_STREAM_FAILED);
    assert!(write(Some(on_free)) < 0, "refused");
    assert_eq!(FREED.load(SeqCst), 1, "so it is still the program's");
    p.close(&[s]);
}

unsafe extern "C" fn close_on_start(p: *mut pa_stream, data: *mut c_void) {
    on_started(p, data);
    assert_eq!(pa_stream_disconnect(p), 0);
}

#[test]
fn nothing_is_heard_from_a_stream_that_a_callback_has_closed() {
    let (_turn, listener) = encore();
    let p = Player::new();
    let (s, mut e) = p.open(&listener, false);
    p.locked(|| unsafe {
        pa_stream_set_started_callback(s, Some(close_on_start), data(p.seen));
    });
    assert_eq!(p.write(s, 80), 0);
    e.sound(80);
    // The start and the end at once.
    e.heard(0, 10);
    until("closed", || {
        p.locked(|| unsafe { pa_stream_get_state(s) }) == PA_STREAM_TERMINATED
    });
    assert_eq!(p.seen.started.load(SeqCst), 1);
    assert_eq!(p.seen.underflows.load(SeqCst), 0);
    p.close(&[s]);
}
