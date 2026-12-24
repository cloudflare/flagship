//! Deterministic clock and async timer abstractions for timeouts, polling,
//! and backoff scheduling.
//!
//! [`SystemClock`] uses [`tokio::time::Instant`] so that `tokio::time::pause`
//! (or `#[tokio::test(start_paused = true)]`) advances both [`Clock::now`] and
//! [`sleep`] / [`timeout`] in lockstep. [`ManualClock`] additionally supports
//! explicit monotonic and wall-clock control in synchronous or wall-clock tests.

use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::time::Instant;
use tokio::time::error::Elapsed;

/// Monotonic and wall-clock time source used across the SDK so time can be
/// controlled deterministically in tests.
pub trait Clock: Send + Sync + fmt::Debug {
    /// Returns the current monotonic timestamp.
    fn now(&self) -> Instant;

    /// Returns the current wall-clock [`SystemTime`] (used for HTTP `Retry-After`
    /// IMF-fixdate parsing and wall-clock TTL calculations).
    fn system_time(&self) -> SystemTime;

    /// Returns the current wall-clock time as whole seconds since [`UNIX_EPOCH`]
    /// (saturating at `0` if the clock precedes the Unix epoch).
    fn unix_epoch_secs(&self) -> u64 {
        self.system_time()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }
}

/// Production [`Clock`] backed by [`tokio::time::Instant`] and [`SystemTime::now`].
///
/// Inside a Tokio runtime with paused time (`tokio::time::pause()` /
/// `#[tokio::test(start_paused = true)]`), [`SystemClock::now`] advances in
/// lockstep with [`sleep`] and [`timeout`]. Outside a Tokio runtime, Tokio falls
/// back to the OS monotonic clock without panicking.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl SystemClock {
    /// Returns a shared `Arc<dyn Clock>` backed by [`SystemClock`].
    #[must_use]
    pub fn shared() -> Arc<dyn Clock> {
        Arc::new(Self)
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        // Sole permitted monotonic clock entrypoint in the workspace; all other
        // call sites must accept a `&dyn Clock` so time stays deterministic in tests.
        #[allow(clippy::disallowed_methods)]
        Instant::now()
    }

    fn system_time(&self) -> SystemTime {
        // Sole permitted wall-clock entrypoint in the workspace; all other call
        // sites must go through `&dyn Clock` so time stays deterministic in tests.
        #[allow(clippy::disallowed_methods)]
        SystemTime::now()
    }
}

/// Unified virtual [`Clock`] backed by Tokio's monotonic clock and a fixed
/// wall-clock origin.
///
/// Inside a paused Tokio runtime (such as
/// `tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true)`
/// or `#[tokio::test(start_paused = true)]`), calling `tokio::time::advance(delta)`
/// advances [`Clock::now`], [`Clock::system_time`], and every [`sleep`],
/// [`sleep_until`], and [`timeout`] future in lockstep with zero OS clock drift.
///
/// **Important:** `TokioVirtualClock` captures `tokio::time::Instant::now()` as
/// its monotonic origin at construction time, so it **must** be constructed
/// inside the paused Tokio runtime where it is used.
#[cfg(test)]
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct TokioVirtualClock {
    mono_origin: Instant,
    wall_origin: SystemTime,
}

#[cfg(test)]
impl Default for TokioVirtualClock {
    fn default() -> Self {
        Self::at_epoch(0)
    }
}

#[cfg(test)]
impl TokioVirtualClock {
    /// Creates a new [`TokioVirtualClock`] anchoring the current Tokio monotonic
    /// instant (`tokio::time::Instant::now()`) to `wall`.
    ///
    /// Must be called inside the paused Tokio runtime where this clock will be used.
    #[must_use]
    pub fn new(wall: SystemTime) -> Self {
        #[allow(clippy::disallowed_methods)]
        let mono_origin = Instant::now();
        Self {
            mono_origin,
            wall_origin: wall,
        }
    }

    /// Creates a new [`TokioVirtualClock`] whose wall clock starts at `secs`
    /// seconds after [`UNIX_EPOCH`], saturating without panicking if `secs`
    /// exceeds the platform's representable [`SystemTime`] range.
    ///
    /// Must be called inside the paused Tokio runtime where this clock will be used.
    #[must_use]
    pub fn at_epoch(secs: u64) -> Self {
        Self::new(saturating_add_system_time(
            UNIX_EPOCH,
            Duration::from_secs(secs),
        ))
    }

    /// Wraps this [`TokioVirtualClock`] into a shared `Arc<dyn Clock>`.
    #[must_use]
    pub fn shared(self) -> Arc<dyn Clock> {
        Arc::new(self)
    }
}

#[cfg(test)]
impl Clock for TokioVirtualClock {
    fn now(&self) -> Instant {
        #[allow(clippy::disallowed_methods)]
        Instant::now()
    }

