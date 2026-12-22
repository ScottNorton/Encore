//! A stream of sound. Each has its own connection to Encore.
//!
//! What a program writes goes straight to Encore, which holds it until it is played and reports
//! back how much has been heard. The library only keeps count (see `encore_audio_link::clock`).

use crate::abi::*;
use crate::context::{borrow, callback, operation, pa_context, pa_operation, pointer, Callback};
use crate::mainloop::Loop;
use crate::misc::{pa_proplist, volume};
use crate::{complain, lock};
use encore_audio_link::clock::Clock;
use encore_audio_link::wire::{audio_header, Format, Inbox, ToEncore, ToLibrary, MAX_BODY};
use encore_audio_link::{SOCKET_ENV, SOCKET_PATH};
use std::cell::UnsafeCell;
use std::ffi::{c_char, c_int, c_void};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// How long sound takes from Encore's mixer to the ear, for programs that ask. The positions
/// reported here already include it.
pub const OUTPUT_USEC: pa_usec_t = 85_000;

/// How much sound may wait to be played, whatever the program asks for. Enough to ride out a busy
/// moment, and little enough that skipping feels immediate.
const TARGET_MS: std::ops::RangeInclusive<u32> = 300..=500;

/// Anything written beyond this is dropped. PulseAudio's own limit comes to 12 seconds of stereo,
/// and Encore's to 20.
const MOST_QUEUED_MS: u32 = 15_000;

/// Encore reads at once. If it takes this long, it is gone.
const SEND_TIMEOUT: Duration = Duration::from_secs(2);

pub struct pa_stream {
    context: Weak<pa_context>,
    events: Arc<Loop>,
    index: u32,
    format: Format,
    state: AtomicI32,
    /// Messages leave in the order in which the counts change, so both happen under this lock.
    /// Taken before `inner`, never after it.
    link: Mutex<Option<UnixStream>>,
    inner: Mutex<Inner>,
    /// What `pa_stream_get_timing_info` points to.
    timing: UnsafeCell<pa_timing_info>,
}

// `timing` is only written while a program asks for it, which it does with its loop locked.
unsafe impl Send for pa_stream {}
unsafe impl Sync for pa_stream {}

struct Inner {
    clock: Clock,
    /// When Encore last reported how much was heard.
    reported: timeval,
    /// Bytes to keep waiting.
    target: usize,
    volume: pa_cvolume,
    inbox: Inbox,
    on_state: Callback<pa_stream_notify_cb_t>,
    on_started: Callback<pa_stream_notify_cb_t>,
    on_underflow: Callback<pa_stream_notify_cb_t>,
}

impl pa_stream {
    fn new(context: &Arc<pa_context>, index: u32, format: Format) -> pa_stream {
        pa_stream {
            context: Arc::downgrade(context),
            events: context.events.clone(),
            index,
            format,
            state: AtomicI32::new(PA_STREAM_UNCONNECTED),
            link: Mutex::new(None),
            inner: Mutex::new(Inner {
                clock: Clock::new(format.frame(), true),
                reported: timeval::now(),
                target: format.bytes_in_ms(*TARGET_MS.end()),
                volume: volume(format.channels, PA_VOLUME_NORM),
                inbox: Inbox::default(),
                on_state: None,
                on_started: None,
                on_underflow: None,
            }),
            timing: UnsafeCell::default(),
        }
    }

    pub fn index(&self) -> u32 {
        self.index
    }

    pub fn spec(&self) -> pa_sample_spec {
        pa_sample_spec {
            format: PA_SAMPLE_FLOAT32LE,
            rate: self.format.rate,
            channels: self.format.channels,
        }
    }

    pub fn volume(&self) -> pa_cvolume {
        lock(&self.inner).volume
    }

    pub fn set_volume(&self, v: pa_cvolume) {
        lock(&self.inner).volume = v;
    }

    pub fn is_corked(&self) -> bool {
        lock(&self.inner).clock.is_corked()
    }

    fn state(&self) -> c_int {
        self.state.load(Ordering::Acquire)
    }

