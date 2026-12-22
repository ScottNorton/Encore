//! The link that carries Spotify's sound into Encore.
//!
//! Spotify Soloist runs as its own user, locked into a folder in RAM, and plays through
//! `libpulse.so.0`. Encore supplies that library (the `encore-pulse` crate). It passes the sound
//! over a local socket to Encore's mixer. This crate holds the two things both ends must agree on:
//!
//! - [`wire`]: the messages. Encore reads them as untrusted input.
//! - [`clock`]: how much has been written and how much has been heard. Soloist waits for the last
//!   frame of a track to be heard, so this has to be exact.

#![forbid(unsafe_code)]

pub mod clock;
pub mod wire;

/// Where the library finds Encore, as seen from inside the locked folder.
pub const SOCKET_PATH: &str = "/run/encore-audio.sock";

/// Overrides [`SOCKET_PATH`] in tests. Encore clears Soloist's environment, so it is never set there.
pub const SOCKET_ENV: &str = "ENCORE_AUDIO_SOCKET";
