//! What the app's native side and the dashboard inside it tell each other.
//!
//! In the desktop and phone app the dashboard has no connection to the speaker of its own.
//! It asks the app, and the app talks to the speaker (`encore-link`).

use serde::{Deserialize, Serialize};
use std::fmt;

/// The speaker's answer to one request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub status: u16,
    pub body: String,
}

impl Answer {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Something that happened on the live connection to the speaker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", content = "text", rename_all = "snake_case")]
pub enum SocketEvent {
    Message(String),
    Closed,
}

/// Why the app has no connection to the speaker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LinkError {
    /// What was typed is not an address.
    BadAddress,
    /// Nothing answers there, or the connection broke.
    Unreachable { detail: String },
    /// The app has never been connected to this speaker, so the owner has to agree.
    NewSpeaker { fingerprint: String },
    /// Something else answers than the speaker the app remembers for this address.
    Changed {
        expected: String,
        found: String,
        /// The app does know what answers, from another address.
        known: bool,
    },
    /// The certificate is right but its dates are not.
    Dates,
    /// What answers has no certificate authority of its own, as every working speaker does.
    NotASpeaker,
    /// The list of remembered speakers can't be read or written.
    Memory { detail: String },
}

impl LinkError {
    /// Trying again does not help. The owner has to decide or repair something first.
    pub fn needs_owner(&self) -> bool {
        !matches!(self, LinkError::Unreachable { .. })
    }
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            LinkError::BadAddress => write!(f, "That is not an IP address or hostname"),
            LinkError::Unreachable { .. } => write!(f, "Could not reach speaker"),
            LinkError::NewSpeaker { .. } => write!(
                f,
                "You have not used this speaker with the app before, or you have just reset it. \
                 If you expected a speaker you already use, cancel: another device on your \
                 network may be posing as it."
            ),
            LinkError::Changed { known: true, .. } => write!(
                f,
                "Another of your speakers answers at this address now. That happens when the \
                 router hands out new addresses, or after a factory reset."
            ),
            LinkError::Changed { known: false, .. } => write!(
                f,
                "This speaker's certificate has changed. That is normal after a factory reset, \
                 or if it is a different speaker. If nothing like that happened, cancel: \
                 another device on your network may be posing as your speaker."
            ),
            LinkError::Dates => write!(
                f,
                "The speaker's certificate is not valid today. Check the date on this device. \
                 If it is right, open the speaker in a browser and update its firmware."
            ),
            LinkError::NotASpeaker => write!(
                f,
                "What answers there can't prove that it is a speaker. If it is yours, restart \
                 it. If that doesn't help, open it in a browser."
            ),
            LinkError::Memory { detail } => write!(
                f,
                "The app can't use its list of remembered speakers, so it can't tell whether \
                 this is yours: {detail}"
            ),
        }
    }
}

impl std::error::Error for LinkError {}
