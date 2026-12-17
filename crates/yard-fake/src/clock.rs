//! The fake's clock. Every deadline and every wait in the fake is on it: idle pausing,
//! `release_after`, `ttl`, a start's latency, how long events are kept, the gateway's hold and a
//! poll's `wait`. A test moves it forward instead of waiting.

use std::sync::{Arc, Mutex};

use jiff::{SignedDuration, Timestamp};
use yard_types::Time;

#[derive(Clone)]
pub struct Clock {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    /// `None`: the system's time. `Some`: stopped at this time, until moved.
    stopped_at: Option<Timestamp>,
    offset: SignedDuration,
}

impl Clock {
    /// The system's time, moved forward by every `advance`: time passes as it does, and a test
    /// can jump.
    pub fn system() -> Self {
        Self { inner: Arc::new(Mutex::new(Inner { stopped_at: None, offset: SignedDuration::ZERO })) }
    }

    /// Stopped at `at`: nothing happens until a test moves it.
    pub fn stopped(at: Timestamp) -> Self {
        Self { inner: Arc::new(Mutex::new(Inner { stopped_at: Some(at), offset: SignedDuration::ZERO })) }
    }

    pub fn now(&self) -> Time {
        let i = self.inner.lock().unwrap();
        Time(i.stopped_at.unwrap_or_else(Timestamp::now) + i.offset)
    }

    pub fn advance(&self, by: std::time::Duration) {
        let mut i = self.inner.lock().unwrap();
        i.offset += SignedDuration::try_from(by).unwrap_or(SignedDuration::MAX);
    }

    pub fn is_stopped(&self) -> bool {
        self.inner.lock().unwrap().stopped_at.is_some()
    }

    /// How long to sleep, in real time, before the clock reads `at`; `None` if it's stopped (only
    /// an `advance` gets it there).
    pub fn real_time_until(&self, at: Time) -> Option<std::time::Duration> {
        if self.is_stopped() {
            return None;
        }
        let d = at.0.duration_since(self.now().0);
        Some(if d.is_negative() { std::time::Duration::ZERO } else { d.unsigned_abs() })
    }
}

/// `t` plus `secs` seconds (which may be fractional).
pub fn plus(t: Time, d: std::time::Duration) -> Time {
    Time(t.0 + SignedDuration::try_from(d).unwrap_or(SignedDuration::MAX))
}
