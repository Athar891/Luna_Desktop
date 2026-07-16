//! The time source `RunOrchestrator` reads elapsed time through. Not yet used to bound anything
//! (per-step/per-run deadlines land in 11E) — introduced now so the port shape is fixed before
//! anything depends on it, per `docs/skill-runtime-reliability.md` §2's port list.

use std::time::Instant;

pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

/// The real clock — wall-clock `Instant::now()`.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_clock_advances() {
        let clock = SystemClock;
        let a = clock.now();
        let b = clock.now();
        assert!(b >= a);
    }
}
