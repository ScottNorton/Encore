//! Waiting for someone to press a button on the speaker.
//!
//! The dashboard has no login, so a request from the network proves nothing. A press does:
//! whoever presses is standing at the speaker. The rules here keep the press tied to the
//! request the owner is looking at:
//!
//! - One request at a time. A second one is refused, never swapped in.
//! - After a request ends, nobody can start another for a moment. Otherwise a press that comes
//!   just too late could confirm a stranger's request that slipped in behind it.
//! - Only a press made after the request counts, not one the button controller still had queued.
//! - `pressed` is only called from the loop in `led.rs` that reads the button controller. The
//!   debug API can write to that controller's serial port. It is off while a request waits, and
//!   once it was used, requests are refused until the next restart: a command can still be
//!   queued long after its own request has ended.

use rand::RngCore;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// How long a request waits for the press.
pub const WAIT: Duration = Duration::from_secs(60);
/// How long nobody can make a new request after one has ended.
const PAUSE: Duration = Duration::from_secs(10);
/// The button is read 30 times a second. The longest pause is the ring's start animation.
const BUTTON_SILENT: Duration = Duration::from_secs(10);

/// Names a request. Only the page that made it knows it.
pub type Id = String;

/// Nobody can guess it.
pub fn new_id() -> anyhow::Result<Id> {
    let mut random = [0u8; 16];
    rand::rngs::OsRng
        .try_fill_bytes(&mut random)
        .map_err(|e| anyhow::anyhow!("no random id: {e}"))?;
    Ok(random.iter().map(|b| format!("{b:02x}")).collect())
}

/// Why a request can't start now.
#[derive(Debug, PartialEq)]
pub enum Refusal {
    /// Another request is waiting for the press.
    Busy,
    /// The last one has only just ended.
    TooSoon { seconds: u64 },
    /// The button isn't being read, so a press would go unnoticed.
    NoButton,
    /// Someone has used the debug API on the hardware since the last start.
    HardwareTools,
}

/// How a request is doing.
#[derive(Clone, Debug, PartialEq)]
pub enum Progress {
    Waiting {
        seconds: u64,
    },
    Working,
    Done,
    Failed(String),
    Expired,
    Cancelled,
    /// Not a request this speaker knows, or one that is long over.
    Unknown,
}

enum Phase {
    Idle,
    Waiting {
        id: Id,
        until: Instant,
        /// The controller had no older events left.
        armed: bool,
        pressed: oneshot::Sender<()>,
    },
    Working {
        id: Id,
    },
}

struct Inner {
    phase: Phase,
    /// How the last request ended, for the page that is still asking.
    last: Option<(Id, Progress)>,
    pause_until: Option<Instant>,
    /// Since when, and when last.
    button_read_since: Option<Instant>,
    button_read: Option<Instant>,
    hardware_tools_used: bool,
}

pub struct Press(Mutex<Inner>);

/// There is only one button, so there is only one of these, whatever is to be confirmed.
pub static PRESS: Press = Press::new();

impl Press {
    pub const fn new() -> Self {
        Self(Mutex::new(Inner {
            phase: Phase::Idle,
            last: None,
            pause_until: None,
            button_read_since: None,
            button_read: None,
            hardware_tools_used: false,
        }))
    }

