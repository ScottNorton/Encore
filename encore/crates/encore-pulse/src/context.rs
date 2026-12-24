//! The connection to the sound server, and operations that finish later.

use crate::abi::*;
use crate::lock;
use crate::mainloop::{Loop, Theirs};
use crate::misc::volume;
use crate::stream::pa_stream;
use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

/// A program's function and the pointer it wants back.
pub type Callback<F> = Option<(F, Theirs)>;

pub fn callback<F>(f: Option<F>, data: *mut c_void) -> Callback<F> {
    f.map(|f| (f, Theirs(data)))
}

/// Pointers handed to the program count as one owner each: `unref` gives that ownership back.
pub unsafe fn borrow<T>(p: *const T) -> Option<Arc<T>> {
    if p.is_null() {
        return None;
    }
    Arc::increment_strong_count(p);
    Some(Arc::from_raw(p))
}

pub fn pointer<T>(a: &Arc<T>) -> *mut T {
    Arc::as_ptr(a) as *mut T
}

// ---- Operations ---------------------------------------------------------------------------------

pub struct pa_operation {
    state: AtomicI32,
}

/// Runs `work` on the loop's thread and reports it as finished afterwards. `work` returns whether
/// it was carried out, and calls the program's callback itself.
pub fn operation(events: &Loop, work: impl FnOnce() -> bool + Send + 'static) -> *mut pa_operation {
    let op = Arc::new(pa_operation {
        state: AtomicI32::new(PA_OPERATION_RUNNING),
    });
    let theirs = op.clone();
    events.post(move || {
        let end = if work() {
            PA_OPERATION_DONE
        } else {
            PA_OPERATION_CANCELLED
        };
        op.state.store(end, Ordering::Release);
    });
    Arc::into_raw(theirs) as *mut _
}

#[no_mangle]
pub unsafe extern "C" fn pa_operation_get_state(o: *mut pa_operation) -> c_int {
    o.as_ref()
        .map_or(PA_OPERATION_CANCELLED, |o| o.state.load(Ordering::Acquire))
}

#[no_mangle]
pub unsafe extern "C" fn pa_operation_unref(o: *mut pa_operation) {
    if !o.is_null() {
        drop(Arc::from_raw(o));
    }
}

// ---- The context --------------------------------------------------------------------------------

pub struct pa_context {
    pub events: Arc<Loop>,
    state: AtomicI32,
    error: AtomicI32,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    on_state: Callback<pa_context_notify_cb_t>,
    on_event: Callback<pa_context_subscribe_cb_t>,
    interest: c_int,
    /// Kept until a stream has ended, as PulseAudio does.
    streams: Vec<Arc<pa_stream>>,
    next_index: u32,
}

impl pa_context {
    pub fn state(&self) -> c_int {
        self.state.load(Ordering::Acquire)
    }

    pub fn is_ready(&self) -> bool {
        self.state() == PA_CONTEXT_READY
    }

    /// Remembers what went wrong and returns it the way PulseAudio's functions do.
    pub fn fail(&self, error: c_int) -> c_int {
        self.error.store(error, Ordering::Release);
        -error
    }

    fn set_state(self: &Arc<Self>, state: c_int) {
        if self.state.swap(state, Ordering::AcqRel) == state {
            return;
        }
        let f = lock(&self.inner).on_state;
        if let Some((f, data)) = f {
            unsafe { f(pointer(self), data.0) };
        }
    }

    /// Adds a stream made by `make`, which gets its number.
    pub fn add(&self, make: impl FnOnce(u32) -> pa_stream) -> Arc<pa_stream> {
        let mut inner = lock(&self.inner);
        inner.next_index += 1;
        let s = Arc::new(make(inner.next_index));
        inner.streams.push(s.clone());
        s
    }

    pub fn remove(&self, index: u32) {
        let gone = {
            let mut inner = lock(&self.inner);
            let at = inner.streams.iter().position(|s| s.index() == index);
            at.map(|i| inner.streams.swap_remove(i))
        };
        drop(gone); // possibly the last owner, so not while holding the lock
    }

    fn stream(&self, index: u32) -> Option<Arc<pa_stream>> {
        let inner = lock(&self.inner);
        inner.streams.iter().find(|s| s.index() == index).cloned()
    }

