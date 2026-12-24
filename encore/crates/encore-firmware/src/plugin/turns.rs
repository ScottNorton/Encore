//! Whose turn it is.
//!
//! Only one service plays at a time:
//!
//! - **Whoever started last plays.** The others are silenced and asked to pause.
//! - **A phone** also makes short sounds, such as notifications, and those only interrupt. When it
//!   moves its own music to another service, it ends its stream by itself. So it is silenced at
//!   once, but only asked to pause if it goes on.
//! - **The assistant** interrupts music that must not be mixed with anything. That music carries on
//!   afterwards. Any other only gets quieter, which is up to the mixer.
//!
//! The mixer makes sure from one moment to the next that nothing overlaps which must not (see
//! `MixerSlot::set_exclusive`). This part decides who goes on.

use std::time::Duration;

/// Shorter interruptions by the assistant aren't worth a pause.
const BRIEF: Duration = Duration::from_millis(400);
/// A phone's notification sound is over by then. Longer means music. The sound itself is short, but
/// Android keeps the stream open for about three seconds after it.
pub const CHIME: Duration = Duration::from_secs(5);
/// A phone that moves its own music from Bluetooth to Spotify Connect ends the Bluetooth stream
/// by then. Asking it to pause any sooner would stop the music that was just started.
const HAND_OVER: Duration = Duration::from_secs(5);
/// How long a service may take to carry on after it was told to.
const RESUMING: Duration = Duration::from_secs(3);
/// Whoever still plays that long after someone has stopped it has been started again since then.
const OBEYING: Duration = Duration::from_secs(5);
/// When to ask a service again that doesn't pause.
const AGAIN: Duration = Duration::from_secs(1);

/// How a service behaves when it has to share the speaker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Manners {
    /// It pauses when it is told to, and its music may be mixed with other sounds.
    #[default]
    Player,
    /// The same, but its music must never be heard together with another sound.
    NeverMixed,
    /// It comes from a phone or a computer, which makes other sounds as well.
    Phone,
    /// It isn't music but the assistant, so it has no turn and gets no orders.
    Voice,
}

/// What has to be done now, and to whom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Ask it to pause.
    Pause(usize),
    /// It was paused for the assistant and should carry on.
    Resume(usize),
    /// Keep it silent on this side, or let it be heard again.
    Silence(usize, bool),
}

/// Whoever plays is in front, about to take its turn, or leaving.
#[derive(Default)]
struct Player {
    manners: Manners,
    plays: bool,
    started: Duration,
    /// It has started, and takes its turn if it doesn't stop again right away.
    claims: bool,
    /// Another one has the turn since then, but this one hasn't stopped yet.
    leaving: Option<Duration>,
    /// When it was last asked to pause. It hasn't obeyed yet.
    asked: Option<Duration>,
    /// It was paused for the assistant and gets its turn back.
    resume: bool,
    /// Someone has stopped it, but it hasn't obeyed yet. This is how long to wait for that.
    unwanted: Option<Duration>,
    /// It was told to carry on, which takes a moment. Until then, starting is no new turn.
    resuming_until: Duration,
}

impl Player {
    /// Whether the speaker belongs to it at `at`, even if it is quiet for a moment.
    fn holds_on(&self, at: Duration) -> bool {
        self.leaving.is_none() && (self.plays || self.resume || at < self.resuming_until)
    }

    /// Whether to ask it to pause now.
    fn ask(&mut self, at: Duration) -> bool {
        // On some phones the same key also starts the music again. So they aren't asked twice, and
        // not at all if someone has just stopped them.
        let is_phone = self.manners == Manners::Phone;
        let now = match self.asked {
            None => !is_phone || self.unwanted.is_none(),
            Some(last) => !is_phone && at >= last + AGAIN,
        };
        if now {
            self.asked = Some(at);
        }
        now
    }
}

#[derive(Default)]
pub struct Turns {
    players: Vec<Player>,
    front: Option<usize>,
    voice_since: Option<Duration>,
}

impl Turns {
    /// Adds a service. They are numbered in this order.
    pub fn join(&mut self, manners: Manners) {
        self.players.push(Player {
            manners,
            ..Default::default()
        });
    }

    /// Who had the last turn, which may still go on.
    pub fn in_front(&self) -> Option<usize> {
        self.front
    }

    /// Whether it carries on as soon as the assistant is done.
    pub fn will_resume(&self, i: usize) -> bool {
        self.players[i].resume
    }

    /// Whether it had to make way, but hasn't stopped yet.
    pub fn is_leaving(&self, i: usize) -> bool {
        self.players[i].leaving.is_some()
    }

