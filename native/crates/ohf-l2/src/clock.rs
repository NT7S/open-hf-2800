//! Monotonic clock abstraction (`Clock`, `MonoTime`, `WallClock`, `SimClock`) for `ohf-l2`.
//!
//! Production engines use `WallClock` (zero-overhead `Instant::now()`). Deterministic HF channel
//! simulations (`ohf-bench`) inject a shared `SimClock` so multi-minute two-station QSOs execute
//! in milliseconds of CPU time with exact RF air-time, PTT turnaround, and timeout semantics.

use std::ops::{Add, Sub};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Epoch offset (86,400 s = 1 day) added to both `WallClock` and `SimClock` so subtracting
/// lookback intervals (such as `id_interval_sec + 10 s`) right at startup never underflows.
const MONO_EPOCH_OFFSET_SECS: u64 = 86_400;
const MONO_EPOCH_OFFSET_NANOS: u64 = MONO_EPOCH_OFFSET_SECS * 1_000_000_000;

/// Monotonic timestamp produced by a `Clock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonoTime(Duration);

impl MonoTime {
    #[inline]
    pub const fn from_duration(d: Duration) -> Self {
        Self(d)
    }

    #[inline]
    pub fn from_secs_f64(secs: f64) -> Self {
        let clamped = if secs.is_finite() && secs > 0.0 {
            secs
        } else {
            0.0
        };
        Self(Duration::from_secs_f64(clamped))
    }

    #[inline]
    pub const fn as_duration(self) -> Duration {
        self.0
    }

    #[inline]
    pub fn as_secs_f64(self) -> f64 {
        self.0.as_secs_f64()
    }

    #[inline]
    pub fn saturating_duration_since(self, earlier: MonoTime) -> Duration {
        self.0.saturating_sub(earlier.0)
    }

    #[inline]
    pub fn duration_since(self, earlier: MonoTime) -> Duration {
        self.0.saturating_sub(earlier.0)
    }

    #[inline]
    pub fn checked_sub(self, rhs: Duration) -> Option<MonoTime> {
        self.0.checked_sub(rhs).map(MonoTime)
    }
}

impl Add<Duration> for MonoTime {
    type Output = MonoTime;

    #[inline]
    fn add(self, rhs: Duration) -> MonoTime {
        MonoTime(self.0.saturating_add(rhs))
    }
}

impl Sub<Duration> for MonoTime {
    type Output = MonoTime;

    #[inline]
    fn sub(self, rhs: Duration) -> MonoTime {
        MonoTime(self.0.saturating_sub(rhs))
    }
}

/// Monotonic time source consumed by `OpenHFLinkEngine`.
pub trait Clock: Send + Sync {
    fn now(&self) -> MonoTime;

    /// Sleep for `dur` (real wall-clock sleep by default; `SimClock` advances virtual time).
    fn sleep(&self, dur: Duration) {
        if !dur.is_zero() {
            std::thread::sleep(dur);
        }
    }
}

/// Production monotonic wall clock backed by `std::time::Instant`.
#[derive(Debug)]
pub struct WallClock {
    origin: Instant,
}

impl Default for WallClock {
    fn default() -> Self {
        Self::new()
    }
}

impl WallClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Clock for WallClock {
    #[inline]
    fn now(&self) -> MonoTime {
        MonoTime(self.origin.elapsed() + Duration::from_secs(MONO_EPOCH_OFFSET_SECS))
    }
}

/// Deterministic virtual RF clock for fast in-process two-station simulation.
#[derive(Debug)]
pub struct SimClock {
    nanos: AtomicU64,
}

impl Default for SimClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SimClock {
    pub fn new() -> Self {
        Self {
            nanos: AtomicU64::new(MONO_EPOCH_OFFSET_NANOS),
        }
    }

    /// Advance the virtual clock by `dt`.
    pub fn advance(&self, dt: Duration) {
        let add_ns = dt.as_nanos().min(u64::MAX as u128) as u64;
        self.nanos.fetch_add(add_ns, Ordering::SeqCst);
    }

    /// Advance the virtual clock by `secs` seconds (ignoring non-positive/NaN values).
    pub fn advance_secs_f64(&self, secs: f64) {
        if secs.is_finite() && secs > 0.0 {
            self.advance(Duration::from_secs_f64(secs));
        }
    }

    /// Advance the virtual clock forward to at least `target` (never moves backward).
    pub fn advance_to(&self, target: MonoTime) {
        let target_ns = target.as_duration().as_nanos().min(u64::MAX as u128) as u64;
        self.nanos.fetch_max(target_ns, Ordering::SeqCst);
    }

    /// Elapsed simulated RF time in seconds since `SimClock::new()` (`0.0` at start).
    pub fn elapsed_sec(&self) -> f64 {
        let cur = self.nanos.load(Ordering::SeqCst);
        cur.saturating_sub(MONO_EPOCH_OFFSET_NANOS) as f64 / 1e9
    }
}

impl Clock for SimClock {
    #[inline]
    fn now(&self) -> MonoTime {
        MonoTime(Duration::from_nanos(self.nanos.load(Ordering::SeqCst)))
    }

    #[inline]
    fn sleep(&self, dur: Duration) {
        self.advance(dur);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sim_clock_advances_monotonically_without_underflow() {
        let c = SimClock::new();
        assert_eq!(c.elapsed_sec(), 0.0);
        let t0 = c.now();
        let past = t0 - Duration::from_secs(600);
        assert_eq!(t0.saturating_duration_since(past), Duration::from_secs(600));

        c.advance_secs_f64(12.5);
        assert!((c.elapsed_sec() - 12.5).abs() < 1e-6);
        let t1 = c.now();
        c.advance_to(t0); // must not move backward
        assert_eq!(c.now(), t1);
        c.advance_to(t1 + Duration::from_secs(3));
        assert!((c.elapsed_sec() - 15.5).abs() < 1e-6);
    }
}
