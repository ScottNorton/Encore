//! Who gets to be heard.
//!
//! Spotify's rules don't allow its music to be mixed with other sound, so it always takes turns:
//!
//! - **The assistant** interrupts Spotify, which carries on afterwards.
//! - **Bluetooth and Spotify**: whoever started last plays. A short sound from the phone, such as
//!   a notification, only interrupts.
//!
//! The mixer already makes sure that nothing overlaps, from one moment to the next (see
//! `MixerSlot::set_exclusive`). This part tells Spotify and the phone what is going on.

use std::time::Duration;

/// Shorter interruptions aren't worth telling Spotify about.
const BRIEF: Duration = Duration::from_millis(400);
/// A phone's notification sound is over by then. Longer means music.
const CHIME: Duration = Duration::from_millis(1500);
/// A phone that moves its own music from Bluetooth to Spotify Connect ends the Bluetooth stream
/// by then. Asking it to pause any sooner would stop the music that was just started.
const HAND_OVER: Duration = Duration::from_secs(5);
/// How long Spotify may take to carry on after it was told to.
const RESUMING: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    PauseSpotify,
    ResumeSpotify,
    /// Keep Bluetooth silent on this side, or let it be heard again.
    SilenceBluetooth(bool),
    /// Ask the phone to pause.
    PauseBluetooth,
}

/// What can be heard, or would be if it were its turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Now {
    pub spotify: bool,
    pub bluetooth: bool,
    pub voice: bool,
}

#[derive(Default)]
pub struct Focus {
    last: Now,
    bluetooth_since: Duration,
    voice_since: Duration,
    /// Bluetooth is being kept silent since then, and whether the phone was asked to pause.
    silenced: Option<(Duration, bool)>,
    /// Spotify was paused for the assistant and should carry on.
    resume: bool,
    /// Spotify was told to carry on, which takes a moment. Its turn isn't over until then.
    resuming_until: Duration,
}

