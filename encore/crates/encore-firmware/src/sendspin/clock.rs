//! Sendspin RC1 clock synchronization: 2D Kalman time filter and burst tracker.
//!
//! Implements spec §9 verbatim:
//! - Monotonic microsecond client clock (strictly positive timestamps).
//! - Sequential 8-message `client/time` bursts; only valid bursts (all 8 replies
//!   received without timeout) feed the filter, using the single sample with the
//!   smallest `max_error > 0`.
//! - 2D Kalman filter tracking `(offset, drift)` with adaptive covariance
//!   forgetting and SNR-gated drift application.

use std::time::{Duration, Instant};

// Normative parameter values from Sendspin spec §9.1.1.
const PROCESS_STD_DEV: f64 = 0.0;
const DRIFT_PROCESS_STD_DEV: f64 = 1e-11;
const FORGET_FACTOR: f64 = 2.0;
const ADAPTIVE_CUTOFF: f64 = 3.0;
const MIN_SAMPLES: u32 = 100;
const DRIFT_SIGNIFICANCE_THRESHOLD: f64 = 2.0;
const MAX_ERROR_SCALE: f64 = 0.5;

/// Number of sequential `client/time` messages in a valid burst (spec §9).
pub const BURST_SIZE: usize = 8;

/// Maximum wait for a single `server/time` reply before aborting the burst.
pub const BURST_REPLY_TIMEOUT: Duration = Duration::from_secs(1);

/// Interval between bursts while settling (`count < SETTLE_SAMPLES`).
pub const BURST_INTERVAL_SETTLING: Duration = Duration::from_secs(1);

/// Interval between bursts in steady state (must be <= 10s per spec §9).
pub const BURST_INTERVAL_STEADY: Duration = Duration::from_secs(5);

/// Sample count at which the filter transitions from settling to steady-state cadence.
pub const SETTLE_SAMPLES: u32 = 10;

/// Positive monotonic microsecond clock anchored at creation.
#[derive(Debug, Clone)]
pub struct MonotonicClock {
    origin: Instant,
}

impl MonotonicClock {
    /// Anchor a new monotonic clock. Starts at 1_000_000 µs (1 s) so all timestamps
    /// are strictly positive and `time_added > last_update (0)` on the first sample.
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }

    pub fn now_micros(&self) -> i64 {
        1_000_000i64 + self.origin.elapsed().as_micros() as i64
    }
}

/// Half round-trip delay bound on offset error (spec §9.1).
pub fn compute_max_error(t1: i64, t2: i64, t3: i64, t4: i64) -> i64 {
    ((t4 - t1) - (t3 - t2)) / 2
}

/// Offset measurement `server_clock - client_clock` (spec §9.1).
pub fn compute_offset_measurement(t1: i64, t2: i64, t3: i64, t4: i64) -> i64 {
    ((t2 - t1) + (t3 - t4)) / 2
}

/// Sendspin two-dimensional Kalman time filter (spec §9.1).
#[derive(Debug, Clone)]
pub struct TimeFilter {
    offset: f64,
    drift: f64,
    p_oo: f64,
    p_od: f64,
    p_dd: f64,
    last_update: i64,
    count: u32,
    use_drift: bool,
    last_rtt_us: Option<i64>,
}

impl TimeFilter {
    pub fn new() -> Self {
        Self {
            offset: 0.0,
            drift: 0.0,
            p_oo: f64::INFINITY,
            p_od: 0.0,
            p_dd: 0.0,
            last_update: 0,
            count: 0,
            use_drift: false,
            last_rtt_us: None,
        }
    }

    /// Feed a single `(t1, t2, t3, t4)` exchange (all in microseconds).
    /// Returns `true` if accepted, `false` if discarded.
    pub fn update_from_exchange(&mut self, t1: i64, t2: i64, t3: i64, t4: i64) -> bool {
        let measurement = compute_offset_measurement(t1, t2, t3, t4);
        let max_error = compute_max_error(t1, t2, t3, t4);
        let accepted = self.update(measurement, max_error, t4);
        if accepted {
            self.last_rtt_us = Some((t4 - t1) - (t3 - t2));
        }
        accepted
    }