    fn is_open(&self) -> bool {
        matches!(self.state(), PA_STREAM_CREATING | PA_STREAM_READY)
    }

    /// Whether the program still wants to hear about it. Any callback may close the stream and
    /// free what later ones would need.
    fn is_linked(&self) -> bool {
        self.is_open() && lock(&self.link).is_some()
    }

    fn fail(&self, error: c_int) -> c_int {
        self.context.upgrade().map_or(-error, |c| c.fail(error))
    }

    fn notify(self: &Arc<Self>, which: impl FnOnce(&Inner) -> Callback<pa_stream_notify_cb_t>) {
        let f = which(&lock(&self.inner));
        if let Some((f, data)) = f {
            unsafe { f(pointer(self), data.0) };
        }
    }

    fn set_state(self: &Arc<Self>, state: c_int) {
        if self.state.swap(state, Ordering::AcqRel) != state {
            self.notify(|i| i.on_state);
        }
    }

    /// Cuts the connection. Encore then drops whatever hasn't been heard.
    fn hang_up(&self) {
        let link = lock(&self.link).take();
        if let Some(link) = link {
            self.events.unwatch(link.as_raw_fd());
        }
    }

    /// Ends the stream for good and says so.
    pub fn end(self: &Arc<Self>, state: c_int) {
        let was_open = self.is_open();
        self.hang_up();
        if !was_open {
            return;
        }
        self.set_state(state);
        if let Some(c) = self.context.upgrade() {
            c.announce(PA_SUBSCRIPTION_EVENT_REMOVE, self.index);
            c.remove(self.index);
        }
    }

    /// Changes the counts and tells Encore, as one step.
    fn send(&self, change: impl FnOnce(&mut Clock) -> ToEncore<'static>) -> io::Result<()> {
        let link = lock(&self.link);
        let message = {
            let mut inner = lock(&self.inner);
            // Programs add the time since the last report to the position. That was long ago if
            // the stream has been paused.
            inner.reported = timeval::now();
            change(&mut inner.clock)
        };
        match link.as_ref() {
            Some(mut to) => to.write_all(&message.encode()),
            None => Err(io::ErrorKind::NotConnected.into()),
        }
    }

    fn send_sound(&self, data: &[u8]) -> io::Result<()> {
        let link = lock(&self.link);
        let Some(mut to) = link.as_ref() else {
            return Err(io::ErrorKind::NotConnected.into());
        };
        let data = {
            let mut inner = lock(&self.inner);
            let most = self.format.bytes_in_ms(MOST_QUEUED_MS);
            let room = most.saturating_sub(inner.clock.queued() as usize);
            let data = &data[..data.len().min(room - room % self.format.frame())];
            // Counted first, so that a report can't come in for sound that isn't known yet.
            inner.clock.wrote(data.len());
            data
        };
        for part in data.chunks(MAX_BODY) {
            to.write_all(&audio_header(part.len()))?;
            to.write_all(part)?;
        }
        Ok(())
    }

