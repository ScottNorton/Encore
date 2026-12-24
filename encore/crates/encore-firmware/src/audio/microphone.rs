//! Who may hear what the microphones pick up.
//!
//! The microphones are only on while something listens. Whoever wants to says so with a
//! [`Purpose`], and gets a [`Listening`]. They go off by themselves once the last of those is
//! dropped, also after an error or a panic. `capture.rs` does the rest: it starts the device,
//! reads it, and stops it again.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::info;

/// Everything the microphones are ever on for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Home Assistant is connected to the voice service.
    Voice,
    /// The room sensor is switched on. It only looks at how loud it is.
    RoomSensor,
    /// Someone tries the microphones on the Sound page, which shows how loud it is.
    LevelTest,
}

impl Purpose {
    fn name(self) -> &'static str {
        match self {
            Purpose::Voice => "the voice assistant",
            Purpose::RoomSensor => "the room sensor",
            Purpose::LevelTest => "the microphone test",
        }
    }
}

/// A few milliseconds of sound, mono at 16 kHz, from each of the DSP's two streams.
#[derive(Debug, Clone)]
pub struct Heard {
    /// From all over the room, made for understanding speech.
    pub far: Arc<[i16]>,
    /// From nearby, made for calls.
    pub near: Arc<[i16]>,
}

/// How loud it is: the average (RMS) and the peak, each from 0 to 1.
pub fn level(samples: &[i16]) -> (f32, f32) {
    let (mut sum, mut peak) = (0f64, 0f64);
    for sample in samples {
        let x = f64::from(*sample) / 32768.0;
        sum += x * x;
        peak = peak.max(x.abs());
    }
    let average = (sum / samples.len().max(1) as f64).sqrt();
    (average as f32, peak as f32)
}

/// Pieces that can wait for a listener, about 40 ms. After that it misses some, because the others
/// can't wait for it.
const WAITING: usize = 8;

#[derive(Clone, Default)]
pub struct Microphone(Arc<Shared>);

#[derive(Default)]
struct Shared {
    room: Mutex<Room>,
    changed: Condvar,
}

#[derive(Default)]
struct Room {
    listeners: Vec<Listener>,
    last: u64,
    is_on: bool,
}

struct Listener {
    number: u64,
    purpose: Purpose,
    to: mpsc::Sender<Heard>,
}

impl Room {
    fn purposes(&self) -> String {
        let mut names: Vec<_> = self.listeners.iter().map(|l| l.purpose.name()).collect();
        names.sort_unstable();
        names.dedup();
        names.join(" and ")
    }
}

/// The microphones are on for as long as this exists.
pub struct Listening {
    from: mpsc::Receiver<Heard>,
    number: u64,
    microphone: Microphone,
}

impl Listening {
    /// The next piece, or `None` if there will never be one again.
    pub async fn next(&mut self) -> Option<Heard> {
        self.from.recv().await
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        let mut room = self.microphone.room();
        room.listeners.retain(|l| l.number != self.number);
        self.microphone.0.changed.notify_all();
    }
}

impl Microphone {
    fn room(&self) -> MutexGuard<'_, Room> {
        self.0.room.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn listen(&self, purpose: Purpose) -> Listening {
        let (to, from) = mpsc::channel(WAITING);
        let mut room = self.room();
        room.last += 1;
        let number = room.last;
        let is_new = !room.listeners.iter().any(|l| l.purpose == purpose);
        room.listeners.push(Listener {
            number,
            purpose,
            to,
        });
        let joins = room.is_on && is_new;
        self.0.changed.notify_all();
        // Writing to the log takes time, and nobody could hear anything during it.
        drop(room);
        if joins {
            info!("Microphone: now also on for {}", purpose.name());
        }
        Listening {
            from,
            number,
            microphone: self.clone(),
        }
    }

    pub fn is_needed(&self) -> bool {
        !self.room().listeners.is_empty()
    }

    /// Waits until someone listens. Returns `false` once `running` says that it's over, see
    /// [`Microphone::wake`].
    pub fn wait_until_needed(&self, running: &AtomicBool) -> bool {
        let is_idle =
            |room: &mut Room| running.load(Ordering::Acquire) && room.listeners.is_empty();
        let waited = self.0.changed.wait_while(self.room(), is_idle);
        drop(waited.unwrap_or_else(PoisonError::into_inner));
        running.load(Ordering::Acquire)
    }