    /// Every access goes through here, so a request is over the moment its time is up.
    fn at(&self, now: Instant) -> MutexGuard<'_, Inner> {
        let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Phase::Waiting { until, .. } = &inner.phase {
            if now >= *until {
                inner.end(now, Progress::Expired);
            }
        }
        inner
    }

    /// Would `begin` accept a request now?
    pub fn check(&self, now: Instant) -> Result<(), Refusal> {
        self.at(now).check(now)
    }

    /// Start waiting. The receiver gets a value on the press, and an error if none comes.
    pub fn begin(&self, now: Instant, id: Id) -> Result<oneshot::Receiver<()>, Refusal> {
        let mut inner = self.at(now);
        inner.check(now)?;
        let (pressed, receiver) = oneshot::channel();
        inner.phase = Phase::Waiting {
            id,
            until: now + WAIT,
            armed: false,
            pressed,
        };
        Ok(receiver)
    }

    /// The controller was read and had nothing to report.
    pub fn no_event(&self, now: Instant) {
        let mut inner = self.at(now);
        inner.button_was_read(now);
        if let Phase::Waiting { armed, .. } = &mut inner.phase {
            *armed = true;
        }
    }

    /// The controller reported the button press. Returns whether a request was waiting for it.
    pub fn pressed(&self, now: Instant) -> bool {
        let mut inner = self.at(now);
        inner.button_was_read(now);
        if !matches!(inner.phase, Phase::Waiting { armed: true, .. }) {
            return false;
        }
        let Phase::Waiting { id, pressed, .. } = std::mem::replace(&mut inner.phase, Phase::Idle)
        else {
            return false;
        };
        inner.phase = Phase::Working { id };
        if pressed.send(()).is_err() {
            inner.end(now, Progress::Failed("The request was dropped".into()));
        }
        true
    }

    /// Record how the confirmed change went.
    pub fn finish(&self, now: Instant, result: Result<(), String>) {
        let mut inner = self.at(now);
        if matches!(inner.phase, Phase::Working { .. }) {
            inner.end(
                now,
                result.map_or_else(Progress::Failed, |()| Progress::Done),
            );
        }
    }

    /// Stop waiting. Only works for whoever knows the request's id.
    pub fn cancel(&self, now: Instant, which: &str) {
        let mut inner = self.at(now);
        if matches!(&inner.phase, Phase::Waiting { id, .. } if id == which) {
            inner.end(now, Progress::Cancelled);
        }
    }

    pub fn progress(&self, now: Instant, which: &str) -> Progress {
        let inner = self.at(now);
        match (&inner.phase, &inner.last) {
            (Phase::Waiting { id, until, .. }, _) if id == which => Progress::Waiting {
                seconds: (*until - now).as_secs(),
            },
            (Phase::Working { id }, _) if id == which => Progress::Working,
            (_, Some((id, progress))) if id == which => progress.clone(),
            _ => Progress::Unknown,
        }
    }

    /// Is any request waiting for the press?
    pub fn is_waiting(&self, now: Instant) -> bool {
        matches!(self.at(now).phase, Phase::Waiting { .. })
    }

    /// Whether it can only have been a real button that the controller reports now, whichever one. The
    /// debug API could have made it say so, also shortly before the last restart.
    pub fn is_certain(&self, now: Instant) -> bool {
        let inner = self.at(now);
        let since = inner.button_read_since;
        !inner.hardware_tools_used && since.is_some_and(|since| now >= since + PAUSE)
    }

    /// May the debug API touch the hardware? Not while a request waits. If it `changes`
    /// something, there can be no request until the next restart.
    pub fn allow_hardware_tools(&self, now: Instant, changes: bool) -> bool {
        let mut inner = self.at(now);
        if !matches!(inner.phase, Phase::Idle) {
            return false;
        }
        inner.hardware_tools_used |= changes;
        true
    }
}

impl Inner {
    fn button_was_read(&mut self, now: Instant) {
        // A restart ends a request too, so there is a pause after it as well.
        if self.button_read.is_none() {
            self.pause_until = Some(now + PAUSE);
            self.button_read_since = Some(now);
        }
        self.button_read = Some(now);
    }

    fn check(&self, now: Instant) -> Result<(), Refusal> {
        if !matches!(self.phase, Phase::Idle) {
            return Err(Refusal::Busy);
        }
        if let Some(until) = self.pause_until.filter(|until| now < *until) {
            let seconds = (until - now).as_secs() + 1;
            return Err(Refusal::TooSoon { seconds });
        }
        if self.hardware_tools_used {
            return Err(Refusal::HardwareTools);
        }
        if self
            .button_read
            .is_none_or(|read| now >= read + BUTTON_SILENT)
        {
            return Err(Refusal::NoButton);
        }
        Ok(())
    }