impl Focus {
    /// Call this a few times per second.
    pub fn look(&mut self, now: Now, at: Duration) -> Vec<Order> {
        let mut orders = Vec::new();
        let started = |is: bool, was: bool| is && !was;
        if started(now.bluetooth, self.last.bluetooth) {
            self.bluetooth_since = at;
        }
        if started(now.voice, self.last.voice) {
            self.voice_since = at;
        }

        // Spotify joined a phone that was already playing.
        let joined = started(now.spotify, self.last.spotify);
        if joined && now.bluetooth && self.last.bluetooth && self.silenced.is_none() {
            self.silenced = Some((at, false));
            orders.push(Order::SilenceBluetooth(true));
        }
        if let Some((since, asked)) = self.silenced {
            let expected = self.resume || at < self.resuming_until;
            if !now.bluetooth || !(now.spotify || now.voice || expected) {
                self.silenced = None;
                orders.push(Order::SilenceBluetooth(false));
            } else if !asked && at >= since + HAND_OVER {
                self.silenced = Some((since, true));
                orders.push(Order::PauseBluetooth);
            }
        } else if now.bluetooth && now.spotify && at >= self.bluetooth_since + CHIME {
            orders.push(Order::PauseSpotify);
        }

        if now.voice {
            if now.spotify && at >= self.voice_since + BRIEF {
                orders.push(Order::PauseSpotify);
                self.resume = true;
            }
        } else if self.resume && !(now.bluetooth && self.silenced.is_none()) {
            self.resume = false;
            if !now.spotify {
                orders.push(Order::ResumeSpotify);
                self.resuming_until = at + RESUMING;
            }
        } else {
            self.resume = false;
        }
        self.last = now;
        orders
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Order::*;

    /// Plays a script: letters for what sounds (s, b, v), each step lasting 100 ms, and Spotify
    /// obeying. Returns what was ordered, with the step it happened in.
    fn play(script: &[(&str, usize)]) -> Vec<(usize, Order)> {
        let (mut focus, mut orders) = (Focus::default(), Vec::new());
        let (mut step, mut paused) = (0, false);
        for (sounds, steps) in script {
            for _ in 0..*steps {
                let now = Now {
                    spotify: sounds.contains('s') && !paused,
                    bluetooth: sounds.contains('b'),
                    voice: sounds.contains('v'),
                };
                for o in focus.look(now, Duration::from_millis(step as u64 * 100)) {
                    match o {
                        PauseSpotify => paused = true,
                        ResumeSpotify => paused = false,
                        _ => {}
                    }
                    orders.push((step, o));
                }
                step += 1;
            }
        }
        orders
    }

    #[test]
    fn alone_nothing_happens() {
        assert_eq!(
            play(&[("", 5), ("s", 50), ("", 5), ("b", 50), ("v", 9)]),
            []
        );
    }

    #[test]
    fn the_assistant_interrupts_and_spotify_carries_on() {
        let got = play(&[("s", 10), ("sv", 30), ("s", 20)]);
        assert_eq!(got, [(14, PauseSpotify), (40, ResumeSpotify)]);
    }

    #[test]
    fn a_beep_from_the_assistant_is_not_worth_a_pause() {
        assert_eq!(play(&[("s", 10), ("sv", 3), ("s", 10)]), []);
    }

    #[test]
    fn music_that_was_not_playing_is_not_started() {
        assert_eq!(play(&[("", 10), ("v", 30), ("", 20)]), []);
    }

    #[test]
    fn bluetooth_that_starts_later_takes_over_for_good() {
        let got = play(&[("s", 10), ("sb", 60), ("s", 20)]);
        assert_eq!(got, [(25, PauseSpotify)]);
    }

    #[test]
    fn a_notification_sound_does_not_stop_the_music() {
        assert_eq!(play(&[("s", 10), ("sb", 12), ("s", 20)]), []);
    }

    #[test]
    fn spotify_that_starts_later_silences_the_phone() {
        let got = play(&[("b", 10), ("sb", 100), ("s", 5)]);
        assert_eq!(
            got,
            [
                (10, SilenceBluetooth(true)),
                (60, PauseBluetooth),
                (110, SilenceBluetooth(false))
            ]
        );
    }

    #[test]
    fn a_phone_that_moves_its_own_music_is_never_asked_to_pause() {
        let got = play(&[("b", 10), ("sb", 30), ("s", 50)]);
        assert_eq!(
            got,
            [(10, SilenceBluetooth(true)), (40, SilenceBluetooth(false))]
        );
    }

    #[test]
    fn the_phone_is_heard_again_when_spotify_stops() {
        let got = play(&[("b", 10), ("sb", 30), ("b", 50)]);
        assert_eq!(
            got,
            [(10, SilenceBluetooth(true)), (40, SilenceBluetooth(false))]
        );
    }

    #[test]
    fn the_assistant_can_interrupt_while_the_phone_is_silenced() {
        let got = play(&[("b", 10), ("sb", 20), ("sbv", 20), ("sb", 60)]);
        assert_eq!(
            got,
            [
                (10, SilenceBluetooth(true)),
                (34, PauseSpotify),
                (50, ResumeSpotify),
                (60, PauseBluetooth)
            ]
        );
    }

    #[test]
    fn the_phone_stays_silent_while_spotify_gets_going_again() {
        let mut focus = Focus::default();
        let mut look = |step: u64, spotify, voice| {
            let now = Now {
                spotify,
                bluetooth: true,
                voice,
            };
            focus.look(now, Duration::from_millis(step * 100))
        };
        look(0, false, false);
        assert_eq!(look(1, true, false), [SilenceBluetooth(true)]);
        look(2, true, true);
        assert_eq!(look(6, true, true), [PauseSpotify]);
        look(7, false, true);
        assert_eq!(look(8, false, false), [ResumeSpotify]);
        (9..20).for_each(|i| assert_eq!(look(i, false, false), []));
        assert_eq!(look(20, true, false), []);
        assert_eq!(look(21, false, false), []);
        assert_eq!(look(39, false, false), [SilenceBluetooth(false)]);
    }

    #[test]
    fn bluetooth_that_starts_during_the_assistant_keeps_the_turn() {
        let got = play(&[("s", 10), ("sv", 20), ("sbv", 10), ("sb", 40)]);
        assert_eq!(got, [(14, PauseSpotify)], "no fight over who plays");
    }
}
