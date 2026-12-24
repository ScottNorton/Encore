//! Limits log lines that anyone on the network can cause. The log is on flash.

use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::warn;

/// Lines per window. The last one says that more are left out.
const LINES: u32 = 5;
const WINDOW: Duration = Duration::from_secs(60 * 60);
/// A header can be very long, so each message is cut off here.
const MAX_CHARS: usize = 200;

/// Lets a few warnings through, then none until an hour after the first.
pub struct LogLimit(Mutex<Option<Window>>);

struct Window {
    start: Instant,
    lines: u32,
}

impl LogLimit {
    pub const fn new() -> Self {
        Self(Mutex::new(None))
    }

    pub fn warn(&self, message: &str) {
        if let Some(line) = self.line(message, Instant::now()) {
            warn!("{}", line);
        }
    }

    /// What to log for `message` at `now`, if anything.
    fn line(&self, message: &str, now: Instant) -> Option<String> {
        let mut window = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let lines = match &*window {
            Some(w) if now.duration_since(w.start) < WINDOW => w.lines,
            _ => {
                *window = Some(Window {
                    start: now,
                    lines: 0,
                });
                0
            }
        };
        if lines >= LINES {
            return None;
        }
        if let Some(w) = window.as_mut() {
            w.lines += 1;
        }
        let mut line: String = message.chars().take(MAX_CHARS).collect();
        if lines + 1 == LINES {
            line.push_str(" (leaving out more of these for up to an hour)");
        }
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_a_few_lines_and_says_once_that_more_are_left_out() {
        let limit = LogLimit::new();
        let start = Instant::now();
        // One refusal every ten seconds for just under an hour.
        let lines: Vec<String> = (0..360)
            .filter_map(|i| limit.line("refused", start + Duration::from_secs(i * 10)))
            .collect();
        assert_eq!(lines.len(), LINES as usize);
        let (last, first) = lines.split_last().unwrap();
        assert!(first.iter().all(|l| l == "refused"));
        assert!(last.contains("leaving out more"));
    }

    #[test]
    fn logs_again_in_the_next_window() {
        let limit = LogLimit::new();
        let start = Instant::now();
        for _ in 0..100 {
            limit.line("refused", start);
        }
        assert_eq!(limit.line("refused", start), None);
        let line = limit.line("refused", start + WINDOW);
        assert_eq!(line.as_deref(), Some("refused"));
    }

    #[test]
    fn cuts_long_messages() {
        let line = LogLimit::new().line(&"ä".repeat(100_000), Instant::now());
        assert_eq!(line.unwrap().chars().count(), MAX_CHARS);
    }
}
