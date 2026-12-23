//! Injectable monotonic clock for deterministic scheduling and timeout proofs.

#[cfg(not(feature = "audio"))]
use std::time::Instant;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// Monotonic millisecond clock used for all delivery deadlines, TTLs, and timeouts.
/// Wall-clock `ts_ms` is never used for expiration math.
pub trait DeliveryClock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// Production monotonic clock anchored to the shared audio/recording monotonic timeline
/// so `FirstAudibleFrame.playback_ns / 1_000_000` and `clock.now_ms()` share one domain.
pub struct SystemDeliveryClock {
    #[cfg(not(feature = "audio"))]
    origin: Instant,
}

impl Default for SystemDeliveryClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemDeliveryClock {
    pub fn new() -> Self {
        Self {
            #[cfg(not(feature = "audio"))]
            origin: Instant::now(),
        }
    }
}

impl DeliveryClock for SystemDeliveryClock {
    fn now_ms(&self) -> u64 {
        #[cfg(feature = "audio")]
        {
            crate::recording::audio::timestamp_ns() / 1_000_000
        }
        #[cfg(not(feature = "audio"))]
        {
            self.origin.elapsed().as_millis() as u64
        }
    }
}

/// Deterministic manual clock for zero-sleep unit & DoFC falsification tests.
#[derive(Default)]
pub struct ManualDeliveryClock {
    now_ms: AtomicU64,
}

impl ManualDeliveryClock {
    pub fn new(initial_ms: u64) -> Arc<Self> {
        Arc::new(Self {
            now_ms: AtomicU64::new(initial_ms),
        })
    }

    pub fn set_ms(&self, ms: u64) {
        self.now_ms.store(ms, Ordering::Release);
    }

    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        self.now_ms.fetch_add(delta_ms, Ordering::AcqRel) + delta_ms
    }
}

impl DeliveryClock for ManualDeliveryClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Acquire)
    }
}
