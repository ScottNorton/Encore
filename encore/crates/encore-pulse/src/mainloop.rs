//! The event loop and its thread.
//!
//! PulseAudio programs run a loop on a thread of its own. The loop's lock is held while callbacks
//! run and released while it waits. Other threads take the lock to call in, and sleep on it until
//! a callback signals them.

use crate::abi::*;
use crate::{complain, lock};
use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::ffi::{c_int, c_void};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

type Task = Box<dyn FnOnce() + Send>;
type Watcher = Arc<dyn Fn() + Send + Sync>;

/// Moves a program's pointer to the loop's thread. PulseAudio's interface is built on this being
/// fine: the program gets its own pointer back, on that thread.
#[derive(Clone, Copy)]
pub struct Theirs(pub *mut c_void);
unsafe impl Send for Theirs {}
unsafe impl Sync for Theirs {}

pub struct pa_io_event {
    owner: *const Loop,
    /// Tells it from an earlier one that had the same address.
    serial: u32,
    fd: RawFd,
    events: c_int,
    call: Handler,
    data: *mut c_void,
    destroy: Option<pa_io_event_destroy_cb_t>,
}

enum Handler {
    Program(pa_io_event_cb_t),
    Library(Watcher),
}

pub struct pa_time_event {
    owner: *const Loop,
    /// `None` once it has fired, until it is set again.
    when: Option<timeval>,
    call: pa_time_event_cb_t,
    data: *mut c_void,
    destroy: Option<pa_time_event_destroy_cb_t>,
}

pub struct pa_defer_event {
    owner: *const Loop,
    enabled: bool,
    call: pa_defer_event_cb_t,
    data: *mut c_void,
    destroy: Option<pa_defer_event_destroy_cb_t>,
}

/// Events live in boxes so that their addresses, which programs hold, stay the same.
#[derive(Default)]
#[allow(clippy::vec_box)]
struct Events {
    io: Vec<Box<pa_io_event>>,
    time: Vec<Box<pa_time_event>>,
    defer: Vec<Box<pa_defer_event>>,
    tasks: VecDeque<Task>,
    quit: bool,
}

/// The events of one loop. Contexts and streams keep it alive for as long as they need it.
pub struct Loop {
    api: UnsafeCell<pa_mainloop_api>,
    wake: OwnedFd,
    events: Mutex<Events>,
}

// The events hold pointers that belong to the program. Only their owner's callbacks use them.
unsafe impl Send for Loop {}
unsafe impl Sync for Loop {}

fn serial() -> u32 {
    static LAST: AtomicU32 = AtomicU32::new(0);
    LAST.fetch_add(1, Ordering::Relaxed)
}

/// Finds an event by its address. The address itself is never followed.
macro_rules! find {
    ($list:expr, $event:expr) => {
        $list
            .iter()
            .position(|e| std::ptr::eq(&**e, $event as *const _))
    };
}