    /// Someone has stopped it, so it isn't going to carry on after the assistant either.
    pub fn dismiss(&mut self, i: usize) {
        let p = &mut self.players[i];
        p.resume = false;
        p.unwanted = Some(Duration::MAX); // the next look knows what time it is
    }

    /// Someone wants to hear it after all.
    pub fn want(&mut self, i: usize) {
        self.players[i].unwanted = None;
    }

    /// Whether someone has stopped it, although it may take a moment to obey. A phone also keeps
    /// its stream open for a while after that.
    pub fn is_unwanted(&self, i: usize) -> bool {
        self.players[i].unwanted.is_some()
    }

    /// Looks at who plays right now. Call this a few times per second.
    pub fn look(&mut self, plays: &[bool], voice: bool, at: Duration) -> Vec<Step> {
        let company = plays.iter().filter(|plays| **plays).count() > 1;
        for (p, plays) in self.players.iter_mut().zip(plays) {
            if *plays && !p.plays {
                p.started = at;
                // Carrying on is no new turn. If another one has it by now, this one has to go.
                p.claims = at >= p.resuming_until || !company;
            }
            p.plays = *plays;
            p.claims &= p.plays;
            let until = p.unwanted.map(|until| until.min(at + OBEYING));
            p.unwanted = until.filter(|until| p.plays && at < *until);
            p.asked = p.asked.filter(|_| p.plays);
        }
        for i in 0..self.players.len() {
            let p = &mut self.players[i];
            let is_music = p.manners != Manners::Phone || at >= p.started + CHIME;
            if p.claims && is_music {
                p.claims = false;
                self.front = Some(i);
                let started = p.started;
                // Whoever was still waiting for a turn, but started before, comes too late.
                for other in &mut self.players {
                    other.claims &= other.started >= started;
                }
            }
        }
        let mut steps = Vec::new();
        self.make_way(at, &mut steps);
        self.mind_the_assistant(at, voice, &mut steps);
        steps
    }

    /// Everyone who plays without having the turn has to go.
    fn make_way(&mut self, at: Duration, steps: &mut Vec<Step>) {
        for i in 0..self.players.len() {
            let alone = (self.players.iter().enumerate()).all(|(j, p)| j == i || !p.holds_on(at));
            let front = self.front;
            let p = &mut self.players[i];
            let is_phone = p.manners == Manners::Phone;
            // The mixer already does that for music that is never mixed.
            let silence = p.manners != Manners::NeverMixed;
            if p.plays && front != Some(i) && !p.claims && p.leaving.is_none() {
                p.leaving = Some(at);
                p.asked = None;
                if silence {
                    steps.push(Step::Silence(i, true));
                }
            }
            let Some(since) = p.leaving else {
                continue;
            };
            if !p.plays || is_phone && alone {
                // It has stopped, or the other one has before anybody asked the phone to pause.
                p.leaving = None;
                if silence {
                    steps.push(Step::Silence(i, false));
                }
                if p.plays {
                    self.front = Some(i);
                }
            } else if (!is_phone || at >= since + HAND_OVER) && p.ask(at) {
                steps.push(Step::Pause(i));
            }
        }
    }

