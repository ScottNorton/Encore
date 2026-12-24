//! PulseAudio's data types, laid out as its headers define them.

use std::ffi::{c_char, c_int, c_long, c_void};

pub type pa_usec_t = u64;
pub type pa_volume_t = u32;
pub type size_t = usize;

/// `struct timeval` with C's classic `long` fields. On 32 bit ARM those are 32 bits wide, which is
/// what Soloist's `arm32` build uses. It matters because [`pa_timing_info`] starts with one.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct timeval {
    pub tv_sec: c_long,
    pub tv_usec: c_long,
}

impl timeval {
    pub fn now() -> timeval {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        timeval {
            tv_sec: t.as_secs() as c_long,
            tv_usec: t.subsec_micros() as c_long,
        }
    }

    #[allow(clippy::unnecessary_cast)] // needed on 32 bit
    pub fn micros(&self) -> i64 {
        self.tv_sec as i64 * 1_000_000 + self.tv_usec as i64
    }
}

pub const PA_CHANNELS_MAX: usize = 32;
pub const PA_VOLUME_MUTED: pa_volume_t = 0;
pub const PA_VOLUME_NORM: pa_volume_t = 0x10000;
pub const PA_INVALID_INDEX: u32 = u32::MAX;

pub const PA_SAMPLE_FLOAT32LE: c_int = 5;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct pa_sample_spec {
    pub format: c_int,
    pub rate: u32,
    pub channels: u8,
}

