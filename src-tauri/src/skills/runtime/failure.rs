//! A generalized, pluggable failure-detection framework — adding a new failure type is "add a
//! `SkillError` variant + write one `FailureDetector` impl + register it," never a new `if` branch
//! in the execution loop. See `docs/skill-runtime-reliability.md` §4.
//!
//! `DetectionCtx` is deliberately plain data (no live `WorldModel` reference) — the caller
//! (`LiveStepRunner`, which already only reads the world through `ctx.world` per Phase 10/11.5's
//! rule) gathers whatever facts it can before/after a step and hands them to the detector set as a
//! snapshot. This keeps every `FailureDetector` a pure function of its inputs, so it's testable with
//! synthesized data and no Tauri runtime at all — the same testability goal the rest of this phase
//! is built around (§11).

use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checkpoint {
    /// Immediately before a step's `validate`/`execute` — preconditions: is the frontmost app still
    /// present, was a permission that was granted earlier this run just revoked.
    PreExecute,
    /// Immediately after `verify()` returns (even when it returned `Verified`) — catches a nominally
    /// successful outcome that's still structurally wrong, or a target that's vanished.
    PostExecute,
    /// Fired when a step's deadline elapses — wired for real in 11E (`docs/skill-runtime-
    /// reliability.md` §7); the variant exists now so the checkpoint vocabulary is complete.
    Watchdog,
}

/// The facts a detector can see — gathered once per checkpoint by the caller, never fetched by the
/// detector itself.
#[derive(Debug, Clone, Default)]
pub struct DetectionCtx {
    pub skill_name: String,
    /// Whether a frontmost-window AX read succeeded just now (`WorldModel::ax_present`, 11.5G — a
    /// cheap, vision-free check, deliberately distinct from a full `WorldModel::snapshot()`).
    pub app_present: bool,
    /// Whether this step's own `SkillMetadata::requires_frontmost_app` is `true` — gates
    /// `AppPresenceDetector` so it only ever fires for skills whose contract genuinely requires an
    /// existing window (see that field's own doc comment for the exact false-positive scenario
    /// this prevents, e.g. `launch_app` as a plan's first step).
    pub requires_frontmost_app: bool,
    pub permission_category: String,
    pub permission_scope: String,
    pub permission_granted: bool,
    /// Whether this exact `(category, scope)` was seen granted earlier in the *same* run — the
    /// signal that distinguishes "never granted" (ordinary `PermissionDenied`, unchanged Phase 10
    /// path) from "granted, then revoked mid-run" (`PermissionRevoked`, new in this phase).
    pub previously_granted: bool,
    /// Whether a resolved target the step was tracking is still present — populated from
    /// `SkillOutcome.resolved_target_currency` via `WorldModel::is_current_currency` (11.5G) at
    /// `PostExecute`. Stays `None` (a harmless no-op for `TargetDisappearedDetector`) for any skill
    /// that doesn't resolve a target at all — see that field's own doc comment.
    pub target_present: Option<bool>,
    pub target_description: Option<String>,
    /// The executed outcome's `human_summary`, present only at `PostExecute`.
    pub outcome_summary: Option<String>,
}

pub trait FailureDetector: Send + Sync {
    fn detect(&self, checkpoint: Checkpoint, ctx: &DetectionCtx) -> Option<crate::skills::result::SkillError>;
}

/// A registered collection of detectors, run in registration order at a given checkpoint. Returns
/// the first classified failure any detector reports — detectors are expected to be non-overlapping
/// in what they check, so ordering does not matter in practice.
#[derive(Default)]
pub struct FailureDetectorSet(Vec<Arc<dyn FailureDetector>>);

