//! `CancelToken` — the cooperative cancellation signal shared across a run's `SkillContext` and
//! `RunOrchestrator`. Same fundamental mechanism as Phase 10's bare `Arc<AtomicBool>` (checked at
//! every lifecycle boundary — before `validate`, before `execute`, before advancing to the next
//! step), just carrying a *reason* through to the journal and events instead of a bare bool. See
//! `docs/skill-runtime-reliability.md` §7.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
    reason: Arc<Mutex<Option<String>>>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self { flag: Arc::new(AtomicBool::new(false)), reason: Arc::new(Mutex::new(None)) }
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Idempotent — the *first* reason to cancel wins (a run-deadline cancellation racing a user's
    /// explicit `skill_cancel` should not overwrite whichever fired first).
    pub fn cancel(&self, reason: impl Into<String>) {
        self.flag.store(true, Ordering::SeqCst);
        let mut guard = self.reason.lock().unwrap();
        if guard.is_none() {
            *guard = Some(reason.into());
        }
    }

    pub fn reason(&self) -> Option<String> {
        self.reason.lock().unwrap().clone()
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_uncancelled_with_no_reason() {
        let t = CancelToken::new();
        assert!(!t.is_cancelled());
        assert_eq!(t.reason(), None);
    }

    #[test]
    fn cancel_sets_the_flag_and_reason() {
        let t = CancelToken::new();
        t.cancel("user requested cancellation");
        assert!(t.is_cancelled());
        assert_eq!(t.reason().as_deref(), Some("user requested cancellation"));
    }

    #[test]
    fn the_first_reason_wins() {
        let t = CancelToken::new();
        t.cancel("first");
        t.cancel("second");
        assert_eq!(t.reason().as_deref(), Some("first"));
    }

    #[test]
    fn clones_share_the_same_underlying_state() {
        let t = CancelToken::new();
        let clone = t.clone();
        clone.cancel("from clone");
        assert!(t.is_cancelled());
        assert_eq!(t.reason().as_deref(), Some("from clone"));
    }
}