    fn mind_the_assistant(&mut self, at: Duration, voice: bool, steps: &mut Vec<Step>) {
        self.voice_since = voice.then(|| self.voice_since.unwrap_or(at));
        for i in 0..self.players.len() {
            // Someone else has started. It may only be a notification sound, so wait and see.
            let contested = (self.players.iter().enumerate()).any(|(j, p)| j != i && p.claims);
            let front = self.front;
            let p = &mut self.players[i];
            if p.manners != Manners::NeverMixed || p.leaving.is_some() {
                continue;
            }
            match self.voice_since {
                Some(since) if p.plays && at >= since + BRIEF => {
                    p.resume = p.unwanted.is_none();
                    if p.ask(at) {
                        steps.push(Step::Pause(i));
                    }
                }
                Some(_) => {}
                None if front != Some(i) => p.resume = false,
                None if p.resume && !contested => {
                    p.resume = false;
                    // Even if it still plays: it was told to pause, and is about to do so.
                    steps.push(Step::Resume(i));
                    p.resuming_until = at + RESUMING;
                }
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Step::*;

    const TICK: Duration = Duration::from_millis(100);
    /// Spotify, a phone, and a player that doesn't mind being mixed.
    const S: usize = 0;
    const B: usize = 1;
    const M: usize = 2;

    fn three() -> Turns {
        let mut turns = Turns::default();
        for manners in [Manners::NeverMixed, Manners::Phone, Manners::Player] {
            turns.join(manners);
        }
        turns
    }

    /// Plays a script: letters for what sounds (s, b, m and v for the assistant), each step lasting
    /// 100 ms. Everyone but the phone obeys. Returns what had to be done, with the step it happened
    /// in, and who is in front at the end.
    fn play(script: &[(&str, usize)]) -> (Vec<(usize, Step)>, Option<usize>) {
        let (mut turns, mut done) = (three(), Vec::new());
        let (mut step, mut paused) = (0, [false; 3]);
        for (sounds, steps) in script {
            for _ in 0..*steps {
                let plays = [(S, 's'), (B, 'b'), (M, 'm')]
                    .map(|(i, letter)| sounds.contains(letter) && !paused[i]);
                for s in turns.look(&plays, sounds.contains('v'), TICK * step as u32) {
                    match s {
                        Pause(i) if i != B => paused[i] = true,
                        Resume(i) => paused[i] = false,
                        _ => {}
                    }
                    done.push((step, s));
                }
                step += 1;
            }
        }
        (done, turns.in_front())
    }

    #[test]
    fn alone_nothing_happens() {
        let script = [("", 5), ("s", 50), ("", 5), ("b", 50), ("m", 9), ("v", 9)];
        assert_eq!(play(&script), (vec![], Some(M)));
        assert_eq!(play(&[("", 5), ("v", 9)]), (vec![], None));
    }

    #[test]
    fn the_assistant_interrupts_and_spotify_carries_on() {
        let (done, front) = play(&[("s", 10), ("sv", 30), ("s", 20)]);
        assert_eq!(done, [(14, Pause(S)), (40, Resume(S))]);
        assert_eq!(front, Some(S));
    }

    #[test]
    fn music_that_may_be_mixed_only_gets_quieter() {
        assert_eq!(play(&[("m", 10), ("mv", 30), ("m", 20)]).0, []);
        assert_eq!(play(&[("b", 20), ("bv", 30), ("b", 20)]).0, []);
    }

    #[test]
    fn a_beep_from_the_assistant_is_not_worth_a_pause() {
        assert_eq!(play(&[("s", 10), ("sv", 3), ("s", 10)]).0, []);
    }

    #[test]
    fn music_that_was_not_playing_is_not_started() {
        assert_eq!(play(&[("", 10), ("v", 30), ("", 20)]).0, []);
    }

    #[test]
    fn a_phone_that_starts_later_takes_over_for_good() {
        let (done, front) = play(&[("s", 10), ("sb", 60), ("s", 20)]);
        assert_eq!((done, front), (vec![(60, Pause(S))], Some(B)));
    }

    #[test]
    fn a_notification_sound_does_not_stop_the_music() {
        let (done, front) = play(&[("s", 10), ("sb", 45), ("s", 20)]);
        assert_eq!((done, front), (vec![], Some(S)));
        let (_, front) = play(&[("s", 10), ("", 9), ("b", 45), ("", 9)]);
        assert_eq!(front, Some(S), "the button still belongs to Spotify");
    }

    #[test]
    fn spotify_that_starts_later_silences_the_phone() {
        let (done, _) = play(&[("b", 10), ("sb", 100), ("s", 5)]);
        let asked = (60, Pause(B));
        assert_eq!(
            done,
            [(10, Silence(B, true)), asked, (110, Silence(B, false))]
        );
    }

    #[test]
    fn a_phone_that_moves_its_own_music_is_never_asked_to_pause() {
        let (done, _) = play(&[("b", 10), ("sb", 30), ("s", 50)]);
        assert_eq!(done, [(10, Silence(B, true)), (40, Silence(B, false))]);
    }

    #[test]
    fn the_phone_is_heard_again_when_spotify_stops() {
        let (done, front) = play(&[("b", 10), ("sb", 30), ("b", 50)]);
        assert_eq!(done, [(10, Silence(B, true)), (40, Silence(B, false))]);
        assert_eq!(front, Some(B));
    }

    #[test]
    fn a_player_makes_way_at_once() {
        for (script, first, last) in [
            ([("m", 10), ("sm", 20)], M, S),
            ([("s", 10), ("sm", 20)], S, M),
        ] {
            let (done, front) = play(&script);
            assert!(done.contains(&(10, Pause(first))), "{done:?}");
            assert_eq!(front, Some(last));
            // Spotify is kept apart by the mixer, the other one has to be silenced.
            let silenced = done.contains(&(10, Silence(first, true)));
            assert_eq!(silenced, first == M);
        }
    }

    #[test]
    fn a_player_that_was_asked_to_pause_does_not_come_back() {
        let mut turns = three();
        turns.look(&[false, false, true], false, TICK);
        let done = turns.look(&[true, false, true], false, TICK * 2);
        assert_eq!(done, [Silence(M, true), Pause(M)]);
        let mut look = |step| turns.look(&[false, false, true], false, TICK * step);
        assert_eq!(look(3), [], "give it a moment");
        assert_eq!(look(12), [Pause(M)], "it may not have heard");
        assert_eq!(
            turns.look(&[false; 3], false, TICK * 13),
            [Silence(M, false)]
        );
    }

    #[test]
    fn the_assistant_can_interrupt_while_the_phone_is_silenced() {
        let (done, _) = play(&[("b", 10), ("sb", 20), ("sbv", 20), ("sb", 60)]);
        assert_eq!(
            done,
            [
                (10, Silence(B, true)),
                (34, Pause(S)),
                (50, Resume(S)),
                (60, Pause(B))
            ]
        );
    }

    #[test]
    fn the_phone_stays_silent_while_spotify_gets_going_again() {
        let mut turns = three();
        let mut look =
            |step: u32, spotify, voice| turns.look(&[spotify, true, false], voice, TICK * step);
        look(0, false, false);
        assert_eq!(look(1, true, false), [Silence(B, true)]);
        look(2, true, true);
        assert_eq!(look(6, true, true), [Pause(S)]);
        look(7, false, true);
        assert_eq!(look(8, false, false), [Resume(S)]);
        (9..20).for_each(|i| assert_eq!(look(i, false, false), []));
        assert_eq!(look(20, true, false), []);
        assert_eq!(look(21, false, false), []);
        assert_eq!(look(39, false, false), [Silence(B, false)]);
    }

    #[test]
    fn a_phone_that_starts_during_the_assistant_keeps_the_turn() {
        let (done, front) = play(&[("s", 10), ("sv", 20), ("sbv", 10), ("sb", 60)]);
        assert_eq!(done, [(14, Pause(S))], "no fight over who plays");
        assert_eq!(front, Some(B));
    }

    #[test]
    fn a_notification_during_the_assistant_changes_nothing() {
        let (done, front) = play(&[("s", 10), ("sv", 20), ("sbv", 5), ("sb", 5), ("s", 20)]);
        assert_eq!(done, [(14, Pause(S)), (40, Resume(S))]);
        assert_eq!(front, Some(S));
    }

    #[test]
    fn carrying_on_is_no_new_turn() {
        // The phone started after the assistant was done, but before Spotify got going again.
        let mut turns = three();
        let mut look = |step: u32, plays: [bool; 3], voice| turns.look(&plays, voice, TICK * step);
        look(0, [true, false, false], false);
        look(1, [true, false, false], true);
        assert_eq!(look(5, [true, false, false], true), [Pause(S)]);
        look(6, [false; 3], true);
        assert_eq!(look(7, [false; 3], false), [Resume(S)]);
        look(8, [false, true, false], false);
        assert_eq!(look(12, [true, true, false], false), []);
        assert_eq!(look(58, [true, true, false], false), [Pause(S)]);
        assert_eq!(look(59, [false, true, false], false), []);
        assert_eq!(turns.in_front(), Some(B));
    }

    #[test]
    fn a_brief_answer_does_not_end_the_music() {
        let mut turns = three();
        let mut look =
            |step: u32, plays, voice| turns.look(&[plays, false, false], voice, TICK * step);
        look(0, true, false);
        look(1, true, true);
        assert_eq!(look(5, true, true), [Pause(S)]);
        // The assistant is done before Spotify has got as far as pausing.
        assert_eq!(look(6, true, false), [Resume(S)]);
        assert_eq!(look(7, false, false), []);
        assert_eq!(look(8, true, false), []);
    }

    #[test]
    fn the_phone_is_heard_again_even_while_the_assistant_speaks() {
        let (done, front) = play(&[("b", 20), ("sb", 3), ("bv", 60), ("b", 20)]);
        assert_eq!(done, [(20, Silence(B, true)), (23, Silence(B, false))]);
        assert_eq!(front, Some(B));
    }

    #[test]
    fn whoever_carries_on_late_gets_its_turn_if_nobody_else_wants_it() {
        let mut turns = three();
        let mut look = |step: u32, plays: [bool; 3], voice| turns.look(&plays, voice, TICK * step);
        look(0, [true, false, false], false);
        look(1, [true, false, false], true);
        look(5, [true, false, false], true);
        look(6, [false; 3], true);
        assert_eq!(look(7, [false; 3], false), [Resume(S)]);
        // Another player takes the turn and is gone again before Spotify gets going.
        look(8, [false, false, true], false);
        look(9, [false; 3], false);
        assert_eq!(look(10, [true, false, false], false), []);
        assert_eq!(turns.in_front(), Some(S));
    }

    #[test]
    fn two_phones_do_not_keep_each_other_silent() {
        let mut turns = Turns::default();
        for manners in [Manners::Player, Manners::Phone, Manners::Phone] {
            turns.join(manners);
        }
        turns.look(&[false, true, true], false, TICK);
        turns.look(&[true, true, true], false, TICK * 60);
        let done = turns.look(&[false, true, true], false, TICK * 61);
        assert!(done.contains(&Silence(1, false)), "{done:?}");
    }

    #[test]
    fn what_someone_stops_while_the_assistant_starts_stays_stopped() {
        let stopped = |changes_mind: bool| {
            let mut turns = three();
            turns.look(&[true, false, false], false, TICK);
            turns.look(&[true, false, false], true, TICK * 2);
            turns.dismiss(S);
            if changes_mind {
                turns.want(S);
            }
            turns.look(&[true, false, false], true, TICK * 6); // it hasn't obeyed yet
            turns.look(&[false; 3], true, TICK * 7);
            turns.look(&[false; 3], false, TICK * 30).is_empty()
        };
        assert!(stopped(false));
        assert!(!stopped(true));
    }

    #[test]
    fn a_phone_that_was_started_again_is_asked_to_pause() {
        let mut turns = three();
        let look =
            |t: &mut Turns, step: u32, spotify| t.look(&[spotify, true, false], false, TICK * step);
        look(&mut turns, 0, false);
        look(&mut turns, 60, false);
        turns.dismiss(B);
        // It starts again before the stream has ended, so nobody notices.
        look(&mut turns, 61, false);
        assert!(turns.is_unwanted(B));
        look(&mut turns, 111, false);
        assert!(!turns.is_unwanted(B));
        assert_eq!(look(&mut turns, 200, true), [Silence(B, true)]);
        assert_eq!(look(&mut turns, 250, true), [Pause(B)]);
    }

    #[test]
    fn what_someone_stopped_does_not_carry_on() {
        let mut turns = three();
        turns.look(&[true, false, false], false, TICK);
        turns.look(&[true, false, false], true, TICK * 2);
        assert_eq!(
            turns.look(&[true, false, false], true, TICK * 9),
            [Pause(S)]
        );
        turns.look(&[false; 3], true, TICK * 10);
        assert!(turns.will_resume(S), "it only waits");
        turns.dismiss(S);
        assert!(!turns.will_resume(S));
        assert_eq!(turns.look(&[false; 3], false, TICK * 11), []);
    }

    /// Everyone does what they want, for a long time. Whatever happens, these things hold.
    #[test]
    fn whatever_happens() {
        let mut seed = 1u32;
        let mut random = |below: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % below
        };
        let mut turns = three();
        let (mut plays, mut voice, mut silenced) = ([false; 3], false, [false; 3]);
        let mut together = 0;
        for step in 1..200_000u32 {
            let i = random(3) as usize;
            // A phone stops when it wants, the others also when they are told to.
            if random(if plays[i] { 80 } else { 40 }) == 0 {
                plays[i] = !plays[i];
            }
            if random(60) == 0 {
                voice = !voice;
            }
            for s in turns.look(&plays, voice, TICK * step) {
                match s {
                    // Not everyone obeys every time.
                    Pause(i) => plays[i] &= random(4) == 0,
                    Resume(i) => {
                        assert!(!voice && i == S, "step {step}");
                        plays[S] = random(4) != 0;
                    }
                    Silence(i, on) => {
                        assert_ne!(silenced[i], on, "step {step}: told twice");
                        assert_ne!(i, S, "the mixer does that");
                        silenced[i] = on;
                    }
                }
            }
            let heard = (0..3).filter(|i| plays[*i] && !silenced[*i]).count();
            // Two at once only for as long as a chime lasts, or it takes to obey.
            together = if heard > 1 { together + 1 } else { 0 };
            assert!(together < 100, "step {step}: {plays:?} {silenced:?}");
            for i in [B, M] {
                assert!(
                    plays[i] || !silenced[i] || turns.players[i].plays,
                    "step {step}"
                );
            }
        }
    }
}
