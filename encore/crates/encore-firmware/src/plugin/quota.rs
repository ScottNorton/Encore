//! A limit for lines in the log that someone else can cause. The log is on flash, and what matters
//! should still be in there when somebody looks.

use super::lock;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::warn;

pub struct Quota {
    whose: &'static str,
    lines: u32,
    /// Since when, and how many lines since then.
    used: Mutex<Option<(Instant, u32)>>,
}

impl Quota {
    const LINES: u32 = 12;
    const PERIOD: Duration = Duration::from_secs(300);

    pub const fn new(whose: &'static str) -> Quota {
        Quota::of(whose, Quota::LINES)
    }

    /// The same for someone who has more to tell.
    pub const fn of(whose: &'static str, lines: u32) -> Quota {
        let used = Mutex::new(None);
        Quota { whose, lines, used }
    }

    pub fn whose(&self) -> &'static str {
        self.whose
    }

    /// Whether there is room for one more line.
    pub fn take(&self) -> bool {
        self.take_at(Instant::now())
    }

    fn take_at(&self, now: Instant) -> bool {
        let mut used = lock(&self.used);
        let (since, lines) = match *used {
            Some((since, lines)) if now.duration_since(since) < Quota::PERIOD => (since, lines + 1),
            _ => (now, 1),
        };
        *used = Some((since, lines));
        if lines == self.lines + 1 {
            let whose = self.whose;
            warn!("{whose}: too much to log, leaving out the next few minutes");
        }
        lines <= self.lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_can_fill_the_log() {
        let (quota, start) = (Quota::new("Someone"), Instant::now());
        let at = |seconds| start + Duration::from_secs(seconds);
        let lines = (0..100).filter(|i| quota.take_at(at(*i))).count();
        assert_eq!(lines, Quota::LINES as usize);
        assert!(!quota.take_at(at(299)));
        assert!(quota.take_at(at(300)));
    }
}