impl Loop {
    fn new() -> Option<Arc<Loop>> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return None;
        }
        let l = Arc::new(Loop {
            api: UnsafeCell::new(pa_mainloop_api {
                userdata: std::ptr::null_mut(),
                io_new,
                io_enable,
                io_free,
                io_set_destroy,
                time_new,
                time_restart,
                time_free,
                time_set_destroy,
                defer_new,
                defer_enable,
                defer_free,
                defer_set_destroy,
                quit,
            }),
            wake: unsafe { OwnedFd::from_raw_fd(fd) },
            events: Mutex::default(),
        });
        // Nobody else has seen it yet, so this is the one safe moment to write to it.
        unsafe { (*l.api.get()).userdata = Arc::as_ptr(&l) as *mut c_void };
        Some(l)
    }

    pub fn api(&self) -> *mut pa_mainloop_api {
        self.api.get()
    }

    /// The loop behind a function table, if the table is ours.
    pub unsafe fn from_api(api: *mut pa_mainloop_api) -> Option<Arc<Loop>> {
        let a = api.as_ref()?;
        if a.userdata.is_null() || a.quit as *const () != quit as *const () {
            return None;
        }
        let l = a.userdata as *const Loop;
        Arc::increment_strong_count(l);
        Some(Arc::from_raw(l))
    }

    fn wake(&self) {
        let one = 1u64;
        unsafe { libc::write(self.wake.as_raw_fd(), (&raw const one).cast(), 8) };
    }

    /// Runs `task` on the loop's thread, soon and in order.
    pub fn post(&self, task: impl FnOnce() + Send + 'static) {
        lock(&self.events).tasks.push_back(Box::new(task));
        self.wake();
    }

    /// Calls `f` whenever there is something to read from `fd`, or it was closed.
    pub fn watch(&self, fd: RawFd, f: impl Fn() + Send + Sync + 'static) {
        lock(&self.events).io.push(Box::new(pa_io_event {
            owner: self,
            serial: serial(),
            fd,
            events: PA_IO_EVENT_INPUT,
            call: Handler::Library(Arc::new(f)),
            data: std::ptr::null_mut(),
            destroy: None,
        }));
        self.wake();
    }

    /// Must come before `fd` is closed.
    pub fn unwatch(&self, fd: RawFd) {
        let mut gone = Vec::new();
        {
            let mut events = lock(&self.events);
            let ours = |e: &pa_io_event| e.fd == fd && matches!(e.call, Handler::Library(_));
            while let Some(i) = events.io.iter().position(|e| ours(e)) {
                gone.push(events.io.swap_remove(i));
            }
        }
        self.wake();
    }

    fn quit(&self) {
        lock(&self.events).quit = true;
        self.wake();
    }

    fn has_quit(&self) -> bool {
        lock(&self.events).quit
    }

    /// One round. `pause` waits with the program's lock released.
    fn turn(&self, pause: impl FnOnce(&mut [libc::pollfd], c_int)) {
        self.run_tasks();
        self.run_defers();
        let (mut fds, watched, timeout) = self.what_to_wait_for();
        pause(&mut fds, timeout);
        let mut count = 0u64;
        unsafe { libc::read(self.wake.as_raw_fd(), (&raw mut count).cast(), 8) };
        self.run_timers();
        for (e, polled) in watched.iter().zip(&fds[1..]) {
            if polled.revents != 0 {
                self.run_io(*e, polled.revents);
            }
        }
    }

    fn run_tasks(&self) {
        // Only those waiting now, so that tasks adding tasks can't hold up everything else.
        let waiting = lock(&self.events).tasks.len();
        for _ in 0..waiting {
            let Some(task) = lock(&self.events).tasks.pop_front() else {
                break;
            };
            task();
        }
    }

    fn run_defers(&self) {
        let all: Vec<*const pa_defer_event> = lock(&self.events)
            .defer
            .iter()
            .map(|e| &raw const **e)
            .collect();
        for e in all {
            let call = {
                let events = lock(&self.events);
                find!(events.defer, e)
                    .map(|i| &events.defer[i])
                    .filter(|e| e.enabled)
                    .map(|e| (e.call, e.data))
            };
            if let Some((f, data)) = call {
                unsafe { f(self.api(), e as *mut _, data) };
            }
        }
    }

    fn run_timers(&self) {
        let all: Vec<*const pa_time_event> = lock(&self.events)
            .time
            .iter()
            .map(|e| &raw const **e)
            .collect();
        for e in all {
            let call = {
                let mut events = lock(&self.events);
                let now = timeval::now();
                match find!(events.time, e) {
                    Some(i) if events.time[i].when.is_some_and(|t| t <= now) => {
                        let e = &mut events.time[i];
                        e.when.take().map(|when| (e.call, e.data, when))
                    }
                    _ => None,
                }
            };
            if let Some((f, data, when)) = call {
                unsafe { f(self.api(), e as *mut _, &when, data) };
            }
        }
    }

    fn run_io(&self, (e, serial): (*const pa_io_event, u32), revents: i16) {
        enum Call {
            Program(pa_io_event_cb_t, RawFd, *mut c_void),
            Library(Watcher),
        }
        let call = {
            let events = lock(&self.events);
            let found = find!(events.io, e).map(|i| &events.io[i]);
            found.filter(|e| e.serial == serial).map(|e| match &e.call {
                Handler::Program(f) => Call::Program(*f, e.fd, e.data),
                Handler::Library(f) => Call::Library(f.clone()),
            })
        };
        match call {
            Some(Call::Program(f, fd, data)) => unsafe {
                f(self.api(), e as *mut _, fd, from_poll(revents), data)
            },
            Some(Call::Library(f)) => f(),
            None => {}
        }
    }

    fn what_to_wait_for(&self) -> (Vec<libc::pollfd>, Vec<(*const pa_io_event, u32)>, c_int) {
        let events = lock(&self.events);
        let entry = |fd, events| libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let mut fds = vec![entry(self.wake.as_raw_fd(), libc::POLLIN)];
        fds.extend(events.io.iter().map(|e| entry(e.fd, to_poll(e.events))));
        let watched = events.io.iter().map(|e| (&raw const **e, e.serial));
        let watched = watched.collect();
        let busy =
            events.quit || !events.tasks.is_empty() || events.defer.iter().any(|e| e.enabled);
        let timeout = if busy {
            0
        } else {
            let now = timeval::now().micros();
            let next = events
                .time
                .iter()
                .filter_map(|e| Some(e.when?.micros() - now))
                .min();
            // Rounded up, or the last millisecond would be spent spinning.
            next.map_or(-1, |us| ((us.max(0) + 999) / 1000).min(60_000) as c_int)
        };
        (fds, watched, timeout)
    }

    /// Drops everything a program left behind, telling it as PulseAudio does.
    fn clear(&self) {
        let left = std::mem::take(&mut *lock(&self.events));
        let api = self.api();
        unsafe {
            for mut e in left.io {
                if let Some(f) = e.destroy {
                    f(api, &mut *e, e.data);
                }
            }
            for mut e in left.time {
                if let Some(f) = e.destroy {
                    f(api, &mut *e, e.data);
                }
            }
            for mut e in left.defer {
                if let Some(f) = e.destroy {
                    f(api, &mut *e, e.data);
                }
            }
        }
    }
}