    /// Runs on the loop's thread whenever Encore has sent something.
    fn receive(self: &Arc<Self>) {
        let mut buf = [0u8; 1024];
        let n = {
            let link = lock(&self.link);
            let Some(link) = link.as_ref() else { return };
            let (to, len) = (buf.as_mut_ptr().cast(), buf.len());
            unsafe { libc::recv(link.as_raw_fd(), to, len, libc::MSG_DONTWAIT) }
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if !matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                self.lost(&e.to_string());
            }
            return;
        }
        if n == 0 {
            return self.lost("Encore closed the connection");
        }
        lock(&self.inner).inbox.push(&buf[..n as usize]);
        while self.is_linked() {
            let message = lock(&self.inner).inbox.next_for_library();
            let news = match message {
                Ok(Some(ToLibrary::Played { epoch, frames })) => {
                    let mut inner = lock(&self.inner);
                    inner.reported = timeval::now();
                    inner.clock.report(epoch, frames)
                }
                Ok(None) => return,
                Err(e) => return self.lost(&e.to_string()),
            };
            if self.state() == PA_STREAM_CREATING {
                self.set_state(PA_STREAM_READY);
                if let Some(c) = self.context.upgrade() {
                    c.announce(PA_SUBSCRIPTION_EVENT_NEW, self.index);
                }
            }
            if news.started && self.is_linked() {
                self.notify(|i| i.on_started);
            }
            if news.ran_dry && self.is_linked() {
                self.notify(|i| i.on_underflow);
            }
        }
    }

    fn lost_later(self: &Arc<Self>, why: String) {
        let s = self.clone();
        self.events.post(move || s.lost(&why));
    }

    fn lost(self: &Arc<Self>, why: &str) {
        if self.is_open() {
            complain(format_args!("lost the sound connection: {why}"));
            self.fail(PA_ERR_CONNECTIONTERMINATED);
            self.end(PA_STREAM_FAILED);
        }
    }

    /// An operation on an open stream, with PulseAudio's kind of answer.
    fn request(
        self: &Arc<Self>,
        done: Callback<pa_stream_success_cb_t>,
        work: impl FnOnce(&Arc<pa_stream>) + Send + 'static,
    ) -> *mut pa_operation {
        let s = self.clone();
        operation(&self.events, move || {
            if !s.is_open() {
                return false;
            }
            work(&s);
            if let Some((f, data)) = done {
                unsafe { f(pointer(&s), 1, data.0) };
            }
            true
        })
    }

    fn refresh_timing(&self) -> *const pa_timing_info {
        let inner = lock(&self.inner);
        let playing = inner.clock.is_playing();
        unsafe {
            *self.timing.get() = pa_timing_info {
                // While playing, programs add the time that has passed since.
                timestamp: if playing {
                    inner.reported
                } else {
                    timeval::now()
                },
                synchronized_clocks: 1,
                playing: playing as c_int,
                write_index: inner.clock.write_index() as i64,
                read_index: inner.clock.read_index() as i64,
                configured_sink_usec: OUTPUT_USEC,
                since_underrun: inner.clock.since_silence() as i64,
                ..Default::default()
            };
        }
        self.timing.get()
    }
}

impl Drop for pa_stream {
    fn drop(&mut self) {
        self.hang_up();
    }
}

/// Only 32 bit float, which is all Soloist uses with PulseAudio.
#[no_mangle]
pub unsafe extern "C" fn pa_stream_new(
    c: *mut pa_context,
    _name: *const c_char,
    spec: *const pa_sample_spec,
    _map: *const pa_channel_map,
) -> *mut pa_stream {
    let (Some(c), Some(spec)) = (borrow(c), spec.as_ref()) else {
        return std::ptr::null_mut();
    };
    let format = Format {
        rate: spec.rate,
        channels: spec.channels,
    };
    if spec.format != PA_SAMPLE_FLOAT32LE || !format.is_supported() {
        complain(format_args!("can't play this kind of sound: {spec:?}"));
        c.fail(PA_ERR_NOTSUPPORTED);
        return std::ptr::null_mut();
    }
    let s = c.add(|index| pa_stream::new(&c, index, format));
    Arc::into_raw(s) as *mut _
}

#[no_mangle]
pub unsafe extern "C" fn pa_stream_new_with_proplist(
    c: *mut pa_context,
    name: *const c_char,
    spec: *const pa_sample_spec,
    map: *const pa_channel_map,
    _p: *mut pa_proplist,
) -> *mut pa_stream {
    pa_stream_new(c, name, spec, map)
}

#[no_mangle]
pub unsafe extern "C" fn pa_stream_unref(s: *mut pa_stream) {
    if s.is_null() {
        return;
    }
    let s = Arc::from_raw(s);
    // One that was never connected is only kept by its context, which would keep it forever.
    if s.state() == PA_STREAM_UNCONNECTED {
        if let Some(c) = s.context.upgrade() {
            c.remove(s.index);
        }
    }
}