    /// Feed `(measurement, max_error, time_added)` directly (spec §9.1.2).
    pub fn update(&mut self, measurement: i64, max_error: i64, time_added: i64) -> bool {
        if time_added <= self.last_update || max_error <= 0 {
            return false;
        }
        let dt = (time_added - self.last_update) as f64;
        self.last_update = time_added;

        let measurement = measurement as f64;
        let max_error = max_error as f64;
        let r = (MAX_ERROR_SCALE * max_error) * (MAX_ERROR_SCALE * max_error);

        if self.count == 0 {
            self.offset = measurement;
            self.p_oo = r;
            self.drift = 0.0;
            self.count = 1;
            return true;
        }

        if self.count == 1 {
            self.drift = (measurement - self.offset) / dt;
            self.p_dd = (self.p_oo + r) / (dt * dt);
            self.offset = measurement;
            self.p_oo = r;
            self.count = 2;
            return true;
        }

        let offset_p = self.offset + self.drift * dt;
        let mut p_oo_p = self.p_oo
            + 2.0 * self.p_od * dt
            + self.p_dd * (dt * dt)
            + PROCESS_STD_DEV * PROCESS_STD_DEV * dt;
        let mut p_od_p = self.p_od + self.p_dd * dt;
        let mut p_dd_p = self.p_dd + DRIFT_PROCESS_STD_DEV * DRIFT_PROCESS_STD_DEV * dt;

        let y = measurement - offset_p;
        if self.count < MIN_SAMPLES {
            self.count += 1;
        } else if y.abs() > ADAPTIVE_CUTOFF * max_error {
            let forget = FORGET_FACTOR * FORGET_FACTOR;
            p_oo_p *= forget;
            p_od_p *= forget;
            p_dd_p *= forget;
        }

        let s = p_oo_p + r;
        let k_o = p_oo_p / s;
        let k_d = p_od_p / s;
        self.offset = offset_p + k_o * y;
        self.drift += k_d * y;
        self.p_oo = p_oo_p - k_o * p_oo_p;
        self.p_od = p_od_p - k_d * p_oo_p;
        self.p_dd = p_dd_p - k_d * p_od_p;

        self.use_drift = self.drift * self.drift
            > DRIFT_SIGNIFICANCE_THRESHOLD * DRIFT_SIGNIFICANCE_THRESHOLD * self.p_dd;
        true
    }

    pub fn count(&self) -> u32 {
        self.count
    }

    /// True once at least one valid burst has seeded the filter (spec §9 initial `client/state` gate).
    pub fn has_sync(&self) -> bool {
        self.count >= 1 && self.p_oo.is_finite()
    }

    /// True once the filter has settled enough to relax burst cadence.
    pub fn is_settled(&self) -> bool {
        self.count >= SETTLE_SAMPLES
    }

    pub fn offset_us(&self) -> f64 {
        self.offset
    }

    pub fn effective_drift(&self) -> f64 {
        if self.use_drift {
            self.drift
        } else {
            0.0
        }
    }

    pub fn last_rtt_us(&self) -> Option<i64> {
        self.last_rtt_us
    }

    /// Convert server clock µs → local client clock µs (spec §9.1.3).
    pub fn compute_client_time(&self, server_time_us: i64) -> Option<i64> {
        if !self.has_sync() {
            return None;
        }
        let d = self.effective_drift();
        let val = (server_time_us as f64 - self.offset + d * self.last_update as f64) / (1.0 + d);
        Some(val.round() as i64)
    }

    /// Convert local client clock µs → server clock µs (spec §9.1.3).
    pub fn compute_server_time(&self, client_time_us: i64) -> Option<i64> {
        if !self.has_sync() {
            return None;
        }
        let dt = (client_time_us - self.last_update) as f64;
        Some(client_time_us + (self.offset + self.effective_drift() * dt).round() as i64)
    }
}

/// Single valid exchange captured inside a burst.
#[derive(Debug, Clone, Copy)]
pub struct TimeSample {
    pub t1: i64,
    pub t2: i64,
    pub t3: i64,
    pub t4: i64,
    pub max_error: i64,
}

/// Outcome of processing a `server/time` reply inside an active burst.
#[derive(Debug, Clone, Copy)]
pub enum BurstStep {
    /// Reply did not match our in-flight probe (or no burst active) — ignore.
    Ignored,
    /// Burst continues; send the next `client/time` probe immediately.
    SendNext,
    /// Burst finished with 8 valid replies; feed the best sample (lowest `max_error > 0`), if any.
    Completed(Option<TimeSample>),
}

/// Drives sequential 8-message `client/time` bursts per spec §9.
#[derive(Debug, Default)]
pub struct BurstTracker {
    active: bool,
    received: usize,
    pending_t1: Option<i64>,
    pending_since: Option<Instant>,
    best: Option<TimeSample>,
}