fn to_poll(events: c_int) -> i16 {
    let mut p = 0;
    if events & PA_IO_EVENT_INPUT != 0 {
        p |= libc::POLLIN;
    }
    if events & PA_IO_EVENT_OUTPUT != 0 {
        p |= libc::POLLOUT;
    }
    p
}

fn from_poll(revents: i16) -> c_int {
    let mut e = 0;
    if revents & libc::POLLIN != 0 {
        e |= PA_IO_EVENT_INPUT;
    }
    if revents & libc::POLLOUT != 0 {
        e |= PA_IO_EVENT_OUTPUT;
    }
    if revents & libc::POLLHUP != 0 {
        e |= PA_IO_EVENT_HANGUP;
    }
    if revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
        e |= PA_IO_EVENT_ERROR;
    }
    e
}

// ---- The function table -------------------------------------------------------------------------

unsafe fn ours<'a>(api: *mut pa_mainloop_api) -> &'a Loop {
    &*((*api).userdata as *const Loop)
}

/// Adds an event and hands out its address.
macro_rules! add {
    ($l:expr, $list:ident, $event:expr) => {{
        let mut event = Box::new($event);
        let address = &raw mut *event;
        lock(&$l.events).$list.push(event);
        $l.wake();
        address
    }};
}

/// Changes an event, if it still exists.
macro_rules! change {
    ($e:expr, $list:ident, $found:ident => $change:expr) => {{
        let l = &*(*$e).owner;
        {
            let mut events = lock(&l.events);
            if let Some(i) = find!(events.$list, $e) {
                let $found = &mut events.$list[i];
                $change;
            }
        }
        l.wake();
    }};
}

/// Removes an event and tells the program that it is gone.
macro_rules! remove {
    ($e:expr, $list:ident) => {{
        let l = &*(*$e).owner;
        let gone = {
            let mut events = lock(&l.events);
            find!(events.$list, $e).map(|i| events.$list.swap_remove(i))
        };
        if let Some(mut e) = gone {
            if let Some(f) = e.destroy {
                f(l.api(), &mut *e, e.data);
            }
        }
        l.wake();
    }};
}

unsafe extern "C" fn io_new(
    api: *mut pa_mainloop_api,
    fd: c_int,
    events: c_int,
    call: Option<pa_io_event_cb_t>,
    data: *mut c_void,
) -> *mut pa_io_event {
    let (l, Some(call)) = (ours(api), call) else {
        return std::ptr::null_mut();
    };
    add!(
        l,
        io,
        pa_io_event {
            owner: l,
            serial: serial(),
            fd,
            events,
            call: Handler::Program(call),
            data,
            destroy: None,
        }
    )
}

unsafe extern "C" fn io_enable(e: *mut pa_io_event, events: c_int) {
    change!(e, io, found => found.events = events);
}

unsafe extern "C" fn io_free(e: *mut pa_io_event) {
    remove!(e, io);
}

unsafe extern "C" fn io_set_destroy(e: *mut pa_io_event, f: Option<pa_io_event_destroy_cb_t>) {
    change!(e, io, found => found.destroy = f);
}