    fn end(&mut self, now: Instant, how: Progress) {
        let (Phase::Waiting { id, .. } | Phase::Working { id }) =
            std::mem::replace(&mut self.phase, Phase::Idle)
        else {
            return;
        };
        self.last = Some((id, how));
        self.pause_until = Some(now + PAUSE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// A speaker whose button is being read, some time after it started.
    fn ready() -> (Press, Instant) {
        let (press, start) = (Press::new(), Instant::now());
        press.no_event(start);
        let now = start + PAUSE;
        press.no_event(now);
        (press, now)
    }

    fn begin(press: &Press, now: Instant, id: &str) -> oneshot::Receiver<()> {
        press.begin(now, id.into()).unwrap()
    }

    #[test]
    fn a_press_confirms_the_request() {
        let (press, now) = ready();
        let mut rx = begin(&press, now, "a");
        assert!(press.is_waiting(now));
        press.no_event(now);
        assert!(rx.try_recv().is_err());
        assert!(press.pressed(now + secs(5)));
        assert!(rx.try_recv().is_ok());
        assert_eq!(press.progress(now + secs(5), "a"), Progress::Working);
        press.finish(now + secs(6), Ok(()));
        assert_eq!(press.progress(now + secs(6), "a"), Progress::Done);
    }

    #[test]
    fn a_press_without_a_request_does_nothing() {
        let (press, now) = ready();
        assert!(!press.pressed(now));
        let mut rx = begin(&press, now, "a");
        press.no_event(now);
        assert!(rx.try_recv().is_err());
        assert!(press.is_waiting(now));
    }

    #[test]
    fn a_press_from_before_the_request_does_not_count() {
        let (press, now) = ready();
        let mut rx = begin(&press, now, "a");
        // Still queued in the controller: it comes before the first empty read.
        assert!(!press.pressed(now));
        assert!(rx.try_recv().is_err());
        press.no_event(now);
        assert!(press.pressed(now));
    }

    #[test]
    fn a_second_request_cannot_replace_the_first() {
        let (press, now) = ready();
        let mut owner = begin(&press, now, "owner");
        press.no_event(now);
        let stranger = press.begin(now + secs(1), "stranger".into());
        assert_eq!(stranger.unwrap_err(), Refusal::Busy);
        press.cancel(now + secs(1), "stranger");
        press.cancel(now + secs(1), "");
        assert!(press.pressed(now + secs(2)));
        assert!(owner.try_recv().is_ok());
        assert_eq!(press.progress(now + secs(2), "stranger"), Progress::Unknown);
        // Nor while the change is being made.
        assert_eq!(press.check(now + secs(2)), Err(Refusal::Busy));
    }

    #[test]
    fn a_late_press_confirms_nobody() {
        let (press, now) = ready();
        let mut owner = begin(&press, now, "owner");
        press.no_event(now + WAIT - secs(1));
        let late = now + WAIT;
        assert_eq!(
            press.begin(late, "stranger".into()).unwrap_err(),
            Refusal::TooSoon { seconds: 11 }
        );
        assert!(!press.pressed(late + secs(1)));
        assert!(owner.try_recv().is_err());
        assert_eq!(press.progress(late + secs(1), "owner"), Progress::Expired);
        press.no_event(late + PAUSE);
        assert_eq!(press.check(late + PAUSE), Ok(()));
    }

    #[test]
    fn there_is_a_pause_after_every_ending() {
        for ending in ["cancel", "done", "failed"] {
            let (press, now) = ready();
            let _rx = begin(&press, now, "a");
            press.no_event(now);
            match ending {
                "cancel" => press.cancel(now, "a"),
                _ => {
                    press.pressed(now);
                    let result = if ending == "done" {
                        Ok(())
                    } else {
                        Err("x".into())
                    };
                    press.finish(now, result);
                }
            }
            let refused = press.check(now + secs(1));
            assert!(matches!(refused, Err(Refusal::TooSoon { .. })), "{ending}");
        }
    }

    #[test]
    fn needs_a_button_that_is_being_read() {
        let (press, now) = (Press::new(), Instant::now());
        assert_eq!(press.check(now), Err(Refusal::NoButton));
        let (press, now) = ready();
        assert_eq!(press.check(now), Ok(()));
        assert_eq!(press.check(now + BUTTON_SILENT), Err(Refusal::NoButton));
    }

    #[test]
    fn there_is_a_pause_after_a_restart() {
        let (press, start) = (Press::new(), Instant::now());
        press.no_event(start);
        press.no_event(start + secs(9));
        let refused = press.check(start + secs(9));
        assert_eq!(refused, Err(Refusal::TooSoon { seconds: 2 }));
        press.no_event(start + PAUSE);
        assert_eq!(press.check(start + PAUSE), Ok(()));
    }

    #[test]
    fn a_button_is_only_certain_if_nothing_else_can_look_like_it() {
        let (press, start) = (Press::new(), Instant::now());
        assert!(!press.is_certain(start));
        press.no_event(start);
        assert!(!press.is_certain(start + secs(9)));
        assert!(press.is_certain(start + PAUSE));
        assert!(press.allow_hardware_tools(start + PAUSE, false));
        assert!(press.is_certain(start + PAUSE));
        assert!(press.allow_hardware_tools(start + PAUSE, true));
        assert!(!press.is_certain(start + secs(3600)));
    }

    #[test]
    fn hardware_tools_and_requests_exclude_each_other() {
        let (press, now) = ready();
        assert!(press.allow_hardware_tools(now, false));
        let _rx = begin(&press, now, "a");
        assert!(!press.allow_hardware_tools(now, false));
        assert!(!press.allow_hardware_tools(now, true));

        let (press, now) = ready();
        assert!(press.allow_hardware_tools(now, true));
        let later = now + secs(3600);
        press.no_event(later);
        assert_eq!(press.check(later), Err(Refusal::HardwareTools));
    }
}