impl BurstTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Start a new 8-message burst and return `t1` to send as the first `client/time`.
    pub fn start(&mut self, clock: &MonotonicClock) -> i64 {
        let t1 = clock.now_micros();
        self.active = true;
        self.received = 0;
        self.pending_t1 = Some(t1);
        self.pending_since = Some(Instant::now());
        self.best = None;
        t1
    }

    /// Advance the burst after `SendNext`, returning `t1` for the next `client/time`.
    pub fn next_probe(&mut self, clock: &MonotonicClock) -> i64 {
        let t1 = clock.now_micros();
        self.pending_t1 = Some(t1);
        self.pending_since = Some(Instant::now());
        t1
    }

    /// Record an incoming `server/time` reply.
    pub fn on_reply(&mut self, t1: i64, t2: i64, t3: i64, t4: i64) -> BurstStep {
        if !self.active || self.pending_t1 != Some(t1) {
            return BurstStep::Ignored;
        }
        self.pending_t1 = None;
        self.pending_since = None;

        let err = compute_max_error(t1, t2, t3, t4);
        if err > 0 {
            let candidate = TimeSample {
                t1,
                t2,
                t3,
                t4,
                max_error: err,
            };
            if self.best.map(|b| err < b.max_error).unwrap_or(true) {
                self.best = Some(candidate);
            }
        }

        self.received += 1;
        if self.received >= BURST_SIZE {
            self.active = false;
            BurstStep::Completed(self.best.take())
        } else {
            BurstStep::SendNext
        }
    }

    /// Check if the currently in-flight probe timed out; if so, abort the burst.
    pub fn check_timeout(&mut self) -> bool {
        if self.active {
            if let Some(since) = self.pending_since {
                if since.elapsed() >= BURST_REPLY_TIMEOUT {
                    self.abort();
                    return true;
                }
            }
        }
        false
    }

    pub fn abort(&mut self) {
        self.active = false;
        self.received = 0;
        self.pending_t1 = None;
        self.pending_since = None;
        self.best = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_filter_tracks_offset_and_inverts_cleanly() {
        let mut filter = TimeFilter::new();
        let true_offset = 5_000_000i64; // server is 5s ahead of client

        for i in 0..12i64 {
            let t1 = 1_000_000 + i * 1_000_000;
            let t2 = t1 + true_offset + 500;
            let t3 = t2 + 100;
            let t4 = t1 + 1_100; // 1000us RTT -> 500us max_error
            assert!(filter.update_from_exchange(t1, t2, t3, t4));
        }

        assert!(filter.has_sync());
        assert!(filter.is_settled());
        assert!((filter.offset_us() - true_offset as f64).abs() < 20.0);

        let client_t = 20_000_000;
        let server_t = filter.compute_server_time(client_t).unwrap();
        assert!((server_t - (client_t + true_offset)).abs() <= 1);
        let round_trip = filter.compute_client_time(server_t).unwrap();
        assert!((round_trip - client_t).abs() <= 1);
    }

    #[test]
    fn time_filter_rejects_non_positive_error_or_stale_timestamp() {
        let mut filter = TimeFilter::new();
        // max_error == 0 -> discarded
        assert!(!filter.update(100, 0, 1_000_000));
        // Valid first sample
        assert!(filter.update(100, 500, 1_000_000));
        // Non-increasing timestamp -> discarded
        assert!(!filter.update(100, 500, 1_000_000));
        assert!(!filter.update(100, 500, 999_999));
        assert_eq!(filter.count(), 1);
    }

    #[test]
    fn burst_tracker_picks_lowest_positive_max_error() {
        let clock = MonotonicClock::new();
        let mut burst = BurstTracker::new();
        let mut t1 = burst.start(&clock);

        // Simulate 8 replies with varying RTTs; reply #4 has the smallest RTT (200us -> 100us err)
        let rtts = [2000, 1500, 3000, 800, 200, 1200, 900, 1600];
        let mut result = None;
        for (idx, rtt) in rtts.iter().enumerate() {
            let t2 = t1 + 50_000 + rtt / 2;
            let t3 = t2 + 50;
            let t4 = t1 + rtt + 50;
            match burst.on_reply(t1, t2, t3, t4) {
                BurstStep::SendNext => {
                    assert!(idx < BURST_SIZE - 1);
                    t1 = burst.next_probe(&clock);
                }
                BurstStep::Completed(best) => {
                    assert_eq!(idx, BURST_SIZE - 1);
                    result = best;
                }
                BurstStep::Ignored => panic!("unexpected Ignored"),
            }
        }

        let best = result.expect("valid burst should produce best sample");
        assert_eq!(best.max_error, 100);
        assert!(!burst.is_active());
    }
}
