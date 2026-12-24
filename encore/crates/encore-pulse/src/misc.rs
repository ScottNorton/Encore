//! Volumes, times, error texts and property lists.

use crate::abi::*;
use std::ffi::{c_char, c_int, CStr};

/// Bytes of one frame, or 0 for a format PulseAudio doesn't have.
pub fn frame_size(spec: &pa_sample_spec) -> usize {
    let sample = match spec.format {
        0..=2 => 1,
        3 | 4 => 2,
        9 | 10 => 3,
        5..=8 | 11 | 12 => 4,
        _ => 0,
    };
    sample * spec.channels as usize
}

pub fn volume(channels: u8, v: pa_volume_t) -> pa_cvolume {
    let mut all = pa_cvolume {
        channels: channels.min(PA_CHANNELS_MAX as u8),
        values: [0; PA_CHANNELS_MAX],
    };
    all.values[..all.channels as usize].fill(v);
    all
}

#[no_mangle]
pub unsafe extern "C" fn pa_cvolume_set(
    a: *mut pa_cvolume,
    channels: u32,
    v: pa_volume_t,
) -> *mut pa_cvolume {
    if let Some(a) = a.as_mut() {
        *a = volume(channels.min(PA_CHANNELS_MAX as u32) as u8, v);
    }
    a
}

#[no_mangle]
pub unsafe extern "C" fn pa_cvolume_avg(a: *const pa_cvolume) -> pa_volume_t {
    let Some(a) = a.as_ref().filter(|a| a.channels > 0) else {
        return PA_VOLUME_MUTED;
    };
    let used = &a.values[..(a.channels as usize).min(PA_CHANNELS_MAX)];
    (used.iter().map(|v| *v as u64).sum::<u64>() / used.len() as u64) as pa_volume_t
}

#[no_mangle]
pub unsafe extern "C" fn pa_usec_to_bytes(t: pa_usec_t, spec: *const pa_sample_spec) -> size_t {
    spec.as_ref().map_or(0, |s| {
        (t as u128 * s.rate as u128 / 1_000_000) as usize * frame_size(s)
    })
}

#[no_mangle]
pub unsafe extern "C" fn pa_gettimeofday(tv: *mut timeval) -> *mut timeval {
    if let Some(tv) = tv.as_mut() {
        *tv = timeval::now();
    }
    tv
}

/// The time between two moments, whichever comes first.
#[no_mangle]
pub unsafe extern "C" fn pa_timeval_diff(a: *const timeval, b: *const timeval) -> pa_usec_t {
    match (a.as_ref(), b.as_ref()) {
        (Some(a), Some(b)) => a.micros().abs_diff(b.micros()),
        _ => 0,
    }
}

#[no_mangle]
pub extern "C" fn pa_strerror(error: c_int) -> *const c_char {
    let text: &CStr = match error.unsigned_abs() as c_int {
        PA_OK => c"OK",
        PA_ERR_INVALID => c"Invalid argument",
        PA_ERR_NOENTITY => c"No such entity",
        PA_ERR_CONNECTIONREFUSED => c"Connection refused",
        PA_ERR_CONNECTIONTERMINATED => c"Connection terminated",
        PA_ERR_BADSTATE => c"Bad state",
        PA_ERR_NOTSUPPORTED => c"Not supported",
        _ => c"Unknown error code",
    };
    text.as_ptr()
}

/// Descriptions a program attaches to its sound, such as its name. Encore has no use for them.
pub struct pa_proplist {
    entries: u32,
}

#[no_mangle]
pub extern "C" fn pa_proplist_new() -> *mut pa_proplist {
    Box::into_raw(Box::new(pa_proplist { entries: 0 }))
}

#[no_mangle]
pub unsafe extern "C" fn pa_proplist_free(p: *mut pa_proplist) {
    if !p.is_null() {
        drop(Box::from_raw(p));
    }
}

#[no_mangle]
pub unsafe extern "C" fn pa_proplist_sets(
    p: *mut pa_proplist,
    key: *const c_char,
    value: *const c_char,
) -> c_int {
    match p.as_mut() {
        Some(p) if !key.is_null() && !value.is_null() => {
            p.entries += 1;
            0
        }
        _ => -1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CD: pa_sample_spec = pa_sample_spec {
        format: PA_SAMPLE_FLOAT32LE,
        rate: 44_100,
        channels: 2,
    };

    #[test]
    fn sizes_and_times() {
        unsafe {
            assert_eq!(pa_usec_to_bytes(1_000_000, &CD), 352_800);
            assert_eq!(pa_usec_to_bytes(1, &CD), 0, "less than a frame");
            assert_eq!(pa_usec_to_bytes(1, std::ptr::null()), 0);
            let at = |tv_sec, tv_usec| timeval { tv_sec, tv_usec };
            assert_eq!(pa_timeval_diff(&at(2, 100), &at(1, 999_900)), 200);
            assert_eq!(pa_timeval_diff(&at(1, 999_900), &at(2, 100)), 200);
            let mut now = timeval::default();
            assert_eq!(pa_gettimeofday(&mut now), &raw mut now);
            assert!(now.tv_sec > 1_700_000_000 && now.tv_usec < 1_000_000);
        }
    }

    #[test]
    fn volumes_and_the_rest() {
        unsafe {
            let mut v = volume(0, 0);
            assert_eq!(pa_cvolume_avg(&v), PA_VOLUME_MUTED);
            pa_cvolume_set(&mut v, 2, PA_VOLUME_NORM);
            assert_eq!((v.channels, pa_cvolume_avg(&v)), (2, PA_VOLUME_NORM));
            v.values[0] = 0;
            assert_eq!(pa_cvolume_avg(&v), PA_VOLUME_NORM / 2);
            pa_cvolume_set(&mut v, 1000, 5);
            assert_eq!(v.channels as usize, PA_CHANNELS_MAX, "never past the end");

            let p = pa_proplist_new();
            assert_eq!(pa_proplist_sets(p, c"a".as_ptr(), c"b".as_ptr()), 0);
            assert_eq!(pa_proplist_sets(p, std::ptr::null(), c"b".as_ptr()), -1);
            pa_proplist_free(p);
            pa_proplist_free(std::ptr::null_mut());

            for e in [-PA_ERR_BADSTATE, PA_ERR_BADSTATE] {
                assert_eq!(CStr::from_ptr(pa_strerror(e)), c"Bad state");
            }
            assert!(!pa_strerror(c_int::MIN).is_null());
        }
    }
}
