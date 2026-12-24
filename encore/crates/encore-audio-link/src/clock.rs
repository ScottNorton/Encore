//! How far a stream has got, as PulseAudio programs expect to see it.
//!
//! PulseAudio counts bytes since the stream was created. `write_index` is what the program has
//! written, `read_index` what has been heard. Three rules matter to Soloist, and breaking any of
//! them has left other projects with a player that never moves on:
//!
//! 1. `read_index` reaches `write_index` exactly once everything has been heard.
//! 2. It never goes backwards, also not across a flush.
//! 3. Running dry is reported once, after the last frame was heard, and again only after more was
//!    written.

/// What a report from Encore means for the program.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct News {
    /// Sound can be heard again after a silence.
    pub started: bool,
    /// Everything has been heard and there is nothing left.
    pub ran_dry: bool,
}

#[derive(Debug, Clone)]
pub struct Clock {
    frame: u64,
    /// Both indexes at the last flush.
    base: u64,
    epoch: u32,
    /// Bytes since the last flush.
    written: u64,
    heard: u64,
    playing: bool,
    corked: bool,
    /// `read_index` when the current run of sound began.
    run_from: u64,
}

impl Clock {
    pub fn new(frame: usize, corked: bool) -> Clock {
        Clock {
            frame: frame.max(1) as u64,
            base: 0,
            epoch: 0,
            written: 0,
            heard: 0,
            playing: false,
            corked,
            run_from: 0,
        }
    }

    pub fn write_index(&self) -> u64 {
        self.base + self.written
    }

    pub fn read_index(&self) -> u64 {
        self.base + self.heard
    }

    /// Bytes written that have not been heard yet.
    pub fn queued(&self) -> u64 {
        self.written - self.heard
    }

    /// Bytes heard since the last silence.
    pub fn since_silence(&self) -> u64 {
        self.read_index() - self.run_from
    }

    pub fn epoch(&self) -> u32 {
        self.epoch
    }

    pub fn is_playing(&self) -> bool {
        self.playing && !self.corked
    }

    pub fn is_corked(&self) -> bool {
        self.corked
    }

    pub fn set_corked(&mut self, corked: bool) {
        self.corked = corked;
    }

    pub fn wrote(&mut self, bytes: usize) {
        self.written += bytes as u64;
    }

    /// Forgets what is queued and returns the number of the new epoch. The write position moves
    /// back to the read position, as PulseAudio's does.
    pub fn flush(&mut self) -> u32 {
        self.base += self.heard;
        self.written = 0;
        self.heard = 0;
        self.playing = false;
        self.epoch = self.epoch.wrapping_add(1);
        self.epoch
    }

    /// Takes in a report. One from before the last flush is out of date and says nothing.
    pub fn report(&mut self, epoch: u32, frames: u64) -> News {
        let mut news = News::default();
        if epoch != self.epoch {
            return news;
        }
        let heard = frames.saturating_mul(self.frame).min(self.written);
        if heard > self.heard {
            if !self.playing {
                self.playing = true;
                self.run_from = self.read_index();
                news.started = true;
            }
            self.heard = heard;
        }
        if self.playing && !self.corked && self.heard == self.written {
            self.playing = false;
            news.ran_dry = true;
        }
        news
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: usize = 8;
    const STARTED: News = News {
        started: true,
        ran_dry: false,
    };
    const DRY: News = News {
        started: false,
        ran_dry: true,
    };
    const NOTHING: News = News {
        started: false,
        ran_dry: false,
    };

    #[test]
    fn the_last_frame_counts_and_running_dry_is_said_once() {
        let mut c = Clock::new(FRAME, false);
        c.wrote(100 * FRAME);
        assert_eq!(c.report(0, 0), NOTHING, "nothing heard yet");
        assert_eq!(c.report(0, 40), STARTED);
        assert_eq!((c.read_index(), c.queued()), (320, 480));
        assert_eq!(c.report(0, 99), NOTHING, "one frame short is not dry");
        assert!(c.is_playing());
        assert_eq!(c.report(0, 100), DRY);
        assert_eq!(c.read_index(), c.write_index());
        assert!(!c.is_playing());
        for _ in 0..5 {
            assert_eq!(c.report(0, 100), NOTHING, "only once");
        }
        c.wrote(10 * FRAME);
        assert_eq!(c.report(0, 100), NOTHING, "written but not heard yet");
        assert_eq!(c.report(0, 105), STARTED);
        assert_eq!(c.since_silence(), 5 * FRAME as u64);
        assert_eq!(c.report(0, 110), DRY, "and once for the next silence");
    }

    #[test]
    fn a_short_sound_can_start_and_end_in_one_report() {
        let mut c = Clock::new(FRAME, false);
        c.wrote(3 * FRAME);
        let news = c.report(0, 3);
        assert!(news.started && news.ran_dry);
    }

    #[test]
    fn positions_never_go_back_or_past_what_was_written() {
        let mut c = Clock::new(FRAME, false);
        c.wrote(50 * FRAME);
        c.report(0, 30);
        c.report(0, 10);
        assert_eq!(c.read_index(), 240, "an older figure changes nothing");
        c.report(0, u64::MAX);
        assert_eq!(c.read_index(), c.write_index());
    }

    #[test]
    fn a_flush_drops_the_queue_and_ignores_old_reports() {
        let mut c = Clock::new(FRAME, false);
        c.wrote(100 * FRAME);
        c.report(0, 25);
        let epoch = c.flush();
        assert_eq!(epoch, 1);
        assert_eq!((c.write_index(), c.read_index(), c.queued()), (200, 200, 0));
        c.wrote(10 * FRAME);
        assert_eq!(c.report(0, 90), NOTHING, "about the sound before the flush");
        assert_eq!(c.read_index(), 200);
        assert_eq!(c.report(1, 4), STARTED);
        assert_eq!((c.write_index(), c.read_index()), (280, 232));
    }

    #[test]
    fn an_empty_or_paused_stream_does_not_run_dry() {
        let mut c = Clock::new(FRAME, false);
        assert_eq!(c.report(0, 0), NOTHING, "nothing was ever written");
        c.flush();
        assert_eq!(c.report(1, 0), NOTHING, "nothing since the flush");

        c.wrote(10 * FRAME);
        c.report(1, 5);
        c.set_corked(true);
        assert!(!c.is_playing());
        assert_eq!(
            c.report(1, 10),
            NOTHING,
            "the rest left the speaker while pausing"
        );
        assert_eq!(c.read_index(), c.write_index(), "but the position is right");
        c.set_corked(false);
        assert_eq!(
            c.report(1, 10),
            DRY,
            "said when it is resumed with nothing left"
        );
    }
}