impl FailureDetectorSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, detector: Arc<dyn FailureDetector>) {
        self.0.push(detector);
    }

    pub fn check(&self, checkpoint: Checkpoint, ctx: &DetectionCtx) -> Option<crate::skills::result::SkillError> {
        self.0.iter().find_map(|d| d.detect(checkpoint, ctx))
    }

    /// The reference "every detector this phase ships" set — used by tests and as the example
    /// callers wire up when a skill's own precondition genuinely includes "a frontmost window must
    /// already exist" (e.g. a hypothetical caller that only ever runs window-manipulating skills).
    pub fn default_set() -> Self {
        let mut set = Self::new();
        set.register(Arc::new(AppPresenceDetector));
        set.register(Arc::new(PermissionRevokedDetector));
        set.register(Arc::new(TargetDisappearedDetector));
        set.register(Arc::new(EmptyOutcomeDetector));
        set
    }

    /// What `LiveStepRunner` actually wires up. `AppPresenceDetector` is now included (11.5G) —
    /// previously excluded because several shipped skills (`launch_app`, `reveal_in_finder`,
    /// `move_files`) have no precondition that a frontmost window already exists (`launch_app` in
    /// particular is routinely the *first* step of a plan with nothing open yet), and there was no
    /// way to know which skills actually require one. `SkillMetadata::requires_frontmost_app`
    /// closes that gap: the detector itself now checks `ctx.requires_frontmost_app` before firing
    /// (see `AppPresenceDetector::detect`), so including it here is safe — it's a no-op for any
    /// skill whose metadata sets that field `false`, exactly the skills this comment used to
    /// exclude wholesale. `TargetDisappearedDetector` is likewise real now (`SkillOutcome::
    /// resolved_target_currency`), and a harmless no-op for any skill that doesn't resolve a
    /// target.
    pub fn live_set() -> Self {
        let mut set = Self::new();
        set.register(Arc::new(AppPresenceDetector));
        set.register(Arc::new(PermissionRevokedDetector));
        set.register(Arc::new(TargetDisappearedDetector));
        set.register(Arc::new(EmptyOutcomeDetector));
        set
    }
}

/// `PreExecute`: the frontmost window/app the step needs is no longer observable. Gated on
/// `ctx.requires_frontmost_app` (11.5G) — silent for any skill whose own metadata says it has no
/// such precondition (e.g. `launch_app`), so this never misclassifies "nothing is open yet, and
/// that's fine" as a failure.
pub struct AppPresenceDetector;
impl FailureDetector for AppPresenceDetector {
    fn detect(&self, checkpoint: Checkpoint, ctx: &DetectionCtx) -> Option<crate::skills::result::SkillError> {
        if checkpoint == Checkpoint::PreExecute && ctx.requires_frontmost_app && !ctx.app_present {
            Some(crate::skills::result::SkillError::AppClosed { app: ctx.skill_name.clone() })
        } else {
            None
        }
    }
}

/// `PreExecute`: a permission that was granted earlier in this run has since been revoked —
/// distinct from the ordinary "never granted" `PermissionDenied` path, which is unchanged.
pub struct PermissionRevokedDetector;
impl FailureDetector for PermissionRevokedDetector {
    fn detect(&self, checkpoint: Checkpoint, ctx: &DetectionCtx) -> Option<crate::skills::result::SkillError> {
        if checkpoint == Checkpoint::PreExecute && ctx.previously_granted && !ctx.permission_granted {
            Some(crate::skills::result::SkillError::PermissionRevoked { category: ctx.permission_category.clone(), scope: ctx.permission_scope.clone() })
        } else {
            None
        }
    }
}

/// `PostExecute`: a target the step was tracking is confirmed gone.
pub struct TargetDisappearedDetector;
impl FailureDetector for TargetDisappearedDetector {
    fn detect(&self, checkpoint: Checkpoint, ctx: &DetectionCtx) -> Option<crate::skills::result::SkillError> {
        if checkpoint == Checkpoint::PostExecute && ctx.target_present == Some(false) {
            Some(crate::skills::result::SkillError::TargetDisappeared { description: ctx.target_description.clone().unwrap_or_default() })
        } else {
            None
        }
    }
}

