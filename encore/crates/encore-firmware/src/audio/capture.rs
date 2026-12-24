//! Reads the microphones while somebody listens, see [`Microphone`].
//!
//! Opens `/dev/snd/pcmC1D0c` (DSP mic output) at 48kHz stereo S32_LE,
//! deinterleaves into left (recognition/beamformed) and right (call/near-field)
//! channels, downsamples 48→16kHz via 3:1 decimation, and passes on
//! 16kHz mono S16.
//!
//! The device is opened once, right after the start, and stays open: opening it sets the clock that
//! it shares with the loudspeakers, and the stock kernel's sound driver frees its buffer while a
//! transfer may still be running. While nobody listens, it is stopped, and nothing gets from the
//! chip into memory. Closing it wouldn't switch off more than that.
//!
//! The capture thread is a dedicated OS thread (like the mixer thread) for
//! deterministic timing — it must not run on tokio's thread pool.

use super::microphone::{Heard, Microphone};
use super::pcm::{
    pcm_drop, pcm_hw_params, pcm_prepare, pcm_readi, pcm_start, pcm_sw_params, SndPcmHwParams,
    SndPcmSwParams, SndXferi, ACCESS_RW_INTERLEAVED, FORMAT_S32_LE, INTERVAL_BUFFER_SIZE,
    INTERVAL_CHANNELS, INTERVAL_PERIOD_SIZE, INTERVAL_RATE,
};
use anyhow::{Context, Result};
use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use tracing::warn;

/// Reads the microphones until it is dropped.
pub struct Capture {
    microphone: Microphone,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    /// While `muted` is set, everyone gets silence.
    pub fn start(
        card: u32,
        device: u32,
        microphone: Microphone,
        muted: Arc<AtomicBool>,
    ) -> Result<Capture> {
        let running = Arc::new(AtomicBool::new(true));
        let (goes_on, listeners) = (running.clone(), microphone.clone());
        let thread = std::thread::Builder::new()
            .name("encore-capture".into())
            .spawn(move || capture(|| Mics::open(card, device), &listeners, &goes_on, &muted))
            .context("failed to spawn capture thread")?;
        Ok(Capture {
            microphone,
            running,
            thread: Some(thread),
        })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        self.microphone.wake();
        if let Some(Err(e)) = self.thread.take().map(JoinHandle::join) {
            warn!("Capture: thread panicked: {e:?}");
        }
    }
}

/// How long to wait after the device couldn't be opened or read.
const RETRY: Duration = Duration::from_secs(5);
/// Reads that may fail in a row, with a new start after each, before it gets a longer rest.
const MOST_ERRORS: u32 = 50;
/// After a stop, the last transfer still goes on for up to 5.3 ms. If anything else happened before
/// it has ended, the driver would take it for the next one.
const SETTLE: Duration = Duration::from_millis(20);
/// Frames that are read at a time,
const PERIOD: usize = 256;
/// and how many of those the driver has room for.
const PERIODS: usize = 16;

/// The sound device, or a pretend one.
trait Device {
    fn start(&self) -> nix::Result<()>;
    fn stop(&self);
    /// Fills `stereo`, which has room for one period. Returns how many frames there were.
    fn read(&self, stereo: &mut [i32]) -> nix::Result<usize>;
}

/// It runs for as long as this exists, and has come to rest once this is gone. The only way to
/// start it, so whatever happens, nothing else is done to it before that.
struct Running<'a, D: Device>(&'a D);

impl<'a, D: Device> Running<'a, D> {
    fn start(device: &'a D) -> nix::Result<Self> {
        let running = Running(device);
        device.start()?;
        Ok(running)
    }
}

impl<D: Device> Drop for Running<'_, D> {
    fn drop(&mut self) {
        self.0.stop();
        std::thread::sleep(SETTLE);
    }
}

/// Throw away the samples just read while the mic is muted, leaving silence.
///
/// All mic audio enters the firmware here, so this covers every listener and
/// doesn't depend on the DSP's own mute.
/// They get silence rather than nothing because Home Assistant ends a voice
/// command when it hears quiet.
fn silence_if_muted(muted: &AtomicBool, samples: &mut [i32]) {
    if muted.load(Ordering::Acquire) {
        samples.fill(0);
    }
}

