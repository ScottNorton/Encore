//! The rules of a conversation with the assistant.
//!
//! ```text
//!   away ──► arming ──► armed ──► listening ──► thinking ──► speaking ──┐
//!               ▲                    ▲                          │       │
//!               │                    └──── it has asked ────────┘       │
//!               └──────────────────── whatever has ended ◄──────────────┘
//! ```
//!
//! Every protocol follows the same ones. This part doesn't know the time, a microphone or a
//! network: it is told what happens and says what to do, so all of it can be tested.

use super::ring::Light;
use std::time::Duration;

/// How long Home Assistant may take to say that it waits for the wake word.
const ARMING: Duration = Duration::from_secs(10);
/// How long somebody may speak.
const LISTENING: Duration = Duration::from_secs(20);
/// How long an answer may take. Some models are slow.
const THINKING: Duration = Duration::from_secs(60);
/// How long Home Assistant may take to give up what somebody has interrupted.
const CANCELLING: Duration = Duration::from_secs(5);
/// How long an answer or an announcement may be, with the pauses in it.
const SPEAKING: Duration = Duration::from_secs(180);
const RINGING: Duration = Duration::from_secs(60);
/// How long to show that something went wrong. If it goes on like that, each time is longer.
const FAILED: Duration = Duration::from_secs(2);
/// How often to ask for a wake word if there was none.
const RETRY: Duration = Duration::from_secs(60);
const LONGEST_FAILED: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum State {
    /// Home Assistant isn't connected.
    #[default]
    Away,
    /// It has no wake word, so only the button starts something.
    Resting,
    /// It was asked to wait for the wake word.
    Arming,
    Armed,
    Listening,
    Thinking,
    /// Somebody has had enough. What still comes isn't heard.
    Dismissed,
    /// An answer or an announcement plays.
    Speaking,
    /// A timer is over.
    Ringing,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Connected,
    Gone,
    /// Home Assistant could do now what it couldn't before.
    Ready,
    /// It waits for the wake word.
    Armed,
    /// It has heard the wake word.
    Woken,
    /// It has heard enough.
    Understood,
    /// An answer or an announcement is on its way. Its sound may take a while.
    Coming,
    /// It begins,
    Reply,
    /// has arrived as a whole,
    Received {
        asks: bool,
    },
    /// and has been played. `heard` if there was any sound in it.
    Played {
        heard: bool,
    },
    /// It asks something and wants to hear the answer.
    Asks,
    /// It is done, without a word.
    Ended,
    Failed {
        no_wake_word: bool,
    },
    /// A timer is over, or somebody has taken care of that.
    Timer(bool),
    /// The button on top was touched,
    Tap,
    /// or held.
    Press,
    Muted(bool),
}

/// What to do now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Do {
    /// Ask Home Assistant to wait for the wake word,
    Arm,
    /// or to listen right away.
    Listen,
    /// Nobody has anything more to say.
    StopListening,
    /// Home Assistant should forget about it.
    Cancel,
    /// Tell it that its answer isn't playing any more.
    TellHeard,
    /// Whatever plays has to stop.
    Silence,
    /// Nobody listens to the rest of the answer, so it needn't come any more.
    Enough,
    HangUp,
}

#[derive(Default)]
pub struct Talk {
    state: State,
    until: Option<Duration>,
    connected: bool,
    muted: bool,
    /// Home Assistant has a wake word.
    has_wake_word: bool,
    /// It was asked to wait for it,
    asked: bool,
    /// and does so right now, whatever else goes on here.
    armed: bool,
    /// A timer is over, but something else comes first.
    rings: bool,
    /// The answer is a question.
    asks: bool,
    received: bool,
    failures: u32,
}