/// `PostExecute`: the skill reported success but its own summary is empty — a nominally-`Verified`
/// outcome that's still structurally wrong.
pub struct EmptyOutcomeDetector;
impl FailureDetector for EmptyOutcomeDetector {
    fn detect(&self, checkpoint: Checkpoint, ctx: &DetectionCtx) -> Option<crate::skills::result::SkillError> {
        if checkpoint == Checkpoint::PostExecute && ctx.outcome_summary.as_deref() == Some("") {
            Some(crate::skills::result::SkillError::SkillOutputInvalid { reason: "empty human_summary".into() })
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_ctx() -> DetectionCtx {
        DetectionCtx { skill_name: "click_element".into(), app_present: true, requires_frontmost_app: true, permission_granted: true, ..Default::default() }
    }

    #[test]
    fn app_presence_detector_fires_only_at_pre_execute_when_absent() {
        let mut ctx = base_ctx();
        ctx.app_present = false;
        assert!(matches!(AppPresenceDetector.detect(Checkpoint::PreExecute, &ctx), Some(crate::skills::result::SkillError::AppClosed { .. })));
        assert!(AppPresenceDetector.detect(Checkpoint::PostExecute, &ctx).is_none());
    }

    #[test]
    fn app_presence_detector_is_silent_when_app_is_present() {
        assert!(AppPresenceDetector.detect(Checkpoint::PreExecute, &base_ctx()).is_none());
    }

    #[test]
    fn app_presence_detector_is_silent_when_the_skill_has_no_such_precondition() {
        // 11.5G's whole reason for gating on `requires_frontmost_app`: a skill like `launch_app`
        // (metadata `requires_frontmost_app: false`) running as a plan's first step, with nothing
        // open yet, must never be misclassified as `AppClosed`.
        let mut ctx = base_ctx();
        ctx.app_present = false;
        ctx.requires_frontmost_app = false;
        assert!(AppPresenceDetector.detect(Checkpoint::PreExecute, &ctx).is_none());
    }

    #[test]
    fn live_set_now_includes_app_presence_detector_gated_correctly() {
        let set = FailureDetectorSet::live_set();

        let mut requires_app = base_ctx();
        requires_app.app_present = false;
        requires_app.requires_frontmost_app = true;
        assert!(matches!(set.check(Checkpoint::PreExecute, &requires_app), Some(crate::skills::result::SkillError::AppClosed { .. })));

        let mut no_precondition = base_ctx();
        no_precondition.app_present = false;
        no_precondition.requires_frontmost_app = false;
        assert!(set.check(Checkpoint::PreExecute, &no_precondition).is_none());
    }

    #[test]
    fn permission_revoked_fires_only_when_previously_granted_and_now_denied() {
        let mut ctx = base_ctx();
        ctx.permission_granted = false;
        ctx.previously_granted = true;
        assert!(matches!(PermissionRevokedDetector.detect(Checkpoint::PreExecute, &ctx), Some(crate::skills::result::SkillError::PermissionRevoked { .. })));
    }

    #[test]
    fn permission_never_granted_is_not_classified_as_revoked() {
        let mut ctx = base_ctx();
        ctx.permission_granted = false;
        ctx.previously_granted = false;
        assert!(PermissionRevokedDetector.detect(Checkpoint::PreExecute, &ctx).is_none());
    }

    #[test]
    fn target_disappeared_fires_only_when_explicitly_false() {
        let mut ctx = base_ctx();
        ctx.target_present = Some(false);
        assert!(matches!(TargetDisappearedDetector.detect(Checkpoint::PostExecute, &ctx), Some(crate::skills::result::SkillError::TargetDisappeared { .. })));

        ctx.target_present = None;
        assert!(TargetDisappearedDetector.detect(Checkpoint::PostExecute, &ctx).is_none());

        ctx.target_present = Some(true);
        assert!(TargetDisappearedDetector.detect(Checkpoint::PostExecute, &ctx).is_none());
    }

    #[test]
    fn empty_outcome_summary_is_flagged_invalid() {
        let mut ctx = base_ctx();
        ctx.outcome_summary = Some(String::new());
        assert!(matches!(EmptyOutcomeDetector.detect(Checkpoint::PostExecute, &ctx), Some(crate::skills::result::SkillError::SkillOutputInvalid { .. })));
    }

    #[test]
    fn non_empty_outcome_summary_is_not_flagged() {
        let mut ctx = base_ctx();
        ctx.outcome_summary = Some("did the thing".into());
        assert!(EmptyOutcomeDetector.detect(Checkpoint::PostExecute, &ctx).is_none());
    }

    #[test]
    fn failure_detector_set_returns_first_hit_in_registration_order() {
        let mut ctx = base_ctx();
        ctx.app_present = false;
        ctx.permission_granted = false;
        ctx.previously_granted = true;
        let set = FailureDetectorSet::default_set();
        // AppPresenceDetector is registered first — it should win even though the permission
        // detector would also fire.
        assert!(matches!(set.check(Checkpoint::PreExecute, &ctx), Some(crate::skills::result::SkillError::AppClosed { .. })));
    }

    #[test]
    fn failure_detector_set_is_silent_when_nothing_matches() {
        let set = FailureDetectorSet::default_set();
        assert!(set.check(Checkpoint::PreExecute, &base_ctx()).is_none());
        assert!(set.check(Checkpoint::PostExecute, &base_ctx()).is_none());
    }
}
