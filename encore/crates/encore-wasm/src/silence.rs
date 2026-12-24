//! Notices that the speaker has gone silent.
//!
//! It says something every second. But when it restarts or loses its power it says no goodbye, and
//! a browser may take minutes to find out that the connection is dead, or never do.

/// How often to look, in milliseconds.
pub const EVERY: i32 = 5_000;
/// After looking in vain this many times in a row, the connection is dead.
const PATIENCE: u8 = 3;

pub struct Silence {
    has_heard: bool,
    in_vain: u8,
    last_look: f64,
}

impl Silence {
    /// Starts with a new connection. Times are in milliseconds.
    pub fn new(now: f64) -> Self {
        Self {
            has_heard: false,
            in_vain: 0,
            last_look: now,
        }
    }

    pub fn heard(&mut self) {
        self.has_heard = true;
    }

    /// Looks whether anything has come since the last time. True once the connection is dead.
    ///
    /// A page in the background gets its timers late, and a sleeping device none at all. That is
    /// no silence of the speaker's, so after a late look it all starts over.
    pub fn is_dead(&mut self, now: f64) -> bool {
        let every = f64::from(EVERY);
        let in_time = (0.0..every * 2.0).contains(&(now - self.last_look));
        self.last_look = now;
        if std::mem::take(&mut self.has_heard) || !in_time {
            self.in_vain = 0;
        } else {
            self.in_vain += 1;
        }
        self.in_vain >= PATIENCE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Looks after each of these pauses, in seconds, and says at which look it was dead.
    fn dead_at(silence: &mut Silence, pauses: &[f64]) -> Option<usize> {
        pauses
            .iter()
            .position(|pause| silence.is_dead(silence.last_look + pause * 1000.0))
    }

    #[test]
    fn dead_after_fifteen_seconds() {
        let mut silence = Silence::new(1000.0);
        assert_eq!(dead_at(&mut silence, &[5.0, 5.0, 5.0]), Some(2));
    }

    #[test]
    fn every_sign_of_life_counts() {
        let mut silence = Silence::new(0.0);
        for _ in 0..10 {
            assert_eq!(dead_at(&mut silence, &[5.0, 5.0]), None);
            silence.heard();
            assert_eq!(dead_at(&mut silence, &[5.0]), None);
        }
    }

    #[test]
    fn time_asleep_is_no_silence() {
        let mut silence = Silence::new(0.0);
        assert_eq!(dead_at(&mut silence, &[5.0, 5.0, 3600.0]), None);
        // Awake again, and still nothing.
        assert_eq!(dead_at(&mut silence, &[5.0, 5.0, 5.0]), Some(2));
    }

    #[test]
    fn a_page_in_the_background_leaves_the_connection_alone() {
        let mut silence = Silence::new(0.0);
        assert_eq!(dead_at(&mut silence, &[60.0; 30]), None);
    }

    #[test]
    fn a_clock_that_is_set_back_is_no_silence() {
        let mut silence = Silence::new(0.0);
        assert_eq!(dead_at(&mut silence, &[5.0, 5.0, -3600.0, 5.0]), None);
    }
}
