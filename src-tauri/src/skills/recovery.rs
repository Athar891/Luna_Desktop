//! Recovery mechanism — the trait a `Skill` may implement to say what should happen after one of
//! its classified failures. The engine (`runtime::orchestrator`) always consults this. See
//! `docs/skill-runtime-reliability.md` §5.
//!
//! `RecoveryDecision` is Phase 11's escalation ladder, replacing Phase 10's 4-variant
//! `RecoveryAction` (kept in spirit, not name — `RecoveryStrategy`'s trait shape is unchanged).
//! `DefaultRecoveryStrategy` deliberately preserves Phase 10's exact policy as its floor for every
//! `SkillError` variant that existed before this phase (`Superseded` → `ReResolveTarget`,
//! `TargetAmbiguous`/`TargetNotFound` → `AskUser`, everything else → `Abort`) — no shipped skill's
//! observed behavior changes. The new variants this phase added to `SkillError` get sensible new
//! mappings; `Retry`/`AlternativeSkill`/`Replan`/`Rollback` are fully implemented in the
//! orchestrator (§5 of the design doc) so a *custom* per-skill `RecoveryStrategy` can use them
//! today, even though the shipped default doesn't emit them yet.

use std::time::Duration;

use super::result::SkillError;

/// Bounded exponential backoff for `RecoveryDecision::Retry`. `jitter` is a fraction (0.0–1.0) of
/// the computed delay to randomize by, deterministic in `delay_for` only in that it never exceeds
/// `base * factor^attempt * (1 + jitter)` — kept simple (no external RNG dependency) via a cheap
/// splitmix-style hash of the attempt number, good enough to avoid thundering-herd retries without
/// pulling in a new crate for it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Backoff {
    pub base: Duration,
    pub factor: f64,
    pub jitter: f64,
}

impl Backoff {
    /// No delay at all — the right choice for unit tests, where real sleeping would only slow
    /// the suite without proving anything `FakeClock`-driven tests (11E) don't already cover.
    pub const fn none() -> Self {
        Self { base: Duration::ZERO, factor: 1.0, jitter: 0.0 }
    }

    pub const fn exponential(base: Duration, factor: f64) -> Self {
        Self { base, factor, jitter: 0.1 }
    }

    pub fn delay_for(&self, attempt: u32) -> Duration {
        if self.base.is_zero() {
            return Duration::ZERO;
        }
        let scaled = self.base.as_secs_f64() * self.factor.powi(attempt as i32);
        // Cheap, dependency-free pseudo-randomization for jitter — not cryptographic, not even
        // statistically great, just enough spread that many identical retries don't all wake at
        // exactly the same instant.
        let h = (attempt as u64).wrapping_mul(0x9E3779B97F4A7C15);
        let unit = (h >> 40) as f64 / (1u64 << 24) as f64; // ~[0, 1)
        let jittered = scaled * (1.0 + self.jitter * unit);
        Duration::from_secs_f64(jittered.max(0.0))
    }
}

/// What the engine should do after a step fails with a classified `SkillError`. See
/// `docs/skill-runtime-reliability.md` §5.1 for the full per-decision contract (when used, max
/// attempts, escalation, logging).
#[derive(Debug, Clone)]
pub enum RecoveryDecision {
    /// Re-run the step, up to `max_attempts` times, waiting `backoff.delay_for(attempt)` between
    /// tries.
    Retry { max_attempts: u32, backoff: Backoff },
    /// Re-run the step once, having re-resolved its target first — for currency-loss-style
    /// failures where the world moved out from under the step. Distinct from `Retry` in *why* it's
    /// safe to retry (the target is known-stale, not just "something went wrong"), even though the
    /// orchestrator's mechanical handling (one bounded extra attempt) is the same.
    ReResolveTarget,
    /// Retry using a named fallback skill instead of the one that failed — set by a skill/
    /// capability's own `RecoveryStrategy` (the generic default never has enough information to
    /// name one itself).
    AlternativeSkill { skill: String },
    /// Re-invoke the planner with the failure as context. Conservatively gated at the orchestrator
    /// level (non-destructive remaining steps + explicit user confirmation) — see 11H.
    Replan,
    /// Best-effort undo via the failed run's recorded `SkillOutcome.effects`.
    Rollback,
    /// Pause the run for a real human decision — the run enters `awaiting_user` and stays there
    /// until `skill_resume` is called. Never a synonym for `Abort` (Phase 10's gap).
    AskUser,
    /// Stop cleanly: mark the run failed, no panic, no orphaned state. Distinguished from `Abort`
    /// only for logging/intent (`GracefulFail` = "recovery determined no further action is safe";
    /// `Abort` = "no strategy applies") — both are handled identically by the orchestrator.
    GracefulFail,
    /// Terminal — no further recovery attempted.
    Abort,
}

/// Minimal context a `RecoveryStrategy` needs to decide — kept narrow (no full engine/db access)
/// so recovery decisions stay pure and independently testable.
#[derive(Debug, Clone, Copy)]
pub struct StepContext {
    /// How many times this step has already been attempted in the current run (0 on first try).
    pub attempt: u32,
}

pub trait RecoveryStrategy: Send + Sync {
    fn on_failure(&self, err: &SkillError, step_ctx: &StepContext) -> RecoveryDecision;
}