    fn system_time(&self) -> SystemTime {
        #[allow(clippy::disallowed_methods)]
        let elapsed = Instant::now().saturating_duration_since(self.mono_origin);
        saturating_add_system_time(self.wall_origin, elapsed)
    }
}

#[derive(Debug, Clone, Copy)]
struct ManualClockState {
    monotonic: Instant,
    wall: SystemTime,
}

/// Deterministic manually-stepped [`Clock`] for unit and integration tests.
///
/// Advances both monotonic ([`Clock::now`]) and wall-clock ([`Clock::system_time`])
/// timestamps explicitly without performing real sleeps.
///
/// Note that [`ManualClock`] tracks [`Clock::now`] and [`Clock::system_time`]
/// only; async [`sleep`], [`sleep_until`], and [`timeout`] follow Tokio's timer
/// wheel (use `tokio::time::pause()` / `#[tokio::test(start_paused = true)]`
/// with [`SystemClock`] when testing async timer advancement).
pub struct ManualClock {
    state: Mutex<ManualClockState>,
}

impl fmt::Debug for ManualClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = *self.state.lock().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("ManualClock")
            .field("monotonic", &state.monotonic)
            .field("wall", &state.wall)
            .finish()
    }
}

impl Default for ManualClock {
    fn default() -> Self {
        Self::at_epoch(0)
    }
}

impl ManualClock {
    /// Creates a new [`ManualClock`] anchored at the current monotonic instant
    /// and the specified `wall` [`SystemTime`].
    #[must_use]
    pub fn new(wall: SystemTime) -> Self {
        #[allow(clippy::disallowed_methods)]
        let monotonic = Instant::now();
        Self {
            state: Mutex::new(ManualClockState { monotonic, wall }),
        }
    }

    /// Creates a new [`ManualClock`] whose wall clock starts at `secs` seconds
    /// after [`UNIX_EPOCH`], saturating without panicking if `secs` exceeds the
    /// platform's representable [`SystemTime`] range.
    #[must_use]
    pub fn at_epoch(secs: u64) -> Self {
        Self::new(saturating_add_system_time(
            UNIX_EPOCH,
            Duration::from_secs(secs),
        ))
    }

    /// Advances both the monotonic and wall-clock timestamps by `delta`,
    /// clamping both clocks by the same maximum representable delta without
    /// panicking if either clock would overflow.
    pub fn advance(&self, delta: Duration) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let (Some(next_monotonic), Some(next_wall)) = (
            guard.monotonic.checked_add(delta),
            guard.wall.checked_add(delta),
        ) {
            guard.monotonic = next_monotonic;
            guard.wall = next_wall;
            return;
        }
        let clamped = max_representable_delta(guard.monotonic, guard.wall, delta);
        if let Some(next_monotonic) = guard.monotonic.checked_add(clamped) {
            guard.monotonic = next_monotonic;
        }
        if let Some(next_wall) = guard.wall.checked_add(clamped) {
            guard.wall = next_wall;
        }
    }

    /// Sets the wall-clock [`SystemTime`] without modifying the monotonic clock.
    pub fn set_system_time(&self, wall: SystemTime) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.wall = wall;
    }

    /// Wraps this [`ManualClock`] into a shared `Arc<dyn Clock>`.
    #[must_use]
    pub fn shared(self) -> Arc<dyn Clock> {
        Arc::new(self)
    }
}