    /// The same as a pause, but it ends when nobody listens any more, or when it's over.
    pub fn pause(&self, time: Duration, running: &AtomicBool) {
        let goes_on =
            |room: &mut Room| running.load(Ordering::Acquire) && !room.listeners.is_empty();
        let waited = self
            .0
            .changed
            .wait_timeout_while(self.room(), time, goes_on);
        drop(waited.unwrap_or_else(PoisonError::into_inner));
    }

    /// Has everyone who waits look again.
    pub fn wake(&self) {
        // With the lock, or it could come just before someone starts to wait.
        let _room = self.room();
        self.0.changed.notify_all();
    }

    /// The device was started or stopped.
    pub fn switched(&self, on: bool) {
        let mut room = self.room();
        if std::mem::replace(&mut room.is_on, on) == on {
            return;
        }
        let purposes = room.purposes();
        drop(room);
        if on {
            info!("Microphone: on, for {purposes}");
        } else {
            info!("Microphone: off");
        }
    }

    /// Passes a piece on to everyone who listens.
    pub fn hear(&self, heard: Heard) {
        for listener in &self.room().listeners {
            let _ = listener.to.try_send(heard.clone());
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    /// The same sound in both streams.
    pub fn sound(samples: &[i16]) -> Heard {
        Heard {
            far: samples.into(),
            near: samples.into(),
        }
    }

    fn until(what: &str, is_so: impl Fn() -> bool) {
        let start = Instant::now();
        while !is_so() {
            assert!(start.elapsed() < Duration::from_secs(5), "{what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn it_is_only_on_while_someone_listens() {
        let microphone = Microphone::default();
        let running = Arc::new(AtomicBool::new(true));
        let (opened, is_open) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        // What `capture.rs` does with the real one.
        let device = {
            let (m, running) = (microphone.clone(), running.clone());
            let (opened, is_open) = (opened.clone(), is_open.clone());
            std::thread::spawn(move || {
                while m.wait_until_needed(&running) {
                    opened.fetch_add(1, Ordering::SeqCst);
                    is_open.store(true, Ordering::SeqCst);
                    while m.is_needed() && running.load(Ordering::Acquire) {
                        m.hear(sound(&[7]));
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    is_open.store(false, Ordering::SeqCst);
                }
            })
        };
        let open = || is_open.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(opened.load(Ordering::SeqCst), 0, "nobody has asked");

        let mut voice = microphone.listen(Purpose::Voice);
        assert_eq!(&*voice.from.blocking_recv().unwrap().far, [7]);
        let test = microphone.listen(Purpose::LevelTest);
        drop(voice);
        std::thread::sleep(Duration::from_millis(20));
        assert!(open(), "the other one still listens");
        drop(test);
        until("still open", || !open());
        assert_eq!(opened.load(Ordering::SeqCst), 1);

        // A panic doesn't leave it on either.
        let m = microphone.clone();
        let failed = std::thread::spawn(move || {
            let mut listening = m.listen(Purpose::RoomSensor);
            listening.from.blocking_recv().unwrap();
            panic!("on purpose");
        });
        assert!(failed.join().is_err());
        until("still open after a panic", || !open());
        assert_eq!(opened.load(Ordering::SeqCst), 2);

        running.store(false, Ordering::Release);
        microphone.wake();
        device.join().unwrap();
    }

    #[test]
    fn nobody_gets_what_was_said_before() {
        let microphone = Microphone::default();
        microphone.hear(sound(&[1]));
        let mut listening = microphone.listen(Purpose::Voice);
        microphone.hear(sound(&[2]));
        assert_eq!(&*listening.from.try_recv().unwrap().far, [2]);
        // Someone who doesn't keep up can't fill the memory.
        for _ in 0..1_000 {
            microphone.hear(sound(&[3]));
        }
        assert_eq!(
            std::iter::from_fn(|| listening.from.try_recv().ok()).count(),
            WAITING
        );
    }

    #[test]
    fn levels_are_between_zero_and_one() {
        assert_eq!(level(&[]), (0.0, 0.0));
        assert_eq!(level(&[0; 8]), (0.0, 0.0));
        assert_eq!(level(&[i16::MIN; 8]), (1.0, 1.0));
        let (average, peak) = level(&[16384, -16384, 0, 0]);
        assert!((average - 0.3536).abs() < 0.001 && peak == 0.5);
    }
}
