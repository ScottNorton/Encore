//! What the ring shows about the assistant.
//!
//! Speech may only leave the speaker while people can see it. So the ring says what it really
//! shows, and [`Ring::is_lit`] is asked before any sound is passed on.

use crate::plugin::lock;
use encore_common::protocol::LedAnimation;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Light {
    #[default]
    Dark,
    /// Home Assistant listens for the wake word: one dim light, for as long as it does.
    Armed,
    Listening,
    Thinking,
    Speaking,
    /// A timer is over.
    Ringing,
    Failed,
}

impl Light {
    /// Whether it needs the whole ring. While it only waits for the wake word, everything else is shown
    /// as usual, except for the light in the middle.
    pub fn fills_ring(self) -> bool {
        !matches!(self, Light::Dark | Light::Armed)
    }

    /// Harman's file for it.
    pub fn stock(self) -> Option<&'static str> {
        match self {
            Light::Dark | Light::Armed => None,
            Light::Listening => Some("L_101_c_listening"),
            Light::Thinking => Some("L_104_c_thinking"),
            Light::Speaking => Some("L_105_c_cortanaspeaking"),
            Light::Ringing => Some("L_112_c_timer"),
            Light::Failed => Some("L_108_c_error"),
        }
    }

    /// The same as an animation. `level` is how loud the assistant speaks, from 0 to 100.
    pub fn classic(self, level: u8) -> Option<LedAnimation> {
        match self {
            Light::Dark | Light::Armed => None,
            Light::Listening => Some(LedAnimation::ClassicListening),
            Light::Thinking => Some(LedAnimation::ClassicThinking),
            Light::Speaking => Some(LedAnimation::ClassicSpeaking { level }),
            Light::Ringing | Light::Failed => Some(LedAnimation::ClassicError),
        }
    }
}

/// What to show, and how.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Look {
    pub light: Light,
    /// Encore's own animations, even if there is a file from Harman.
    pub classic: bool,
}

/// Harman's animations are handed over in pieces, up to 528 ms apart. If the ring hasn't drawn for
/// longer than that, nobody knows what it shows.
const FRESH: Duration = Duration::from_millis(700);

/// Shared by the assistant, which says what to show, and the ring, which says what it shows.
#[derive(Clone, Default)]
pub struct Ring(Arc<Mutex<Inner>>);

#[derive(Default)]
struct Inner {
    look: Look,
    level: u8,
    shown: Option<(Light, Instant)>,
}

impl Ring {
    pub fn show(&self, look: Look) {
        lock(&self.0).look = look;
    }

    pub fn set_level(&self, level: u8) {
        lock(&self.0).level = level;
    }

    /// What to draw next, and how loud the assistant speaks.
    pub fn look(&self) -> (Look, u8) {
        let inner = lock(&self.0);
        (inner.look, inner.level)
    }

    /// The ring has just drawn this.
    pub fn drawn(&self, light: Light) {
        lock(&self.0).shown = Some((light, Instant::now()));
    }

    /// Whether people can see right now that somebody listens.
    pub fn is_lit(&self) -> bool {
        let inner = lock(&self.0);
        let shown = inner.shown.filter(|(_, at)| at.elapsed() < FRESH);
        let tells = |light| matches!(light, Light::Armed | Light::Listening);
        // From one to the other, people see all the time that somebody listens.
        tells(inner.look.light) && shown.is_some_and(|(light, _)| tells(light))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_only_lit_while_the_ring_really_shows_it() {
        let ring = Ring::default();
        let show = |light| {
            ring.show(Look {
                light,
                classic: false,
            })
        };
        assert!(!ring.is_lit());
        show(Light::Armed);
        assert!(!ring.is_lit(), "not drawn yet");
        ring.drawn(Light::Armed);
        assert!(ring.is_lit());
        show(Light::Listening);
        assert!(ring.is_lit(), "it goes on");
        show(Light::Thinking);
        assert!(!ring.is_lit());
        show(Light::Listening);
        ring.drawn(Light::Listening);
        assert!(ring.is_lit());
        std::thread::sleep(FRESH + Duration::from_millis(50));
        assert!(!ring.is_lit(), "the ring has stopped");
        show(Light::Thinking);
        ring.drawn(Light::Thinking);
        assert!(!ring.is_lit(), "this doesn't say that somebody listens");
    }
}