/// The engine's built-in fallback whenever a skill has no `recovery()` of its own. Every
/// pre-Phase-11 `SkillError` variant keeps its exact Phase 10 mapping (`docs/skill-engine.md` §8);
/// the variants Phase 11 added get new, sensible mappings that no existing test or skill depended
/// on before now.
pub struct DefaultRecoveryStrategy;

impl RecoveryStrategy for DefaultRecoveryStrategy {
    fn on_failure(&self, err: &SkillError, step_ctx: &StepContext) -> RecoveryDecision {
        match err {
            // --- Unchanged from Phase 10 ---
            SkillError::TargetAmbiguous { .. } | SkillError::TargetNotFound { .. } => RecoveryDecision::AskUser,
            SkillError::Superseded(_) if step_ctx.attempt == 0 => RecoveryDecision::ReResolveTarget,

            // --- New in Phase 11: sensible defaults for the extended taxonomy ---
            // A permission actively pulled mid-run — nothing safe to retry, and asking won't
            // re-grant it (the user must do that through the Privacy dashboard, not this prompt).
            SkillError::PermissionRevoked { .. } => RecoveryDecision::GracefulFail,
            // The app the step needed may simply have been reopened by the time a human looks.
            SkillError::AppClosed { .. } | SkillError::WindowUnexpected { .. } => RecoveryDecision::AskUser,
            // Confirmed gone — the same "let a human decide" treatment as an ambiguous/missing
            // target, since blind retry against a target we've *confirmed* disappeared wastes a
            // step rather than fixing anything.
            SkillError::TargetDisappeared { .. } => RecoveryDecision::AskUser,
            // Structurally broken output isn't something a retry fixes.
            SkillError::SkillOutputInvalid { .. } => RecoveryDecision::Abort,
            SkillError::ObservationMismatch { .. } => RecoveryDecision::AskUser,
            // Always a planner/engine bug — not something retrying the same step resolves.
            SkillError::PlannerInvalidSkill { .. } => RecoveryDecision::Abort,

            // --- Everything else: unchanged Phase 10 catch-all ---
            _ => RecoveryDecision::Abort,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first_attempt() -> StepContext {
        StepContext { attempt: 0 }
    }

    #[test]
    fn ambiguous_target_asks_the_user() {
        let err = SkillError::TargetAmbiguous { best_confidence: 0.5, second_confidence: 0.48 };
        assert!(matches!(DefaultRecoveryStrategy.on_failure(&err, &first_attempt()), RecoveryDecision::AskUser));
    }

    #[test]
    fn target_not_found_asks_the_user() {
        let err = SkillError::TargetNotFound { best_confidence: Some(0.2) };
        assert!(matches!(DefaultRecoveryStrategy.on_failure(&err, &first_attempt()), RecoveryDecision::AskUser));
    }

    #[test]
    fn superseded_re_resolves_on_first_attempt() {
        let err = SkillError::Superseded("screen changed".into());
        assert!(matches!(DefaultRecoveryStrategy.on_failure(&err, &first_attempt()), RecoveryDecision::ReResolveTarget));
    }

    #[test]
    fn superseded_aborts_after_a_retry_already_happened() {
        let err = SkillError::Superseded("screen changed".into());
        assert!(matches!(DefaultRecoveryStrategy.on_failure(&err, &StepContext { attempt: 1 }), RecoveryDecision::Abort));
    }

    #[test]
    fn everything_else_aborts_by_default() {
        let err = SkillError::ExecutionFailed("boom".into());
        assert!(matches!(DefaultRecoveryStrategy.on_failure(&err, &first_attempt()), RecoveryDecision::Abort));
    }

    #[test]
    fn permission_revoked_gracefully_fails() {
        let err = SkillError::PermissionRevoked { category: "computer_control".into(), scope: "screen".into() };
        assert!(matches!(DefaultRecoveryStrategy.on_failure(&err, &first_attempt()), RecoveryDecision::GracefulFail));
    }

    #[test]
    fn app_closed_asks_the_user() {
        let err = SkillError::AppClosed { app: "Notes".into() };
        assert!(matches!(DefaultRecoveryStrategy.on_failure(&err, &first_attempt()), RecoveryDecision::AskUser));
    }

    #[test]
    fn skill_output_invalid_aborts() {
        let err = SkillError::SkillOutputInvalid { reason: "empty summary".into() };
        assert!(matches!(DefaultRecoveryStrategy.on_failure(&err, &first_attempt()), RecoveryDecision::Abort));
    }

    #[test]
    fn planner_invalid_skill_aborts() {
        let err = SkillError::PlannerInvalidSkill { name: "does_not_exist".into() };
        assert!(matches!(DefaultRecoveryStrategy.on_failure(&err, &first_attempt()), RecoveryDecision::Abort));
    }

    #[test]
    fn backoff_none_has_zero_delay_at_any_attempt() {
        let b = Backoff::none();
        assert_eq!(b.delay_for(0), Duration::ZERO);
        assert_eq!(b.delay_for(5), Duration::ZERO);
    }

    #[test]
    fn exponential_backoff_grows_with_attempt() {
        let b = Backoff::exponential(Duration::from_millis(100), 2.0);
        assert!(b.delay_for(2) > b.delay_for(1));
        assert!(b.delay_for(1) > b.delay_for(0));
    }
}