impl Talk {
    pub fn state(&self) -> State {
        self.state
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    pub fn is_muted(&self) -> bool {
        self.muted
    }

    pub fn has_wake_word(&self) -> bool {
        self.has_wake_word
    }

    /// Whether what the microphones hear goes to Home Assistant.
    pub fn is_open(&self) -> bool {
        !self.muted && matches!(self.state, State::Armed | State::Listening)
    }

    /// Whether the microphones have to be on. Between two sentences they stay on, because
    /// switching them takes a moment.
    pub fn needs_microphone(&self) -> bool {
        let soon = self.has_wake_word && self.connected;
        !self.muted && (soon || self.state == State::Listening)
    }

    /// Whether the music has to step back.
    pub fn wants_quiet(&self) -> bool {
        use State::*;
        matches!(self.state, Listening | Thinking | Speaking | Ringing)
    }

    pub fn light(&self) -> Light {
        match self.state {
            State::Armed if !self.muted => Light::Armed,
            State::Listening => Light::Listening,
            State::Thinking => Light::Thinking,
            State::Speaking => Light::Speaking,
            State::Ringing => Light::Ringing,
            State::Failed => Light::Failed,
            _ => Light::Dark,
        }
    }

    fn go(&mut self, state: State, until: Option<Duration>) {
        (self.state, self.until) = (state, until);
    }

    /// Something has happened at `at`.
    pub fn on(&mut self, event: Event, at: Duration) -> Vec<Do> {
        use State::*;
        let state = self.state;
        match event {
            Event::Muted(muted) => {
                self.muted = muted;
                if muted && state == Listening {
                    return self.cancel(at);
                }
            }
            Event::Connected => {
                let muted = self.muted;
                *self = Talk {
                    muted,
                    connected: true,
                    has_wake_word: true,
                    ..Default::default()
                };
                return self.go_on(at);
            }
            Event::Gone => {
                let muted = self.muted;
                *self = Talk {
                    muted,
                    ..Default::default()
                };
                return vec![Do::Silence];
            }
            Event::Press if !self.connected || self.muted => {
                // Or people would think that it listens.
                if matches!(state, Away | Resting | Arming | Armed) {
                    self.go(Failed, Some(at + FAILED));
                } else {
                    return self.on(Event::Tap, at);
                }
            }
            _ if !self.connected => {}

            // Only if it was asked to. Home Assistant can't open the microphones by itself.
            Event::Armed => {
                if std::mem::take(&mut self.asked) {
                    self.armed = true;
                    self.has_wake_word = true;
                    if matches!(state, Arming | Resting) {
                        self.failures = 0;
                        self.go(Armed, None);
                    }
                }
            }
            Event::Woken if self.armed => {
                self.armed = false;
                if state == Dismissed {
                    return vec![];
                }
                if self.muted {
                    return self.cancel(at); // it can only have heard what was said before
                }
                let silence = matches!(state, Speaking | Ringing).then_some(Do::Silence);
                self.go(Listening, Some(at + LISTENING));
                return silence.into_iter().collect();
            }
            Event::Woken => {}
            Event::Understood => {
                if state == Listening {
                    self.failures = 0;
                    self.go(Thinking, Some(at + THINKING));
                }
            }
            Event::Coming => {
                self.armed = false;
                self.asked = false;
                self.asks = false;
                self.received = false;
                self.rings |= state == Ringing;
                // Whatever is still playing is over: this comes instead.
                let silence = matches!(state, Speaking | Ringing).then_some(Do::Silence);
                self.go(Thinking, Some(at + THINKING));
                return silence.into_iter().collect();
            }
            Event::Ready => {
                if state == Resting {
                    self.until = Some(at);
                }
            }
            Event::Reply => {
                self.armed = false;
                self.asks = false;
                self.received = false;
                self.failures = 0;
                if state != Dismissed {
                    self.rings |= state == Ringing;
                    self.go(Speaking, Some(at + SPEAKING));
                    return vec![Do::Silence];
                }
            }
            Event::Received { asks } => {
                self.received = true;
                match state {
                    Speaking => self.asks |= asks,
                    Dismissed => return self.heard(at),
                    _ => {}
                }
            }
            Event::Played { heard } => {
                if state == Speaking {
                    // Without a question, there is nothing to answer.
                    self.asks &= heard;
                    return self.heard(at);
                }
            }
            // It can ask something, but not just begin to listen.
            Event::Asks => self.asks |= state == Speaking,
            Event::Ended => {
                self.armed = false;
                self.asked = false;
                if matches!(state, Arming | Armed | Listening | Thinking | Dismissed) {
                    return self.go_on(at);
                }
            }
            Event::Failed { no_wake_word } => {
                self.armed = false;
                self.asked = false;
                self.has_wake_word &= !no_wake_word;
                match state {
                    // Whatever comes afterwards tries again. There is no more to come of an answer.
                    Speaking => self.received = true,
                    Ringing | Failed | Resting => {}
                    Dismissed => return self.go_on(at),
                    Arming | Armed if no_wake_word => return self.go_on(at),
                    _ => {
                        let longer = FAILED * 2u32.pow(self.failures.min(5));
                        self.failures += 1;
                        self.go(Failed, Some(at + longer.min(LONGEST_FAILED)));
                    }
                }
            }
            Event::Timer(true) => match state {
                Listening | Thinking | Dismissed | Speaking => self.rings = true,
                _ => self.go(Ringing, Some(at + RINGING)),
            },
            Event::Timer(false) => {
                self.rings = false;
                if state == Ringing {
                    return self.stop_playing(at);
                }
            }
            Event::Tap => match state {
                Listening | Thinking => return self.cancel(at),
                Speaking | Ringing => return self.stop_playing(at),
                _ => {}
            },
            Event::Press => match state {
                Listening | Thinking => return self.cancel(at),
                Dismissed => {}
                Speaking | Ringing => {
                    // Home Assistant can't begin something new before it is done with this.
                    self.asks = true;
                    return self.stop_playing_and_listen(at);
                }
                _ => return self.listen(at),
            },
        }
        vec![]
    }

    /// Time goes by. Call this a few times per second.
    pub fn look(&mut self, at: Duration) -> Vec<Do> {
        if self.until.is_none_or(|until| at < until) {
            return vec![];
        }
        self.until = None;
        match self.state {
            // It is stuck, or it has ended without saying so. A new connection helps in any case.
            State::Arming | State::Thinking | State::Dismissed => vec![Do::HangUp],
            State::Listening => {
                self.go(State::Thinking, Some(at + THINKING));
                vec![Do::StopListening]
            }
            State::Speaking | State::Ringing => self.stop_playing(at),
            // There may be a wake word by now, for example because Home Assistant is still starting.
            State::Resting => {
                self.until = Some(at + RETRY);
                self.asked = true;
                vec![Do::Arm]
            }
            _ => self.go_on(at),
        }
    }

    fn cancel(&mut self, at: Duration) -> Vec<Do> {
        self.go(State::Dismissed, Some(at + CANCELLING));
        vec![Do::Cancel]
    }

    fn stop_playing(&mut self, at: Duration) -> Vec<Do> {
        self.asks = false;
        self.stop_playing_and_listen(at)
    }

    /// The same, but listens next if `asks` is set.
    fn stop_playing_and_listen(&mut self, at: Duration) -> Vec<Do> {
        let mut steps = vec![Do::Silence];
        if self.state == State::Speaking && !self.received {
            self.go(State::Dismissed, Some(at + THINKING));
            steps.push(Do::Enough);
        } else if self.state == State::Speaking {
            steps.extend(self.heard(at));
        } else {
            steps.extend(self.go_on(at));
        }
        steps
    }

    fn heard(&mut self, at: Duration) -> Vec<Do> {
        let mut steps = vec![Do::TellHeard];
        steps.extend(self.go_on(at));
        steps
    }

    fn listen(&mut self, at: Duration) -> Vec<Do> {
        if self.muted {
            return self.go_on(at);
        }
        self.armed = false;
        self.asked = false;
        self.go(State::Listening, Some(at + LISTENING));
        vec![Do::Listen]
    }

    /// Whatever has ended, this is the only place that decides what comes next.
    fn go_on(&mut self, at: Duration) -> Vec<Do> {
        let asks = std::mem::take(&mut self.asks);
        if !self.connected {
            self.go(State::Away, None);
        } else if asks && !self.muted {
            return self.listen(at);
        } else if std::mem::take(&mut self.rings) {
            self.go(State::Ringing, Some(at + RINGING));
        } else if self.armed {
            self.go(State::Armed, None);
        } else if self.has_wake_word {
            self.go(State::Arming, Some(at + ARMING));
            self.asked = true;
            return vec![Do::Arm];
        } else {
            self.go(State::Resting, Some(at + RETRY));
        }
        vec![]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Event::*;

    const PLAYED: Event = Played { heard: true };

    /// A conversation, one second after the other.
    struct Test {
        talk: Talk,
        now: Duration,
    }

    impl Test {
        /// Home Assistant waits for the wake word.
        fn armed() -> Test {
            let mut t = Test {
                talk: Talk::default(),
                now: Duration::ZERO,
            };
            t.on(Connected, State::Arming, &[Do::Arm]);
            t.on(Armed, State::Armed, &[]);
            t
        }

        #[track_caller]
        fn on(&mut self, event: Event, state: State, steps: &[Do]) {
            self.now += Duration::from_secs(1);
            assert_eq!(
                self.talk.look(self.now),
                [],
                "nothing was due before {event:?}"
            );
            let done = self.talk.on(event, self.now);
            assert_eq!((self.talk.state(), &*done), (state, steps), "{event:?}");
        }

        /// Nothing happens for `time`, and then this does.
        #[track_caller]
        fn after(&mut self, time: Duration, state: State, steps: &[Do]) {
            let moment = Duration::from_millis(1);
            assert_eq!(self.talk.look(self.now + time - moment), [], "too early");
            self.now += time;
            let done = self.talk.look(self.now);
            assert_eq!((self.talk.state(), &*done), (state, steps));
        }
    }

    #[test]
    fn a_question_and_its_answer() {
        let mut t = Test::armed();
        assert!(t.talk.is_open() && t.talk.light() == Light::Armed);
        t.on(Woken, State::Listening, &[]);
        assert!(t.talk.is_open() && t.talk.wants_quiet());
        t.on(Understood, State::Thinking, &[]);
        assert!(!t.talk.is_open());
        t.on(Reply, State::Speaking, &[Do::Silence]);
        t.on(Received { asks: false }, State::Speaking, &[]);
        t.on(PLAYED, State::Arming, &[Do::TellHeard, Do::Arm]);
        t.on(Armed, State::Armed, &[]);
        assert!(!t.talk.wants_quiet());
    }

    #[test]
    fn the_assistant_asks_back() {
        let mut t = Test::armed();
        t.on(Woken, State::Listening, &[]);
        t.on(Reply, State::Speaking, &[Do::Silence]);
        t.on(Received { asks: true }, State::Speaking, &[]);
        assert!(!t.talk.is_open(), "it would hear itself");
        t.on(PLAYED, State::Listening, &[Do::TellHeard, Do::Listen]);
        t.on(Understood, State::Thinking, &[]);
        t.on(Ended, State::Arming, &[Do::Arm]);
    }

    #[test]
    fn nobody_can_open_the_microphones_from_afar() {
        let mut t = Test::armed();
        t.on(Failed { no_wake_word: true }, State::Resting, &[]);
        let asks = Received { asks: true };
        for event in [
            Armed, Woken, Understood, Asks, asks, PLAYED, Armed, Woken, Ended,
        ] {
            t.talk.on(event, t.now);
            assert_eq!(t.talk.state(), State::Resting, "{event:?}");
            assert!(!t.talk.is_open() && !t.talk.needs_microphone(), "{event:?}");
        }
        // A question that nobody could hear isn't one.
        t.on(Reply, State::Speaking, &[Do::Silence]);
        t.on(Received { asks: true }, State::Speaking, &[]);
        t.on(Played { heard: false }, State::Resting, &[Do::TellHeard]);
        // The button does.
        t.on(Press, State::Listening, &[Do::Listen]);
        assert!(t.talk.is_open() && t.talk.needs_microphone());
        // Nobody can go on listening forever either.
        for _ in 0..19 {
            t.on(Woken, State::Listening, &[]);
        }
        t.now += Duration::from_secs(1);
        assert_eq!(t.talk.look(t.now), [Do::StopListening]);
    }

    #[test]
    fn a_wake_word_may_come_later() {
        let mut t = Test::armed();
        let none = Failed { no_wake_word: true };
        t.on(none, State::Resting, &[]);
        t.after(RETRY, State::Resting, &[Do::Arm]);
        t.on(none, State::Resting, &[]);
        t.on(Ready, State::Resting, &[]);
        assert_eq!(t.talk.look(t.now), [Do::Arm]);
        t.on(none, State::Resting, &[]);
        assert_eq!(t.talk.light(), Light::Dark, "that isn't worth a warning");
        t.now += RETRY - Duration::from_secs(1);
        assert_eq!(t.talk.look(t.now), [Do::Arm]);
        t.on(Armed, State::Armed, &[]);
        assert!(t.talk.has_wake_word() && t.talk.is_open());
    }

    #[test]
    fn an_answer_can_take_a_while_to_come() {
        // An announcement, for example. Home Assistant has stopped waiting for the wake word.
        let mut t = Test::armed();
        t.on(Coming, State::Thinking, &[]);
        t.on(Armed, State::Thinking, &[]);
        assert!(!t.talk.is_open() && t.talk.wants_quiet());
        t.on(Reply, State::Speaking, &[Do::Silence]);
        // Another one comes instead, so nobody has heard the end of this one.
        t.on(Received { asks: true }, State::Speaking, &[]);
        t.on(Coming, State::Thinking, &[Do::Silence]);
        t.on(PLAYED, State::Thinking, &[]);
        t.on(Reply, State::Speaking, &[Do::Silence]);
        t.on(Received { asks: false }, State::Speaking, &[]);
        t.on(PLAYED, State::Arming, &[Do::TellHeard, Do::Arm]);
        t.on(Timer(true), State::Ringing, &[]);
        t.on(Coming, State::Thinking, &[Do::Silence]);
        t.on(Ended, State::Ringing, &[]);
        t.on(Timer(false), State::Arming, &[Do::Silence, Do::Arm]);
        t.on(Coming, State::Thinking, &[]);
        t.on(Tap, State::Dismissed, &[Do::Cancel]);
        t.on(Coming, State::Thinking, &[]);
        t.on(Coming, State::Thinking, &[]);
        t.after(THINKING, State::Thinking, &[Do::HangUp]);
    }

    #[test]
    fn an_answer_can_break_off() {
        let mut t = Test::armed();
        t.on(Woken, State::Listening, &[]);
        t.on(Reply, State::Speaking, &[Do::Silence]);
        t.on(
            Failed {
                no_wake_word: false,
            },
            State::Speaking,
            &[],
        );
        t.on(PLAYED, State::Arming, &[Do::TellHeard, Do::Arm]);
    }

    #[test]
    fn a_touch_always_interrupts() {
        let mut t = Test::armed();
        t.on(Tap, State::Armed, &[]);
        t.on(Woken, State::Listening, &[]);
        t.on(Tap, State::Dismissed, &[Do::Cancel]);
        assert!(!t.talk.is_open() && !t.talk.wants_quiet());
        // What comes too late isn't heard.
        t.on(Reply, State::Dismissed, &[]);
        t.on(Ended, State::Arming, &[Do::Arm]);
        t.on(Armed, State::Armed, &[]);

        t.on(Reply, State::Speaking, &[Do::Silence]);
        t.on(Tap, State::Dismissed, &[Do::Silence, Do::Enough]);
        let rest = [Do::TellHeard, Do::Arm];
        t.on(Received { asks: true }, State::Arming, &rest);
        t.on(Reply, State::Speaking, &[Do::Silence]);
        t.on(Received { asks: true }, State::Speaking, &[]);
        let stopped = [Do::Silence, Do::TellHeard, Do::Arm];
        t.on(Tap, State::Arming, &stopped);
    }

    #[test]
    fn holding_the_button_starts_something_new() {
        let mut t = Test::armed();
        t.on(Press, State::Listening, &[Do::Listen]);
        t.on(Press, State::Dismissed, &[Do::Cancel]);
        t.on(Ended, State::Arming, &[Do::Arm]);
        t.on(Reply, State::Speaking, &[Do::Silence]);
        t.on(Received { asks: false }, State::Speaking, &[]);
        let next = [Do::Silence, Do::TellHeard, Do::Listen];
        t.on(Press, State::Listening, &next);
        t.on(Reply, State::Speaking, &[Do::Silence]);
        t.on(Press, State::Dismissed, &[Do::Silence, Do::Enough]);
        let next = [Do::TellHeard, Do::Listen];
        t.on(Received { asks: false }, State::Listening, &next);
    }

    #[test]
    fn a_timer_waits_its_turn_and_the_wake_word_works_afterwards() {
        let mut t = Test::armed();
        t.on(Timer(true), State::Ringing, &[]);
        t.on(Tap, State::Armed, &[Do::Silence]);

        t.on(Woken, State::Listening, &[]);
        t.on(Reply, State::Speaking, &[Do::Silence]);
        t.on(Timer(true), State::Speaking, &[]);
        t.on(Received { asks: false }, State::Speaking, &[]);
        t.on(PLAYED, State::Ringing, &[Do::TellHeard]);
        t.after(RINGING, State::Arming, &[Do::Silence, Do::Arm]);
        t.on(Armed, State::Armed, &[]);

        t.on(Timer(true), State::Ringing, &[]);
        t.on(Reply, State::Speaking, &[Do::Silence]);
        t.on(Timer(false), State::Speaking, &[]);
        t.on(Received { asks: false }, State::Speaking, &[]);
        t.on(PLAYED, State::Arming, &[Do::TellHeard, Do::Arm]);
    }

    #[test]
    fn everything_has_an_end() {
        let mut t = Test::armed();
        t.on(Woken, State::Listening, &[]);
        t.after(LISTENING, State::Thinking, &[Do::StopListening]);
        t.after(THINKING, State::Thinking, &[Do::HangUp]);
        t.on(Gone, State::Away, &[Do::Silence]);
        t.on(Connected, State::Arming, &[Do::Arm]);
        t.after(ARMING, State::Arming, &[Do::HangUp]);

        let mut t = Test::armed();
        t.on(Reply, State::Speaking, &[Do::Silence]);
        t.after(SPEAKING, State::Dismissed, &[Do::Silence, Do::Enough]);
        t.after(THINKING, State::Dismissed, &[Do::HangUp]);

        let mut t = Test::armed();
        t.on(Press, State::Listening, &[Do::Listen]);
        t.on(Tap, State::Dismissed, &[Do::Cancel]);
        t.after(CANCELLING, State::Dismissed, &[Do::HangUp]);
    }

    #[test]
    fn nothing_is_heard_while_the_microphones_are_off() {
        let mut t = Test::armed();
        t.on(Muted(true), State::Armed, &[]);
        assert!(!t.talk.is_open() && !t.talk.needs_microphone());
        assert_eq!(t.talk.light(), Light::Dark);
        t.on(Press, State::Failed, &[]);
        t.after(FAILED, State::Armed, &[]);
        t.on(Reply, State::Speaking, &[Do::Silence]);
        t.on(Received { asks: true }, State::Speaking, &[]);
        t.on(PLAYED, State::Arming, &[Do::TellHeard, Do::Arm]);
        t.on(Armed, State::Armed, &[]);
        t.on(Muted(false), State::Armed, &[]);
        t.on(Press, State::Listening, &[Do::Listen]);
        t.on(Muted(true), State::Dismissed, &[Do::Cancel]);
        t.on(Ended, State::Arming, &[Do::Arm]);
        t.on(Armed, State::Armed, &[]);
        t.on(Woken, State::Dismissed, &[Do::Cancel]);
    }

    #[test]
    fn trying_again_takes_longer_each_time() {
        let mut t = Test::armed();
        let failed = Failed {
            no_wake_word: false,
        };
        t.on(Woken, State::Listening, &[]);
        t.on(failed, State::Failed, &[]);
        for time in [2, 4, 8, 16, 32, 60, 60] {
            t.after(Duration::from_secs(time), State::Arming, &[Do::Arm]);
            t.on(failed, State::Failed, &[]);
        }
        t.after(LONGEST_FAILED, State::Arming, &[Do::Arm]);
        t.on(Armed, State::Armed, &[]);
        t.on(failed, State::Failed, &[]);
        t.after(FAILED, State::Arming, &[Do::Arm]);
    }

    #[test]
    fn it_never_gets_stuck() {
        // Whatever happens in whatever order: after five quiet minutes it waits for the wake word
        // again, or it has asked for a new connection.
        let asks = Received { asks: true };
        let failed = Failed {
            no_wake_word: false,
        };
        let events = [
            Armed,
            Woken,
            Understood,
            Coming,
            Reply,
            asks,
            PLAYED,
            Asks,
            Ended,
            failed,
            Timer(true),
            Timer(false),
            Tap,
            Press,
            Muted(true),
            Muted(false),
        ];
        let mut dice = 1u32;
        for round in 0..2_000 {
            let mut t = Test::armed();
            let (mut story, mut hung_up) = (Vec::new(), false);
            for _ in 0..12 {
                dice = dice.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let event = events[(dice >> 16) as usize % events.len()];
                story.push(event);
                t.talk.on(event, t.now);
                t.now += Duration::from_millis(500);
                hung_up |= t.talk.look(t.now).contains(&Do::HangUp);
                let light = t.talk.light();
                let shows = matches!(light, Light::Armed | Light::Listening);
                assert_eq!(t.talk.is_open(), shows, "{story:?}");
            }
            for _ in 0..600 {
                t.now += Duration::from_millis(500);
                for step in t.talk.look(t.now) {
                    match step {
                        Do::Arm => drop(t.talk.on(Armed, t.now)),
                        Do::HangUp => hung_up = true,
                        _ => {}
                    }
                }
            }
            let state = t.talk.state();
            assert!(
                hung_up || state == State::Armed,
                "{round}: {state:?} after {story:?}"
            );
        }
    }
}
