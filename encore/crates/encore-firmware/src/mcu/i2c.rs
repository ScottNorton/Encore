//! I2C bus wrapper with retry logic and post-write delay.
//!
//! Wraps Linux i2cdev with automatic retries (3 attempts, 20ms backoff)
//! and a 5ms post-write stabilization delay required by the MCU and DAC.
//!
//! Nothing may cut off a transfer in the middle, so all of them go through [`Wire`]. Two things could:
//!
//! - **A signal.** The driver in the speaker's kernel then gives up at once, but the transfer goes on,
//!   and gets mixed up with the next one. That can end in interrupts that never stop, and the speaker
//!   freezes until the watchdog restarts it. There is a signal at every start: `insmod` is done. Linux
//!   has fixed this in 3.11 ("i2c: designware: fix race between subsequent xfers"), and this is 3.8.
//! - **A restart.** The chips don't restart with the speaker. One that was just about to send a zero
//!   keeps the line down and waits for the clock. Then nobody can talk to any of them, and there is no
//!   sound and no light. After five minutes, something on the board notices, and restarts all of them.
//!   So whoever restarts the speaker has to [`close`] the bus first. See `restart.rs`.

use crate::plugin::lock;
use anyhow::{Context, Result};
use i2cdev::core::I2CDevice;
use i2cdev::linux::{LinuxI2CDevice, LinuxI2CError};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, TryLockError};
use std::thread;
use std::time::{Duration, Instant};
use tracing::{trace, warn};

const POST_WRITE_DELAY: Duration = Duration::from_millis(5);
const RETRY_DELAY: Duration = Duration::from_millis(20);
const MAX_RETRIES: u8 = 3;
/// How long to wait before the bus is closed. If it is stuck already, a restart can't make it worse.
const PATIENCE: Duration = Duration::from_secs(5);

/// What all chips are connected to. There is only one.
struct Wire(Mutex<()>);

static WIRE: Wire = Wire(Mutex::new(()));

impl Wire {
    /// Runs one transfer. Nothing cuts it off.
    fn transfer<T>(&self, work: impl FnOnce() -> T) -> T {
        let _mine = lock(&self.0);
        let _quiet = NoSignals::new();
        work()
    }

    /// Waits for the transfer that is going on, and lets no other begin. Returns whether that worked.
    fn close(&self, patience: Duration) -> bool {
        let until = Instant::now() + patience;
        loop {
            match self.0.try_lock() {
                Err(TryLockError::WouldBlock) if Instant::now() >= until => return false,
                Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(1)),
                mine => {
                    std::mem::forget(mine);
                    return true;
                }
            }
        }
    }
}

/// Only for a restart: whoever wants to talk to a chip after this waits for that.
pub fn close() {
    if !WIRE.close(PATIENCE) {
        warn!("I2C: the bus doesn't get free");
    }
}

/// No chip answers any more.
static STUCK: AtomicBool = AtomicBool::new(false);

/// Whether there is no sound and no light because of that.
pub fn is_stuck() -> bool {
    STUCK.load(Ordering::Relaxed)
}

/// As long as this exists, this thread gets no signals. They wait, or go to another one.
struct NoSignals(libc::sigset_t);

impl NoSignals {
    fn new() -> Self {
        // SAFETY: zeros are a valid set, and these only write to the sets that they are given.
        unsafe {
            let (mut all, mut before) = (std::mem::zeroed(), std::mem::zeroed());
            libc::sigfillset(&mut all);
            libc::pthread_sigmask(libc::SIG_BLOCK, &all, &mut before);
            Self(before)
        }
    }
}

impl Drop for NoSignals {
    fn drop(&mut self) {
        // SAFETY: as above. This only brings back what was there before.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, std::ptr::null_mut()) };
    }
}

/// Thin wrapper around LinuxI2CDevice with retry logic and post-write delay.
pub struct I2CBus {
    dev: LinuxI2CDevice,
    addr: u16,
}

impl I2CBus {
    pub fn open(bus: &str, addr: u16) -> Result<Self> {
        let dev = LinuxI2CDevice::new(bus, addr)
            .with_context(|| format!("failed to open I2C {bus} addr 0x{addr:02X}"))?;
        Ok(Self { dev, addr })
    }

