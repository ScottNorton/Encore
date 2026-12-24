//! Reads the microphones while somebody listens, see [`Microphone`].
//!
//! Opens `/dev/snd/pcmC1D0c` (DSP mic output) at 48kHz stereo S32_LE,
//! deinterleaves into left (recognition/beamformed) and right (call/near-field)
//! channels, downsamples 48→16kHz via 3:1 decimation, and passes on
//! 16kHz mono S16.
//!
//! The capture thread is a dedicated OS thread (like the mixer thread) for
//! deterministic timing — it must not run on tokio's thread pool.

use super::microphone::{Heard, Microphone};
use super::pcm::{
    pcm_hw_params, pcm_prepare, pcm_readi, pcm_start, pcm_sw_params, SndPcmHwParams,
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
            .spawn(move || capture_thread(card, device, &listeners, &goes_on, &muted))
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
/// Reads that may fail in a row, 20 ms apart, before the device is closed and opened again.
const MOST_ERRORS: u32 = 50;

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

/// The device is only open while someone listens.
fn capture_thread(
    card: u32,
    device: u32,
    microphone: &Microphone,
    running: &AtomicBool,
    muted: &AtomicBool,
) {
    let mut has_failed = false;
    while microphone.wait_until_needed(running) {
        match open(card, device) {
            Ok((file, period)) => {
                microphone.switched(true);
                let end = listen(&file, period, microphone, running, muted);
                drop(file);
                microphone.switched(false);
                has_failed = end.is_err();
                if let Err(e) = end {
                    warn!("Capture: the microphones deliver nothing, trying again: {e}");
                    microphone.pause(RETRY, running);
                }
            }
            Err(e) => {
                if !std::mem::replace(&mut has_failed, true) {
                    warn!("Capture: can't open the microphones, trying again: {e:#}");
                }
                microphone.pause(RETRY, running);
            }
        }
    }
}

/// Opens the device and starts it. Returns it with the frames it delivers at a time.
fn open(card: u32, device: u32) -> Result<(File, usize)> {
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
    hw.intervals[INTERVAL_PERIOD_SIZE].set_exact(256);
    let buffer_size = 256 * 16;
    hw.intervals[INTERVAL_BUFFER_SIZE].set_exact(buffer_size);

    unsafe {
        pcm_hw_params(fd, &mut hw).context("Capture: HW_PARAMS failed")?;
    }

    let actual_period = hw.intervals[INTERVAL_PERIOD_SIZE].min;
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
        avail_min: actual_period,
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

    unsafe {
        pcm_prepare(fd).context("Capture: PREPARE failed")?;
        // Capture must be explicitly started before the ring buffer fills.
        pcm_start(fd).context("Capture: START failed")?;
    }

    Ok((file, actual_period as usize))
}

/// Reads for as long as someone listens, or until it fails too often in a row.
fn listen(
    file: &File,
    frames_per_period: usize,
    microphone: &Microphone,
    running: &AtomicBool,
    muted: &AtomicBool,
) -> nix::Result<()> {
    let fd = file.as_raw_fd();
    let samples_per_period = frames_per_period * 2; // stereo
    let mut read_buf: Vec<i32> = vec![0i32; samples_per_period];

    // One failure heals by itself (re-prepare). A truly wedged device has to be opened again.
    let mut consecutive_errors = 0u32;

    while running.load(Ordering::Acquire) && microphone.is_needed() {
        // Transfer one period of interleaved stereo S32 frames via the
        // SNDRV_PCM_IOCTL_READI_FRAMES ioctl. The plain read() syscall returns
        // ENOTTY for PCM capture on the BG2CDP 3.8 kernel; the READI ioctl is the
        // working path (verified against stock arecord/libasound via strace).
        // A blocking READI fills the full requested period before returning.
        let mut xferi = SndXferi {
            result: 0,
            buf: read_buf.as_mut_ptr() as *mut core::ffi::c_void,
            frames: frames_per_period,
        };
        match unsafe { pcm_readi(fd, &mut xferi) } {
            Ok(_) => consecutive_errors = 0,
            Err(nix::errno::Errno::EAGAIN) => {
                std::thread::sleep(std::time::Duration::from_millis(1));
                continue;
            }
            Err(nix::errno::Errno::EINTR) => continue,
            Err(e) => {
                // EPIPE (overrun), ESTRPIPE (stream suspended), EBADFD (stale stream
                // state), or any other errno: re-prepare and restart rather than dying.
                consecutive_errors += 1;
                if consecutive_errors == 1 {
                    warn!("Capture: READI error ({e}), re-preparing");
                }
                if consecutive_errors > MOST_ERRORS {
                    return Err(e);
                }
                let recovered = unsafe { pcm_prepare(fd) }.and_then(|_| unsafe { pcm_start(fd) });
                if recovered.is_err() || consecutive_errors > 1 {
                    // Device not ready yet — back off so we don't hot-spin the CPU.
                    std::thread::sleep(Duration::from_millis(20));
                }
                continue;
            }
        }
        let frames_read = xferi.result.max(0) as usize;
        if frames_read == 0 {
            continue;
        }

        silence_if_muted(muted, &mut read_buf);

        let (far, near) = to_16k(&read_buf[..frames_read * 2]);
        microphone.hear(Heard { far, near });
    }
    Ok(())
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