/// The stream is "being created" when this returns, and ready once Encore has answered.
#[no_mangle]
pub unsafe extern "C" fn pa_stream_connect_playback(
    s: *mut pa_stream,
    _device: *const c_char,
    attr: *const pa_buffer_attr,
    flags: c_int,
    v: *const pa_cvolume,
    _sync: *mut pa_stream,
) -> c_int {
    let Some(s) = borrow(s) else {
        return -PA_ERR_INVALID;
    };
    let ready = s.context.upgrade().is_some_and(|c| c.is_ready());
    if s.state() != PA_STREAM_UNCONNECTED || !ready {
        return s.fail(PA_ERR_BADSTATE);
    }
    let corked = flags & PA_STREAM_START_CORKED != 0;
    {
        let mut inner = lock(&s.inner);
        let asked = attr.as_ref().map_or(u32::MAX, |a| a.tlength) as usize;
        let [least, most] =
            [TARGET_MS.start(), TARGET_MS.end()].map(|ms| s.format.bytes_in_ms(*ms));
        inner.target = asked.clamp(least, most) / s.format.frame() * s.format.frame();
        inner.clock.set_corked(corked);
        if let Some(v) = v.as_ref().filter(|v| v.channels == s.format.channels) {
            inner.volume = *v;
        }
    }
    let path = std::env::var_os(SOCKET_ENV).unwrap_or_else(|| SOCKET_PATH.into());
    let open = ToEncore::Open {
        format: s.format,
        corked,
    };
    let connected = UnixStream::connect(path).and_then(|mut to| {
        to.set_write_timeout(Some(SEND_TIMEOUT))?;
        to.write_all(&open.encode())?;
        Ok(to)
    });
    let link = match connected {
        Ok(link) => link,
        Err(e) => {
            complain(format_args!("can't reach Encore: {e}"));
            return s.fail(PA_ERR_CONNECTIONREFUSED);
        }
    };
    let (fd, watched) = (link.as_raw_fd(), Arc::downgrade(&s));
    *lock(&s.link) = Some(link);
    s.events.watch(fd, move || {
        if let Some(s) = watched.upgrade() {
            s.receive();
        }
    });
    // Last, because the program may close the stream again when it hears of it.
    s.set_state(PA_STREAM_CREATING);
    0
}

/// The sound stops at once. The state changes a moment later, on the loop's thread.
#[no_mangle]
pub unsafe extern "C" fn pa_stream_disconnect(s: *mut pa_stream) -> c_int {
    let Some(s) = borrow(s) else {
        return -PA_ERR_INVALID;
    };
    if !s.is_open() {
        return s.fail(PA_ERR_BADSTATE);
    }
    s.hang_up();
    let later = s.clone();
    s.events.post(move || later.end(PA_STREAM_TERMINATED));
    0
}

#[no_mangle]
pub unsafe extern "C" fn pa_stream_get_state(s: *mut pa_stream) -> c_int {
    s.as_ref().map_or(PA_STREAM_FAILED, |s| s.state())
}

#[no_mangle]
pub unsafe extern "C" fn pa_stream_get_index(s: *mut pa_stream) -> u32 {
    s.as_ref()
        .filter(|s| s.is_open())
        .map_or(PA_INVALID_INDEX, |s| s.index)
}

/// Room for this many bytes. Also while paused: Soloist fills the buffer before it starts.
#[no_mangle]
pub unsafe extern "C" fn pa_stream_writable_size(s: *mut pa_stream) -> size_t {
    let Some(s) = s.as_ref().filter(|s| s.is_open()) else {
        return size_t::MAX; // PulseAudio's (size_t) -1
    };
    let inner = lock(&s.inner);
    let room = inner.target.saturating_sub(inner.clock.queued() as usize);
    room - room % s.format.frame()
}