unsafe extern "C" fn time_new(
    api: *mut pa_mainloop_api,
    when: *const timeval,
    call: Option<pa_time_event_cb_t>,
    data: *mut c_void,
) -> *mut pa_time_event {
    let (l, Some(call)) = (ours(api), call) else {
        return std::ptr::null_mut();
    };
    add!(
        l,
        time,
        pa_time_event {
            owner: l,
            when: when.as_ref().copied(),
            call,
            data,
            destroy: None,
        }
    )
}

unsafe extern "C" fn time_restart(e: *mut pa_time_event, when: *const timeval) {
    let when = when.as_ref().copied();
    change!(e, time, found => found.when = when);
}

unsafe extern "C" fn time_free(e: *mut pa_time_event) {
    remove!(e, time);
}

unsafe extern "C" fn time_set_destroy(
    e: *mut pa_time_event,
    f: Option<pa_time_event_destroy_cb_t>,
) {
    change!(e, time, found => found.destroy = f);
}

unsafe extern "C" fn defer_new(
    api: *mut pa_mainloop_api,
    call: Option<pa_defer_event_cb_t>,
    data: *mut c_void,
) -> *mut pa_defer_event {
    let (l, Some(call)) = (ours(api), call) else {
        return std::ptr::null_mut();
    };
    add!(
        l,
        defer,
        pa_defer_event {
            owner: l,
            enabled: true,
            call,
            data,
            destroy: None,
        }
    )
}

unsafe extern "C" fn defer_enable(e: *mut pa_defer_event, on: c_int) {
    change!(e, defer, found => found.enabled = on != 0);
}

unsafe extern "C" fn defer_free(e: *mut pa_defer_event) {
    remove!(e, defer);
}

unsafe extern "C" fn defer_set_destroy(
    e: *mut pa_defer_event,
    f: Option<pa_defer_event_destroy_cb_t>,
) {
    change!(e, defer, found => found.destroy = f);
}

unsafe extern "C" fn quit(api: *mut pa_mainloop_api, _result: c_int) {
    ours(api).quit();
}

// ---- The lock and the thread --------------------------------------------------------------------

/// The lock a program holds around its calls. The same thread may take it more than once.
struct Lock {
    mutex: UnsafeCell<libc::pthread_mutex_t>,
    signal: UnsafeCell<libc::pthread_cond_t>,
    /// The thread holding it, and how many times. Only its holder changes these.
    owner: AtomicUsize,
    depth: AtomicU32,
}

unsafe impl Send for Lock {}
unsafe impl Sync for Lock {}

impl Lock {
    /// Boxed, because the system's locks must not move once they are in use.
    fn new() -> Box<Lock> {
        let l = Box::new(Lock {
            mutex: UnsafeCell::new(libc::PTHREAD_MUTEX_INITIALIZER),
            signal: UnsafeCell::new(libc::PTHREAD_COND_INITIALIZER),
            owner: AtomicUsize::new(0),
            depth: AtomicU32::new(0),
        });
        unsafe {
            let mut kind: libc::pthread_mutexattr_t = std::mem::zeroed();
            libc::pthread_mutexattr_init(&mut kind);
            libc::pthread_mutexattr_settype(&mut kind, libc::PTHREAD_MUTEX_RECURSIVE);
            libc::pthread_mutex_init(l.mutex.get(), &kind);
            libc::pthread_mutexattr_destroy(&mut kind);
        }
        l
    }

    fn me() -> usize {
        unsafe { libc::pthread_self() as usize }
    }

    fn take(&self) {
        unsafe { libc::pthread_mutex_lock(self.mutex.get()) };
        self.owner.store(Lock::me(), Ordering::Relaxed);
        self.depth.fetch_add(1, Ordering::Relaxed);
    }

    /// Does nothing for a thread that doesn't hold it.
    fn release(&self) {
        if self.mine() == 0 {
            return;
        }
        if self.depth.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.owner.store(0, Ordering::Relaxed);
        }
        unsafe { libc::pthread_mutex_unlock(self.mutex.get()) };
    }

    /// How many times this thread holds it.
    fn mine(&self) -> u32 {
        if self.owner.load(Ordering::Relaxed) == Lock::me() {
            self.depth.load(Ordering::Relaxed)
        } else {
            0
        }
    }

    /// Sleeps until [`Lock::wake_all`], with the lock released.
    fn wait(&self) {
        let depth = self.mine();
        if depth == 0 {
            return;
        }
        self.depth.fetch_sub(1, Ordering::Relaxed);
        if depth == 1 {
            self.owner.store(0, Ordering::Relaxed);
        }
        unsafe { libc::pthread_cond_wait(self.signal.get(), self.mutex.get()) };
        self.owner.store(Lock::me(), Ordering::Relaxed);
        self.depth.fetch_add(1, Ordering::Relaxed);
    }

    fn wake_all(&self) {
        unsafe { libc::pthread_cond_broadcast(self.signal.get()) };
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        unsafe {
            libc::pthread_cond_destroy(self.signal.get());
            libc::pthread_mutex_destroy(self.mutex.get());
        }
    }
}