pub const PA_CHANNEL_POSITION_MONO: c_int = 0;
pub const PA_CHANNEL_POSITION_FRONT_LEFT: c_int = 1;
pub const PA_CHANNEL_POSITION_FRONT_RIGHT: c_int = 2;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct pa_channel_map {
    pub channels: u8,
    pub map: [c_int; PA_CHANNELS_MAX],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct pa_cvolume {
    pub channels: u8,
    pub values: [pa_volume_t; PA_CHANNELS_MAX],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct pa_buffer_attr {
    pub maxlength: u32,
    pub tlength: u32,
    pub prebuf: u32,
    pub minreq: u32,
    pub fragsize: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct pa_timing_info {
    pub timestamp: timeval,
    pub synchronized_clocks: c_int,
    pub sink_usec: pa_usec_t,
    pub source_usec: pa_usec_t,
    pub transport_usec: pa_usec_t,
    pub playing: c_int,
    pub write_index_corrupt: c_int,
    pub write_index: i64,
    pub read_index_corrupt: c_int,
    pub read_index: i64,
    pub configured_sink_usec: pa_usec_t,
    pub configured_source_usec: pa_usec_t,
    pub since_underrun: i64,
}

#[repr(C)]
pub struct pa_sink_input_info {
    pub index: u32,
    pub name: *const c_char,
    pub owner_module: u32,
    pub client: u32,
    pub sink: u32,
    pub sample_spec: pa_sample_spec,
    pub channel_map: pa_channel_map,
    pub volume: pa_cvolume,
    pub buffer_usec: pa_usec_t,
    pub sink_usec: pa_usec_t,
    pub resample_method: *const c_char,
    pub driver: *const c_char,
    pub mute: c_int,
    pub proplist: *mut c_void,
    pub corked: c_int,
    pub has_volume: c_int,
    pub volume_writable: c_int,
    pub format: *mut c_void,
}

pub const PA_CONTEXT_UNCONNECTED: c_int = 0;
pub const PA_CONTEXT_CONNECTING: c_int = 1;
pub const PA_CONTEXT_READY: c_int = 4;
pub const PA_CONTEXT_FAILED: c_int = 5;
pub const PA_CONTEXT_TERMINATED: c_int = 6;

pub const PA_STREAM_UNCONNECTED: c_int = 0;
pub const PA_STREAM_CREATING: c_int = 1;
pub const PA_STREAM_READY: c_int = 2;
pub const PA_STREAM_FAILED: c_int = 3;
pub const PA_STREAM_TERMINATED: c_int = 4;

pub const PA_OPERATION_RUNNING: c_int = 0;
pub const PA_OPERATION_DONE: c_int = 1;
pub const PA_OPERATION_CANCELLED: c_int = 2;

pub const PA_STREAM_START_CORKED: c_int = 0x0001;

pub const PA_SUBSCRIPTION_MASK_SINK_INPUT: c_int = 0x0004;
pub const PA_SUBSCRIPTION_EVENT_SINK_INPUT: c_int = 0x0002;
pub const PA_SUBSCRIPTION_EVENT_NEW: c_int = 0x0000;
pub const PA_SUBSCRIPTION_EVENT_CHANGE: c_int = 0x0010;
pub const PA_SUBSCRIPTION_EVENT_REMOVE: c_int = 0x0020;

pub const PA_OK: c_int = 0;
pub const PA_ERR_INVALID: c_int = 3;
pub const PA_ERR_NOENTITY: c_int = 5;
pub const PA_ERR_CONNECTIONREFUSED: c_int = 6;
pub const PA_ERR_CONNECTIONTERMINATED: c_int = 11;
pub const PA_ERR_BADSTATE: c_int = 15;
pub const PA_ERR_NOTSUPPORTED: c_int = 19;

pub const PA_IO_EVENT_INPUT: c_int = 1;
pub const PA_IO_EVENT_OUTPUT: c_int = 2;
pub const PA_IO_EVENT_HANGUP: c_int = 4;
pub const PA_IO_EVENT_ERROR: c_int = 8;

// ---- Callbacks ----------------------------------------------------------------------------------

use crate::context::pa_context;
use crate::mainloop::{pa_defer_event, pa_io_event, pa_time_event};
use crate::stream::pa_stream;

pub type pa_io_event_cb_t =
    unsafe extern "C" fn(*mut pa_mainloop_api, *mut pa_io_event, c_int, c_int, *mut c_void);
pub type pa_io_event_destroy_cb_t =
    unsafe extern "C" fn(*mut pa_mainloop_api, *mut pa_io_event, *mut c_void);
pub type pa_time_event_cb_t =
    unsafe extern "C" fn(*mut pa_mainloop_api, *mut pa_time_event, *const timeval, *mut c_void);
pub type pa_time_event_destroy_cb_t =
    unsafe extern "C" fn(*mut pa_mainloop_api, *mut pa_time_event, *mut c_void);
pub type pa_defer_event_cb_t =
    unsafe extern "C" fn(*mut pa_mainloop_api, *mut pa_defer_event, *mut c_void);
pub type pa_defer_event_destroy_cb_t =
    unsafe extern "C" fn(*mut pa_mainloop_api, *mut pa_defer_event, *mut c_void);

pub type pa_context_notify_cb_t = unsafe extern "C" fn(*mut pa_context, *mut c_void);
pub type pa_context_success_cb_t = unsafe extern "C" fn(*mut pa_context, c_int, *mut c_void);
pub type pa_context_subscribe_cb_t = unsafe extern "C" fn(*mut pa_context, c_int, u32, *mut c_void);
pub type pa_sink_input_info_cb_t =
    unsafe extern "C" fn(*mut pa_context, *const pa_sink_input_info, c_int, *mut c_void);
pub type pa_stream_notify_cb_t = unsafe extern "C" fn(*mut pa_stream, *mut c_void);
pub type pa_stream_success_cb_t = unsafe extern "C" fn(*mut pa_stream, c_int, *mut c_void);
pub type pa_free_cb_t = unsafe extern "C" fn(*mut c_void);

/// The event loop as a table of functions, which a program may also use for events of its own.
#[repr(C)]
pub struct pa_mainloop_api {
    pub userdata: *mut c_void,
    pub io_new: unsafe extern "C" fn(
        *mut pa_mainloop_api,
        c_int,
        c_int,
        Option<pa_io_event_cb_t>,
        *mut c_void,
    ) -> *mut pa_io_event,
    pub io_enable: unsafe extern "C" fn(*mut pa_io_event, c_int),
    pub io_free: unsafe extern "C" fn(*mut pa_io_event),
    pub io_set_destroy: unsafe extern "C" fn(*mut pa_io_event, Option<pa_io_event_destroy_cb_t>),
    pub time_new: unsafe extern "C" fn(
        *mut pa_mainloop_api,
        *const timeval,
        Option<pa_time_event_cb_t>,
        *mut c_void,
    ) -> *mut pa_time_event,
    pub time_restart: unsafe extern "C" fn(*mut pa_time_event, *const timeval),
    pub time_free: unsafe extern "C" fn(*mut pa_time_event),
    pub time_set_destroy:
        unsafe extern "C" fn(*mut pa_time_event, Option<pa_time_event_destroy_cb_t>),
    pub defer_new: unsafe extern "C" fn(
        *mut pa_mainloop_api,
        Option<pa_defer_event_cb_t>,
        *mut c_void,
    ) -> *mut pa_defer_event,
    pub defer_enable: unsafe extern "C" fn(*mut pa_defer_event, c_int),
    pub defer_free: unsafe extern "C" fn(*mut pa_defer_event),
    pub defer_set_destroy:
        unsafe extern "C" fn(*mut pa_defer_event, Option<pa_defer_event_destroy_cb_t>),
    pub quit: unsafe extern "C" fn(*mut pa_mainloop_api, c_int),
}

// The offsets Soloist's builds were compiled with. A mistake here would make it read the wrong
// numbers without any error, so it must not compile.
#[cfg(target_pointer_width = "32")]
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<timeval>() == 8);
    assert!(offset_of!(pa_timing_info, sink_usec) == 16);
    assert!(offset_of!(pa_timing_info, write_index) == 48);
    assert!(offset_of!(pa_timing_info, read_index) == 64);
    assert!(size_of::<pa_timing_info>() == 96);
};
#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<timeval>() == 16);
    assert!(offset_of!(pa_timing_info, sink_usec) == 24);
    assert!(offset_of!(pa_timing_info, write_index) == 56);
    assert!(offset_of!(pa_timing_info, read_index) == 72);
    assert!(size_of::<pa_timing_info>() == 104);
};
const _: () = {
    use std::mem::size_of;
    assert!(size_of::<pa_sample_spec>() == 12);
    assert!(size_of::<pa_channel_map>() == 132);
    assert!(size_of::<pa_cvolume>() == 132);
    assert!(size_of::<pa_buffer_attr>() == 20);
};