    /// Tells a program that asked for it what happened to a stream.
    pub fn announce(self: &Arc<Self>, what: c_int, index: u32) {
        let f = {
            let inner = lock(&self.inner);
            let wanted = inner.interest & PA_SUBSCRIPTION_MASK_SINK_INPUT != 0;
            inner.on_event.filter(|_| wanted)
        };
        if let Some((f, data)) = f {
            unsafe {
                f(
                    pointer(self),
                    PA_SUBSCRIPTION_EVENT_SINK_INPUT | what,
                    index,
                    data.0,
                )
            };
        }
    }

    /// For the two requests that don't concern a particular stream.
    fn request(
        self: &Arc<Self>,
        done: Callback<pa_context_success_cb_t>,
        work: impl FnOnce(&Arc<pa_context>) -> bool + Send + 'static,
    ) -> *mut pa_operation {
        let c = self.clone();
        operation(&self.events, move || {
            if !c.is_ready() {
                return false;
            }
            let ok = work(&c);
            if let Some((f, data)) = done {
                unsafe { f(pointer(&c), ok as c_int, data.0) };
            }
            true
        })
    }
}

impl Drop for pa_context {
    fn drop(&mut self) {
        let streams = std::mem::take(&mut lock(&self.inner).streams);
        streams.iter().for_each(|s| s.end(PA_STREAM_TERMINATED));
    }
}

#[no_mangle]
pub unsafe extern "C" fn pa_context_new(
    api: *mut pa_mainloop_api,
    _name: *const c_char,
) -> *mut pa_context {
    let Some(events) = Loop::from_api(api) else {
        return std::ptr::null_mut();
    };
    Arc::into_raw(Arc::new(pa_context {
        events,
        state: AtomicI32::new(PA_CONTEXT_UNCONNECTED),
        error: AtomicI32::new(PA_OK),
        inner: Mutex::default(),
    })) as *mut _
}

#[no_mangle]
pub unsafe extern "C" fn pa_context_unref(c: *mut pa_context) {
    if !c.is_null() {
        drop(Arc::from_raw(c));
    }
}

/// There is no server to reach yet. Each stream makes its own connection to Encore. The states
/// still change one after the other, with "ready" arriving from the loop's thread.
#[no_mangle]
pub unsafe extern "C" fn pa_context_connect(
    c: *mut pa_context,
    _server: *const c_char,
    _flags: c_int,
    _spawn: *const c_void,
) -> c_int {
    let Some(c) = borrow(c) else {
        return -PA_ERR_INVALID;
    };
    if c.state() != PA_CONTEXT_UNCONNECTED {
        return c.fail(PA_ERR_BADSTATE);
    }
    c.set_state(PA_CONTEXT_CONNECTING);
    let later = c.clone();
    c.events.post(move || {
        if later.state() == PA_CONTEXT_CONNECTING {
            later.set_state(PA_CONTEXT_READY);
        }
    });
    0
}

/// Ends all streams at once, before it returns.
#[no_mangle]
pub unsafe extern "C" fn pa_context_disconnect(c: *mut pa_context) {
    let Some(c) = borrow(c) else { return };
    if matches!(c.state(), PA_CONTEXT_FAILED | PA_CONTEXT_TERMINATED) {
        return;
    }
    let streams = std::mem::take(&mut lock(&c.inner).streams);
    streams.iter().for_each(|s| s.end(PA_STREAM_TERMINATED));
    c.set_state(PA_CONTEXT_TERMINATED);
}

#[no_mangle]
pub unsafe extern "C" fn pa_context_errno(c: *mut pa_context) -> c_int {
    c.as_ref()
        .map_or(PA_ERR_INVALID, |c| c.error.load(Ordering::Acquire))
}

#[no_mangle]
pub unsafe extern "C" fn pa_context_get_state(c: *mut pa_context) -> c_int {
    c.as_ref().map_or(PA_CONTEXT_FAILED, |c| c.state())
}

#[no_mangle]
pub unsafe extern "C" fn pa_context_set_state_callback(
    c: *mut pa_context,
    f: Option<pa_context_notify_cb_t>,
    data: *mut c_void,
) {
    if let Some(c) = c.as_ref() {
        lock(&c.inner).on_state = callback(f, data);
    }
}