pub struct pa_threaded_mainloop {
    lock: Box<Lock>,
    events: Arc<Loop>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

#[no_mangle]
pub extern "C" fn pa_threaded_mainloop_new() -> *mut pa_threaded_mainloop {
    let Some(events) = Loop::new() else {
        return std::ptr::null_mut();
    };
    Box::into_raw(Box::new(pa_threaded_mainloop {
        lock: Lock::new(),
        events,
        thread: Mutex::new(None),
    }))
}

#[no_mangle]
pub unsafe extern "C" fn pa_threaded_mainloop_free(m: *mut pa_threaded_mainloop) {
    if m.is_null() {
        return;
    }
    pa_threaded_mainloop_stop(m);
    if lock(&(*m).thread).is_some() {
        return; // called from the loop's own thread, which still needs it
    }
    let m = Box::from_raw(m);
    m.events.clear();
}

#[no_mangle]
pub unsafe extern "C" fn pa_threaded_mainloop_start(m: *mut pa_threaded_mainloop) -> c_int {
    let Some(m) = m.as_ref() else {
        return -1;
    };
    let mut thread = lock(&m.thread);
    if thread.is_some() {
        return -1;
    }
    // `stop` always joins the thread, and `free` always stops first, so both outlive it.
    let (gate, events) = (&raw const *m.lock as usize, m.events.clone());
    let run = move || {
        let gate = unsafe { &*(gate as *const Lock) };
        gate.take();
        while !events.has_quit() {
            events.turn(|fds, timeout| {
                gate.release();
                unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
                gate.take();
            });
        }
        gate.release();
    };
    match std::thread::Builder::new()
        .name("encore-pulse".into())
        .spawn(run)
    {
        Ok(t) => {
            *thread = Some(t);
            0
        }
        Err(e) => {
            complain(format_args!("can't start the sound thread: {e}"));
            -1
        }
    }
}

/// PulseAudio requires the lock to be free here, and would hang otherwise. This one copes.
#[no_mangle]
pub unsafe extern "C" fn pa_threaded_mainloop_stop(m: *mut pa_threaded_mainloop) {
    let Some(m) = m.as_ref() else { return };
    m.events.quit();
    let mut running = lock(&m.thread);
    let me = std::thread::current().id();
    if running.as_ref().is_some_and(|t| t.thread().id() == me) {
        return; // it can't wait for itself, and ends after this callback
    }
    let Some(thread) = running.take() else {
        return;
    };
    drop(running);
    let held = m.lock.mine();
    (0..held).for_each(|_| m.lock.release());
    let _ = thread.join();
    (0..held).for_each(|_| m.lock.take());
}

#[no_mangle]
pub unsafe extern "C" fn pa_threaded_mainloop_lock(m: *mut pa_threaded_mainloop) {
    if let Some(m) = m.as_ref() {
        m.lock.take();
    }
}

#[no_mangle]
pub unsafe extern "C" fn pa_threaded_mainloop_unlock(m: *mut pa_threaded_mainloop) {
    if let Some(m) = m.as_ref() {
        m.lock.release();
    }
}

#[no_mangle]
pub unsafe extern "C" fn pa_threaded_mainloop_wait(m: *mut pa_threaded_mainloop) {
    if let Some(m) = m.as_ref() {
        m.lock.wait();
    }
}

/// `_wait_for_accept` would wait for a call to `pa_threaded_mainloop_accept`. Soloist doesn't look
/// that function up, so it can't mean it.
#[no_mangle]
pub unsafe extern "C" fn pa_threaded_mainloop_signal(
    m: *mut pa_threaded_mainloop,
    _wait_for_accept: c_int,
) {
    if let Some(m) = m.as_ref() {
        m.lock.wake_all();
    }
}

#[no_mangle]
pub unsafe extern "C" fn pa_threaded_mainloop_get_api(
    m: *mut pa_threaded_mainloop,
) -> *mut pa_mainloop_api {
    m.as_ref().map_or(std::ptr::null_mut(), |m| m.events.api())
}