fn saturating_add_system_time(base: SystemTime, delta: Duration) -> SystemTime {
    if let Some(t) = base.checked_add(delta) {
        return t;
    }
    let mut lo = 0_u64;
    let mut hi = delta.as_secs();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if base.checked_add(Duration::from_secs(mid)).is_some() {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let at_secs = base.checked_add(Duration::from_secs(lo)).unwrap_or(base);
    if lo == delta.as_secs()
        && let Some(exact) =
            at_secs.checked_add(Duration::from_nanos(u64::from(delta.subsec_nanos())))
    {
        return exact;
    }
    at_secs
}

fn max_representable_delta(monotonic: Instant, wall: SystemTime, delta: Duration) -> Duration {
    let fits = |d: Duration| monotonic.checked_add(d).is_some() && wall.checked_add(d).is_some();
    if fits(delta) {
        return delta;
    }
    let mut lo = 0_u64;
    let mut hi = delta.as_secs();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits(Duration::from_secs(mid)) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let candidate = if lo == delta.as_secs() {
        Duration::new(lo, delta.subsec_nanos())
    } else {
        Duration::from_secs(lo)
    };
    if fits(candidate) {
        candidate
    } else {
        Duration::from_secs(lo)
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .monotonic
    }

    fn system_time(&self) -> SystemTime {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .wall
    }
}

/// Sleeps asynchronously for `duration` using the Tokio timer wheel.
pub async fn sleep(duration: Duration) {
    #[allow(clippy::disallowed_methods)]
    tokio::time::sleep(duration).await;
}

/// Sleeps asynchronously until `deadline` using the Tokio timer wheel.
pub async fn sleep_until(deadline: Instant) {
    #[allow(clippy::disallowed_methods)]
    tokio::time::sleep_until(deadline).await;
}

/// Awaits `future` with a maximum `duration` timeout using the Tokio timer wheel.
///
/// # Errors
///
/// Returns [`Elapsed`] if `duration` elapses before `future` completes.
pub async fn timeout<F>(duration: Duration, future: F) -> Result<F::Output, Elapsed>
where
    F: Future,
{
    #[allow(clippy::disallowed_methods)]
    tokio::time::timeout(duration, future).await
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::{Clock, ManualClock, SystemClock, TokioVirtualClock, sleep, sleep_until, timeout};

    #[tokio::test]
    async fn system_clock_and_timer_helpers_work() {
        let clock = SystemClock::shared();
        let t0 = clock.now();
        sleep(Duration::ZERO).await;
        sleep_until(t0).await;
        let t1 = clock.now();
        assert!(t1 >= t0);
        assert!(clock.unix_epoch_secs() > 0);
    }

    #[tokio::test]
    async fn timeout_helper_succeeds_and_expires() {
        let ok = timeout(Duration::from_secs(5), async { 7_u32 }).await;
        assert_eq!(ok, Ok(7));

        let err = timeout(Duration::ZERO, std::future::pending::<()>()).await;
        assert!(err.is_err());
    }

    #[test]
    fn system_clock_works_outside_tokio_runtime() {
        let clock = SystemClock;
        let t0 = clock.now();
        let t1 = clock.now();
        assert!(t1 >= t0);
        assert!(clock.unix_epoch_secs() > 0);
    }

    #[test]
    fn manual_clock_advances_monotonic_and_wall_time() {
        let clock = ManualClock::at_epoch(1_700_000_000);
        let t0 = clock.now();
        assert_eq!(clock.unix_epoch_secs(), 1_700_000_000);

        clock.advance(Duration::from_secs(42));
        assert_eq!(
            clock.now().saturating_duration_since(t0),
            Duration::from_secs(42)
        );
        assert_eq!(clock.unix_epoch_secs(), 1_700_000_042);

        clock.set_system_time(UNIX_EPOCH + Duration::from_secs(1_800_000_000));
        assert_eq!(clock.unix_epoch_secs(), 1_800_000_000);
    }

    #[test]
    fn manual_clock_at_epoch_and_advance_saturate_without_panicking() {
        let max_clock = ManualClock::at_epoch(u64::MAX);
        assert!(max_clock.unix_epoch_secs() > 0);

        let clock = ManualClock::at_epoch(1_700_000_000);
        let t0 = clock.now();
        let w0 = clock.system_time();
        clock.advance(Duration::MAX);
        let mono_advanced = clock.now().saturating_duration_since(t0);
        let wall_advanced = clock
            .system_time()
            .duration_since(w0)
            .unwrap_or(Duration::ZERO);
        assert!(mono_advanced > Duration::ZERO);
        assert_eq!(
            mono_advanced, wall_advanced,
            "monotonic and wall clocks must advance in lockstep even on saturation"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn tokio_virtual_clock_advances_monotonic_wall_and_timers_in_lockstep() {
        let clock = TokioVirtualClock::at_epoch(1_700_000_000).shared();
        let t0 = clock.now();
        assert_eq!(clock.unix_epoch_secs(), 1_700_000_000);

        tokio::time::advance(Duration::from_secs(65)).await;
        assert_eq!(
            clock.now().saturating_duration_since(t0),
            Duration::from_secs(65)
        );
        assert_eq!(clock.unix_epoch_secs(), 1_700_000_065);

        sleep(Duration::from_secs(10)).await;
        assert_eq!(
            clock.now().saturating_duration_since(t0),
            Duration::from_secs(75)
        );
        assert_eq!(clock.unix_epoch_secs(), 1_700_000_075);

        sleep_until(t0 + Duration::from_secs(100)).await;
        assert_eq!(
            clock.now().saturating_duration_since(t0),
            Duration::from_secs(100)
        );
        assert_eq!(clock.unix_epoch_secs(), 1_700_000_100);

        let expired = timeout(Duration::from_secs(5), std::future::pending::<()>()).await;
        assert!(expired.is_err());
        assert_eq!(clock.unix_epoch_secs(), 1_700_000_105);
    }

    #[test]
    fn tokio_virtual_clock_at_epoch_saturates_without_panicking() {
        let max_clock = TokioVirtualClock::at_epoch(u64::MAX);
        assert!(max_clock.unix_epoch_secs() > 0);
        let default_clock = TokioVirtualClock::default();
        assert_eq!(
            default_clock
                .system_time()
                .duration_since(UNIX_EPOCH)
                .unwrap_or(Duration::ZERO)
                .as_secs(),
            0
        );
    }
}