/// The device only runs while someone listens.
fn capture<D: Device>(
    open: impl Fn() -> Result<D>,
    microphone: &Microphone,
    running: &AtomicBool,
    muted: &AtomicBool,
) {
    let (mut device, mut has_failed) = (None, false);
    loop {
        if device.is_none() {
            match open() {
                Ok(opened) => device = Some(opened),
                Err(e) if !has_failed => {
                    warn!("Capture: can't open the microphones, trying again: {e:#}");
                    has_failed = true;
                }
                Err(_) => {}
            }
        }
        if !microphone.wait_until_needed(running) {
            return;
        }
        if let Some(device) = &device {
            microphone.switched(true);
            let end = listen(device, microphone, running, muted);
            microphone.switched(false);
            let Err(e) = end else { continue };
            warn!("Capture: the microphones deliver nothing, trying again: {e}");
        }
        microphone.pause(RETRY, running);
    }
}

struct Mics(File);

impl Mics {
    /// Opens the device and sets it up, but doesn't start it.
    fn open(card: u32, device: u32) -> Result<Mics> {
        let path = format!("/dev/snd/pcmC{}D{}c", card, device);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("failed to open {path}"))?;

        let fd = file.as_raw_fd();

        // Configure hardware params — stereo S32_LE at 48kHz
        let mut hw = SndPcmHwParams::new();
        hw.masks[0].set_single(ACCESS_RW_INTERLEAVED);
        hw.masks[1].set_single(FORMAT_S32_LE);
        hw.intervals[INTERVAL_CHANNELS].set_exact(2);
        hw.intervals[INTERVAL_RATE].set_exact(48000);
        hw.intervals[INTERVAL_PERIOD_SIZE].set_exact(PERIOD as u32);
        let buffer_size = (PERIOD * PERIODS) as u32;
        hw.intervals[INTERVAL_BUFFER_SIZE].set_exact(buffer_size);

        unsafe {
            pcm_hw_params(fd, &mut hw).context("Capture: HW_PARAMS failed")?;
        }

        let actual_buffer = hw.intervals[INTERVAL_BUFFER_SIZE].min;

        // Software params — start immediately on first read
        let mut boundary = actual_buffer;
        while boundary * 2 <= 0x7FFF_FFFF {
            boundary *= 2;
        }

        let mut sw = SndPcmSwParams {
            tstamp_mode: 0,
            period_step: 1,
            sleep_min: 0,
            avail_min: PERIOD as u32,
            xfer_align: 0,
            start_threshold: 1, // start capture immediately
            stop_threshold: actual_buffer,
            silence_threshold: 0,
            silence_size: 0,
            boundary,
            reserved: [0; 64],
        };

        unsafe {
            pcm_sw_params(fd, &mut sw).context("Capture: SW_PARAMS failed")?;
        }

        Ok(Mics(file))
    }
}

impl Device for Mics {
    fn start(&self) -> nix::Result<()> {
        let fd = self.0.as_raw_fd();
        unsafe {
            pcm_prepare(fd)?;
            // Capture must be explicitly started before the ring buffer fills.
            pcm_start(fd)?;
        }
        Ok(())
    }

    fn stop(&self) {
        let _ = unsafe { pcm_drop(self.0.as_raw_fd()) };
    }

    /// Transfer one period of interleaved stereo S32 frames via the
    /// SNDRV_PCM_IOCTL_READI_FRAMES ioctl. The plain read() syscall returns
    /// ENOTTY for PCM capture on the BG2CDP 3.8 kernel; the READI ioctl is the
    /// working path (verified against stock arecord/libasound via strace).
    /// A blocking READI fills the full requested period before returning.
    fn read(&self, stereo: &mut [i32]) -> nix::Result<usize> {
        let mut xferi = SndXferi {
            result: 0,
            buf: stereo.as_mut_ptr() as *mut core::ffi::c_void,
            frames: stereo.len() / 2,
        };
        unsafe { pcm_readi(self.0.as_raw_fd(), &mut xferi) }?;
        Ok(xferi.result.max(0) as usize)
    }
}

