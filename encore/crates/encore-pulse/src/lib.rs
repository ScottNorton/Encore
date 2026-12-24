//! A `libpulse.so.0` for Spotify Soloist that plays into Encore.
//!
//! Soloist can only play through PipeWire or PulseAudio, and the speaker has neither. It loads
//! `libpulse.so.0` and looks up 48 functions by name. This library provides those 48, no more, and
//! hands the sound to Encore over a local socket (see `encore-audio-link`). Soloist itself is not
//! changed in any way.
//!
//! The functions behave as PulseAudio's documentation and source describe, including what happens
//! at once and what happens later on the event loop's thread. Where a program could tell the
//! difference, the comment next to the function says so.
//!
//! **Locking.** PulseAudio wants its loop locked around every call. This library doesn't rely on
//! that: everything shared sits behind a short internal lock, which is never held during a
//! callback, so a missing lock on Soloist's side can neither corrupt memory nor deadlock.
//!
//! The list of functions and several hard-won details about what Soloist expects come from
//! foonerd's MIT-licensed shim for Volumio: <https://github.com/foonerd/alsa_soloist_connect>.

#![cfg(target_os = "linux")]
#![allow(non_camel_case_types)]
// The functions follow PulseAudio's documentation. Their one shared rule is that pointers come
// from this library or are valid for the call, as in any C interface.
#![allow(clippy::missing_safety_doc)]

pub mod abi;
pub mod context;
pub mod mainloop;
pub mod misc;
pub mod stream;

use std::sync::{Mutex, MutexGuard};

/// Locks even after a panic elsewhere. The library is built to abort on panic, so this only
/// matters to tests.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Shows up in Encore's log, next to Soloist's own messages.
fn complain(what: std::fmt::Arguments) {
    eprintln!("encore-pulse: {what}");
}
