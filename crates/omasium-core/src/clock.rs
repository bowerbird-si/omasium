//! Injectable monotonic and wall clock abstraction for deterministic headless
//! testing of RAM lifecycle timers, grace periods, and ULID generation.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Clock source consumed by [`crate::BrowserState`].
pub trait Clock: Send + Sync + std::fmt::Debug {
    /// Monotonic elapsed duration since an arbitrary start epoch.
    fn now_monotonic(&self) -> Duration;

    /// Wall-clock Unix timestamp in milliseconds (used for ULIDs and labels).
    fn now_wall_ms(&self) -> u64;
}

impl<C: Clock + ?Sized> Clock for Arc<C> {
    fn now_monotonic(&self) -> Duration {
        (**self).now_monotonic()
    }

    fn now_wall_ms(&self) -> u64 {
        (**self).now_wall_ms()
    }
}

/// Deterministic simulated clock controllable from headless unit tests.
#[derive(Debug)]
pub struct FakeClock {
    monotonic_ms: AtomicU64,
    wall_ms: AtomicU64,
}

impl FakeClock {
    /// Default wall epoch: `2026-12-17T00:00:00Z` in milliseconds.
    pub const DEFAULT_WALL_MS: u64 = 1_797_465_600_000;

    /// Construct a fake clock starting at `monotonic = 0` and `wall_ms`.
    #[must_use]
    pub const fn new(initial_wall_ms: u64) -> Self {
        Self {
            monotonic_ms: AtomicU64::new(0),
            wall_ms: AtomicU64::new(initial_wall_ms),
        }
    }

    /// Advance both the monotonic clock and wall clock by `delta`.
    pub fn advance(&self, delta: Duration) {
        let ms = u64::try_from(delta.as_millis()).unwrap_or(u64::MAX);
        self.monotonic_ms.fetch_add(ms, Ordering::SeqCst);
        self.wall_ms.fetch_add(ms, Ordering::SeqCst);
    }

    /// Advance only the monotonic clock (useful for testing wall-clock skew).
    pub fn advance_monotonic(&self, delta: Duration) {
        let ms = u64::try_from(delta.as_millis()).unwrap_or(u64::MAX);
        self.monotonic_ms.fetch_add(ms, Ordering::SeqCst);
    }

    /// Set the wall-clock Unix milliseconds directly.
    pub fn set_wall_ms(&self, wall_ms: u64) {
        self.wall_ms.store(wall_ms, Ordering::SeqCst);
    }

    /// Current monotonic time in milliseconds.
    #[must_use]
    pub fn monotonic_ms(&self) -> u64 {
        self.monotonic_ms.load(Ordering::SeqCst)
    }

    /// Current wall time in milliseconds.
    #[must_use]
    pub fn wall_ms(&self) -> u64 {
        self.wall_ms.load(Ordering::SeqCst)
    }
}

impl Default for FakeClock {
    fn default() -> Self {
        Self::new(Self::DEFAULT_WALL_MS)
    }
}

impl Clock for FakeClock {
    fn now_monotonic(&self) -> Duration {
        Duration::from_millis(self.monotonic_ms.load(Ordering::SeqCst))
    }

    fn now_wall_ms(&self) -> u64 {
        self.wall_ms.load(Ordering::SeqCst)
    }
}

/// Real wall + monotonic clock for non-test desktop builds.
#[derive(Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    #[must_use]
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_monotonic(&self) -> Duration {
        self.origin.elapsed()
    }

    fn now_wall_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }
}