/// Takes more than `pa_stream_writable_size` said, as PulseAudio does. Soloist relies on it.
#[no_mangle]
pub unsafe extern "C" fn pa_stream_write(
    s: *mut pa_stream,
    data: *const c_void,
    len: size_t,
    free: Option<pa_free_cb_t>,
    _offset: i64,
    _seek: c_int,
) -> c_int {
    let Some(s) = borrow(s) else {
        return -PA_ERR_INVALID;
    };
    if !s.is_open() {
        return s.fail(PA_ERR_BADSTATE);
    }
    if data.is_null() || !len.is_multiple_of(s.format.frame()) {
        return s.fail(PA_ERR_INVALID);
    }
    let sent = s.send_sound(std::slice::from_raw_parts(data.cast(), len));
    if let Some(free) = free {
        free(data as *mut c_void);
    }
    match sent {
        Ok(()) => 0,
        Err(e) => {
            s.lost_later(e.to_string());
            // An error would mean that the data is still the program's, which would free it again.
            if free.is_some() {
                return 0;
            }
            s.fail(PA_ERR_CONNECTIONTERMINATED)
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn pa_stream_cork(
    s: *mut pa_stream,
    on: c_int,
    done: Option<pa_stream_success_cb_t>,
    data: *mut c_void,
) -> *mut pa_operation {
    change(s, done, data, move |clock| {
        clock.set_corked(on != 0);
        ToEncore::Cork(on != 0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn pa_stream_flush(
    s: *mut pa_stream,
    done: Option<pa_stream_success_cb_t>,
    data: *mut c_void,
) -> *mut pa_operation {
    change(s, done, data, |clock| ToEncore::Flush {
        epoch: clock.flush(),
    })
}

/// Takes effect at once. Only the answer comes later.
unsafe fn change(
    s: *mut pa_stream,
    done: Option<pa_stream_success_cb_t>,
    data: *mut c_void,
    f: impl FnOnce(&mut Clock) -> ToEncore<'static>,
) -> *mut pa_operation {
    let Some(s) = borrow(s) else {
        return std::ptr::null_mut();
    };
    if !s.is_open() {
        s.fail(PA_ERR_BADSTATE);
        return std::ptr::null_mut();
    }
    if let Err(e) = s.send(f) {
        s.lost_later(e.to_string());
    }
    s.request(callback(done, data), |_| {})
}

#[no_mangle]
pub unsafe extern "C" fn pa_stream_is_corked(s: *mut pa_stream) -> c_int {
    s.as_ref()
        .map_or(-PA_ERR_INVALID, |s| s.is_corked() as c_int)
}

#[no_mangle]
pub unsafe extern "C" fn pa_stream_get_timing_info(s: *mut pa_stream) -> *const pa_timing_info {
    s.as_ref()
        .filter(|s| s.is_open())
        .map_or(std::ptr::null(), |s| s.refresh_timing())
}

#[no_mangle]
pub unsafe extern "C" fn pa_stream_update_timing_info(
    s: *mut pa_stream,
    done: Option<pa_stream_success_cb_t>,
    data: *mut c_void,
) -> *mut pa_operation {
    let Some(s) = borrow(s).filter(|s| s.is_open()) else {
        return std::ptr::null_mut();
    };
    s.request(callback(done, data), |s| {
        s.refresh_timing();
    })
}

#[no_mangle]
pub unsafe extern "C" fn pa_stream_set_state_callback(
    s: *mut pa_stream,
    f: Option<pa_stream_notify_cb_t>,
    data: *mut c_void,
) {
    if let Some(s) = s.as_ref() {
        lock(&s.inner).on_state = callback(f, data);
    }
}

#[no_mangle]
pub unsafe extern "C" fn pa_stream_set_started_callback(
    s: *mut pa_stream,
    f: Option<pa_stream_notify_cb_t>,
    data: *mut c_void,
) {
    if let Some(s) = s.as_ref() {
        lock(&s.inner).on_started = callback(f, data);
    }
}

#[no_mangle]
pub unsafe extern "C" fn pa_stream_set_underflow_callback(
    s: *mut pa_stream,
    f: Option<pa_stream_notify_cb_t>,
    data: *mut c_void,
) {
    if let Some(s) = s.as_ref() {
        lock(&s.inner).on_underflow = callback(f, data);
    }
}