    /// Write bytes with post-write delay and retry on I/O error.
    pub fn write(&mut self, data: &[u8]) -> Result<()> {
        for attempt in 0..MAX_RETRIES {
            match WIRE.transfer(|| self.dev.write(data)) {
                Ok(()) => {
                    trace!("I2C 0x{:02X} write {:02X?}", self.addr, data);
                    STUCK.store(false, Ordering::Relaxed);
                    thread::sleep(POST_WRITE_DELAY);
                    return Ok(());
                }
                Err(e) if attempt < MAX_RETRIES - 1 => {
                    warn!(
                        "I2C 0x{:02X} write error (attempt {}): {}",
                        self.addr,
                        attempt + 1,
                        e
                    );
                    thread::sleep(RETRY_DELAY);
                }
                Err(e) => {
                    let (is_stuck, why) = gave_up(e, self.addr);
                    STUCK.store(is_stuck, Ordering::Relaxed);
                    return Err(why);
                }
            }
        }
        unreachable!()
    }

    /// Write a single register value.
    pub fn write_reg(&mut self, reg: u8, val: u8) -> Result<()> {
        self.write(&[reg, val])
    }

    /// Read a single register value.
    pub fn read_reg(&mut self, reg: u8) -> Result<u8> {
        WIRE.transfer(|| self.dev.smbus_read_byte_data(reg))
            .with_context(|| format!("I2C 0x{:02X} read reg 0x{reg:02X}", self.addr))
    }

    /// Read N bytes (raw read, no register prefix).
    pub fn read(&mut self, buf: &mut [u8]) -> Result<()> {
        WIRE.transfer(|| self.dev.read(buf))
            .with_context(|| format!("I2C 0x{:02X} read {} bytes", self.addr, buf.len()))
    }
}

/// Whether the bus is stuck, and what to tell about it. People see that among the crash reports in the
/// dashboard, so it says what helps.
fn gave_up(why: LinuxI2CError, addr: u16) -> (bool, anyhow::Error) {
    let why = io::Error::from(why);
    let is_stuck = why.raw_os_error() == Some(libc::ETIMEDOUT);
    let mut text = format!("I2C 0x{addr:02X} write failed after {MAX_RETRIES} attempts");
    if is_stuck {
        text += ". If there is no sound and no light, wait for five minutes, or pull the plug";
    }
    (is_stuck, anyhow::Error::new(why).context(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;

    #[test]
    fn a_signal_waits_until_the_transfer_is_over() {
        static SIGNALS: AtomicU32 = AtomicU32::new(0);
        extern "C" fn count(_: libc::c_int) {
            SIGNALS.fetch_add(1, Ordering::SeqCst);
        }
        let send = || {
            // SAFETY: it only counts, and nothing else here uses this signal.
            unsafe {
                libc::signal(libc::SIGUSR2, count as *const () as libc::sighandler_t);
                libc::pthread_kill(libc::pthread_self(), libc::SIGUSR2);
            }
            SIGNALS.load(Ordering::SeqCst)
        };
        assert_eq!(send(), 1);
        let wire = Wire(Mutex::new(()));
        assert_eq!(wire.transfer(send), 1);
        assert_eq!(SIGNALS.load(Ordering::SeqCst), 2, "it isn't lost");
        assert_eq!(send(), 3);
    }

    #[test]
    fn nothing_begins_once_the_bus_is_closed() {
        static BUS: Wire = Wire(Mutex::new(()));
        let ((begin, begins), (end, ends)) = (mpsc::channel(), mpsc::channel());
        let transfer = thread::spawn(move || {
            BUS.transfer(|| {
                begin.send(()).unwrap();
                ends.recv().unwrap();
            });
        });
        begins.recv().unwrap();
        assert!(!BUS.close(Duration::from_millis(20)), "one is going on");
        end.send(()).unwrap();
        transfer.join().unwrap();
        assert!(BUS.close(Duration::from_secs(5)));

        let (begin, begins) = mpsc::channel();
        thread::spawn(move || BUS.transfer(|| begin.send(())));
        assert!(begins.recv_timeout(Duration::from_millis(100)).is_err());
    }

    #[test]
    fn a_stuck_bus_is_something_else_than_a_chip_that_fails() {
        let (is_stuck, why) = gave_up(LinuxI2CError::Errno(libc::ETIMEDOUT), 0x20);
        let why = format!("{why:#}");
        assert!(is_stuck && why.starts_with("I2C 0x20 write failed after 3 attempts. If"));
        assert!(why.contains("plug") && why.contains("(os error 110)"));
        // This one is only about a single chip.
        let (is_stuck, why) = gave_up(LinuxI2CError::Errno(libc::EREMOTEIO), 0x20);
        assert!(!is_stuck && !format!("{why:#}").contains("plug"));
    }
}