/// Reads for as long as someone listens, or until it fails too often in a row.
fn listen(
    device: &impl Device,
    microphone: &Microphone,
    running: &AtomicBool,
    muted: &AtomicBool,
) -> nix::Result<()> {
    let mut read_buf = vec![0i32; PERIOD * 2]; // stereo
    let mut consecutive_errors = 0u32;
    loop {
        let result = Running::start(device).and_then(|_running| {
            // What the driver still has in its memory may be from the last time.
            let mut old = PERIODS;
            while running.load(Ordering::Acquire) && microphone.is_needed() {
                let frames = match device.read(&mut read_buf) {
                    Ok(frames) => frames,
                    Err(nix::errno::Errno::EINTR) => continue,
                    Err(nix::errno::Errno::EAGAIN) => {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                if old > 0 {
                    old -= 1;
                    continue;
                }
                consecutive_errors = 0;
                silence_if_muted(muted, &mut read_buf);
                let (far, near) = to_16k(&read_buf[..frames * 2]);
                microphone.hear(Heard { far, near });
            }
            Ok(())
        });
        let Err(e) = result else { return Ok(()) };
        // EPIPE (overrun), ESTRPIPE (stream suspended), EBADFD (stale stream
        // state), or any other errno: it has stopped by now, and starts again.
        consecutive_errors += 1;
        if consecutive_errors == 1 {
            warn!("Capture: READI error ({e}), starting again");
        }
        if consecutive_errors > MOST_ERRORS {
            return Err(e);
        }
    }
}

/// Deinterleaves stereo S32 into two mono streams, 48 kHz to 16 kHz, S32 to S16.
fn to_16k(stereo: &[i32]) -> (Arc<[i16]>, Arc<[i16]>) {
    // Average 3 frames
    let channel = |c: usize| {
        let threes = stereo.chunks_exact(6);
        let sum = threes.map(move |f| i64::from(f[c]) + i64::from(f[c + 2]) + i64::from(f[c + 4]));
        // It fits, because an average is never larger than its largest part.
        sum.map(|sum| ((sum / 3) >> 16) as i16).collect()
    };
    (channel(0), channel(1))
}

#[cfg(test)]
mod tests {
    use super::super::microphone::Purpose;
    use super::*;
    use std::sync::atomic::AtomicU32;
    use std::sync::Mutex;
    use std::time::Instant;

    #[test]
    fn downsample_3_to_1_averaging() {
        // Simulate 6 stereo S32 frames (12 samples), expect 2 output frames per channel
        let frames: Vec<i32> = vec![
            // Frame 0: L=0x10000, R=0x20000
            0x0001_0000,
            0x0002_0000,
            // Frame 1: L=0x20000, R=0x40000
            0x0002_0000,
            0x0004_0000,
            // Frame 2: L=0x30000, R=0x60000
            0x0003_0000,
            0x0006_0000,
            // Frame 3: L=0x40000, R=0x80000
            0x0004_0000,
            0x0008_0000,
            // Frame 4: L=0x50000, R=0xA0000
            0x0005_0000,
            0x000A_0000,
            // Frame 5: L=0x60000, R=0xC0000
            0x0006_0000,
            0x000C_0000,
        ];

        let (left, right) = to_16k(&frames);
        // Left: avg(1,2,3) = 2, avg(4,5,6) = 5
        assert_eq!(left[0], 2);
        assert_eq!(left[1], 5);
        // Right: avg(2,4,6) = 4, avg(8,10,12) = 10
        assert_eq!(right[0], 4);
        assert_eq!(right[1], 10);
        assert_eq!((left.len(), right.len()), (2, 2));
        // The loudest there is stays as it is.
        let (low, high) = to_16k(&[i32::MIN, i32::MAX].repeat(3));
        assert_eq!((low[0], high[0]), (i16::MIN, i16::MAX));
    }

    #[test]
    fn muted_samples_become_silence_until_unmuted() {
        let muted = AtomicBool::new(false);
        let mut samples = [5, -6, i32::MAX, i32::MIN];
        silence_if_muted(&muted, &mut samples);
        assert_eq!(samples, [5, -6, i32::MAX, i32::MIN]);

        muted.store(true, Ordering::Release);
        silence_if_muted(&muted, &mut samples);
        assert_eq!(samples, [0; 4]);
    }

    /// What was done to it, and when.
    type Diary = Arc<Mutex<Vec<(&'static str, Instant)>>>;

    /// Every period it delivers has the number since the last start in it.
    struct Pretend {
        diary: Diary,
        number: AtomicU32,
        /// Fails after this many periods.
        fails_at: u32,
    }

    impl Pretend {
        fn note(&self, what: &'static str) {
            self.diary.lock().unwrap().push((what, Instant::now()));
        }
    }

    impl Device for Pretend {
        fn start(&self) -> nix::Result<()> {
            self.note("start");
            self.number.store(0, Ordering::Relaxed);
            Ok(())
        }

        fn stop(&self) {
            self.note("stop");
        }

        fn read(&self, stereo: &mut [i32]) -> nix::Result<usize> {
            std::thread::sleep(Duration::from_micros(200));
            let number = self.number.fetch_add(1, Ordering::Relaxed);
            if number >= self.fails_at {
                return Err(nix::errno::Errno::EPIPE);
            }
            stereo.fill((number as i32) << 16);
            Ok(stereo.len() / 2)
        }
    }

    impl Drop for Pretend {
        fn drop(&mut self) {
            self.note("close");
        }
    }

    /// Runs it while `during` happens, and returns the diary.
    fn diary(fails_at: u32, during: impl FnOnce(&Microphone)) -> Vec<&'static str> {
        let (diary, microphone) = (Diary::default(), Microphone::default());
        let running = Arc::new(AtomicBool::new(true));
        let thread = {
            let (diary, listeners, running) = (diary.clone(), microphone.clone(), running.clone());
            std::thread::spawn(move || {
                let open = || {
                    let device = Pretend {
                        diary: diary.clone(),
                        number: AtomicU32::new(0),
                        fails_at,
                    };
                    device.note("open");
                    Ok(device)
                };
                capture(open, &listeners, &running, &AtomicBool::new(false));
            })
        };
        during(&microphone);
        running.store(false, Ordering::Release);
        microphone.wake();
        thread.join().unwrap();
        let diary = diary.lock().unwrap();
        for both in diary.windows(2) {
            if let [("stop", stopped), (next, at)] = both {
                assert!(
                    at.duration_since(*stopped) >= SETTLE,
                    "{next} came too soon"
                );
            }
        }
        diary.iter().map(|(what, _)| *what).collect()
    }

    /// Listens until this many pieces have come, and returns the lowest number in them.
    fn hear(microphone: &Microphone, pieces: usize) -> i16 {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut listening = microphone.listen(Purpose::Voice);
        let heard = (0..pieces).map(|_| runtime.block_on(listening.next()).unwrap().far[0]);
        heard.min().unwrap()
    }

    #[test]
    fn it_is_opened_once_and_always_comes_to_rest() {
        let wait = || std::thread::sleep(Duration::from_millis(50));
        let done = diary(u32::MAX, |microphone| {
            for _ in 0..2 {
                wait();
                let oldest = hear(microphone, 5);
                assert_eq!(oldest, PERIODS as i16, "that was from the last time");
            }
            wait();
        });
        let once = ["start", "stop"];
        assert_eq!(done, [&["open"], &once[..], &once, &["close"]].concat());
        // Nobody listens at all.
        assert_eq!(diary(u32::MAX, |_| wait()), ["open", "close"]);
    }

    #[test]
    fn it_also_comes_to_rest_between_two_tries() {
        // Every try delivers something, so it goes on for as long as someone listens.
        let done = diary(PERIODS as u32 + 2, |m| {
            assert_eq!(hear(m, 6), PERIODS as i16)
        });
        assert_eq!((done[0], done[done.len() - 1]), ("open", "close"));
        let between = &done[1..done.len() - 1];
        assert!(between.len() >= 6, "{done:?}");
        assert!(
            between.chunks(2).all(|c| c == ["start", "stop"]),
            "{done:?}"
        );
    }

    #[test]
    fn a_device_that_delivers_nothing_gets_a_rest() {
        let done = diary(0, |m| {
            let _listening = m.listen(Purpose::Voice);
            std::thread::sleep((SETTLE + Duration::from_millis(10)) * (MOST_ERRORS + 20));
        });
        assert_eq!(done.iter().filter(|d| **d == "open").count(), 1);
        let starts = done.iter().filter(|d| **d == "start").count();
        assert_eq!(starts, MOST_ERRORS as usize + 1);
    }

    #[test]
    fn it_ends_at_once_although_the_device_is_missing() {
        let microphone = Microphone::default();
        for _ in 0..2 {
            let muted = Arc::new(AtomicBool::new(false));
            let capture = Capture::start(99, 0, microphone.clone(), muted).unwrap();
            let _listening = microphone.listen(Purpose::Voice);
            std::thread::sleep(Duration::from_millis(50));
            let start = std::time::Instant::now();
            drop(capture);
            assert!(start.elapsed() < RETRY / 2);
        }
    }
}