#[no_mangle]
pub unsafe extern "C" fn pa_context_set_subscribe_callback(
    c: *mut pa_context,
    f: Option<pa_context_subscribe_cb_t>,
    data: *mut c_void,
) {
    if let Some(c) = c.as_ref() {
        lock(&c.inner).on_event = callback(f, data);
    }
}

#[no_mangle]
pub unsafe extern "C" fn pa_context_subscribe(
    c: *mut pa_context,
    interest: c_int,
    done: Option<pa_context_success_cb_t>,
    data: *mut c_void,
) -> *mut pa_operation {
    let Some(c) = borrow(c).filter(|c| c.is_ready()) else {
        return std::ptr::null_mut();
    };
    c.request(callback(done, data), move |c| {
        lock(&c.inner).interest = interest;
        true
    })
}

/// Calls back once with the details and once more to say that was all, or only once with a
/// negative number if there is no such stream.
#[no_mangle]
pub unsafe extern "C" fn pa_context_get_sink_input_info(
    c: *mut pa_context,
    index: u32,
    f: Option<pa_sink_input_info_cb_t>,
    data: *mut c_void,
) -> *mut pa_operation {
    let (Some(c), Some(f)) = (borrow(c).filter(|c| c.is_ready()), f) else {
        return std::ptr::null_mut();
    };
    let (theirs, later) = (Theirs(data), c.clone());
    operation(&c.events, move || {
        // The whole wrapper moves here, not just the pointer inside, which may not change threads.
        let theirs = theirs;
        if !later.is_ready() {
            return false;
        }
        match later.stream(index) {
            Some(s) => {
                let info = describe(&s);
                f(pointer(&later), &info, 0, theirs.0);
                f(pointer(&later), std::ptr::null(), 1, theirs.0);
            }
            None => {
                later.fail(PA_ERR_NOENTITY);
                f(pointer(&later), std::ptr::null(), -1, theirs.0);
            }
        }
        true
    })
}

fn describe(s: &pa_stream) -> pa_sink_input_info {
    let mut map = pa_channel_map {
        channels: s.spec().channels,
        map: [PA_CHANNEL_POSITION_MONO; PA_CHANNELS_MAX],
    };
    if map.channels == 2 {
        map.map[0] = PA_CHANNEL_POSITION_FRONT_LEFT;
        map.map[1] = PA_CHANNEL_POSITION_FRONT_RIGHT;
    }
    pa_sink_input_info {
        index: s.index(),
        name: c"Spotify".as_ptr(),
        owner_module: PA_INVALID_INDEX,
        client: 0,
        sink: 0,
        sample_spec: s.spec(),
        channel_map: map,
        volume: s.volume(),
        buffer_usec: 0,
        sink_usec: crate::stream::OUTPUT_USEC,
        resample_method: std::ptr::null(),
        driver: c"encore".as_ptr(),
        mute: 0,
        proplist: std::ptr::null_mut(),
        corked: s.is_corked() as c_int,
        has_volume: 1,
        volume_writable: 1,
        format: std::ptr::null_mut(),
    }
}

/// Remembers the volume and reports it back, but doesn't apply it. Soloist is started with
/// `--volume-passthrough`, so the speaker's own volume is the only one.
#[no_mangle]
pub unsafe extern "C" fn pa_context_set_sink_input_volume(
    c: *mut pa_context,
    index: u32,
    v: *const pa_cvolume,
    done: Option<pa_context_success_cb_t>,
    data: *mut c_void,
) -> *mut pa_operation {
    let (Some(c), Some(v)) = (borrow(c).filter(|c| c.is_ready()), v.as_ref().copied()) else {
        return std::ptr::null_mut();
    };
    c.request(callback(done, data), move |c| {
        let Some(s) = c.stream(index) else {
            c.fail(PA_ERR_NOENTITY);
            return false;
        };
        // One value for all channels is allowed.
        let channels = s.spec().channels;
        s.set_volume(if v.channels == channels {
            v
        } else {
            volume(channels, v.values[0])
        });
        c.announce(PA_SUBSCRIPTION_EVENT_CHANGE, index);
        true
    })
}
