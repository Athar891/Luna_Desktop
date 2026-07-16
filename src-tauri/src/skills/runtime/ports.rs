//! The three narrow traits `RunOrchestrator` depends on instead of a real `AppHandle`/`DbState`.
//! See `docs/skill-runtime-reliability.md` §2.
//!
//! Deliberately synchronous (not `#[async_trait]`) for `Journal` and `EventSink`: every real
//! implementation is a quick local SQLite call or an in-process `Emitter::emit`, matching the rest
//! of this codebase's convention of calling `rusqlite` directly from async functions without
//! `spawn_blocking` (see `SkillContext::db_state`'s own doc comment). `StepRunner` is async because
//! it drives `Skill::validate`/`execute`/`verify`, which are `async_trait` methods.

use std::sync::Arc;

use async_trait::async_trait;

use crate::skills::engine::{RunSummary, SkillProgressPayload, SkillStepPayload};
use crate::skills::recovery::RecoveryStrategy;
use crate::skills::result::{SkillError, SkillInput, SkillOutcome, VerificationResult};

/// Reads and writes `skill_runs`/`skill_steps` — the exact set of queries
/// `SkillEngine::run`/`get_run` issued directly against `DbState` before this extraction. Planning
/// (`plan_single`/`plan_capabilities`, which only ever INSERT, never execute) stays on
/// `SkillEngine` itself; this trait covers only what the execution loop needs.
pub trait Journal: Send + Sync {
    /// The `planned` steps of `run_id`, in `seq` order — mirrors the exact query
    /// `SkillEngine::run` used to issue.
    fn planned_steps(&self, run_id: i64) -> Result<Vec<(i64, String, serde_json::Value)>, SkillError>;

    /// Also stamps `finished_at` when `status` is anything other than `running` (i.e. a terminal-
    /// for-this-attempt-cycle status) — §8.1/§10.
    fn set_step_status(&self, run_id: i64, seq: i64, status: &str, outcome_json: Option<&str>, error: Option<&str>) -> Result<(), SkillError>;

    /// Persists how many recovery attempts a step went through before reaching its terminal-for-
    /// this-cycle status — the `attempts` column 11F added but left unwritten. 11I's progress
    /// reporting needs this to reconstruct `retry_count` from `get_run` after a page reload or app
    /// restart, not just from the live event stream (§9).
    fn set_step_attempts(&self, run_id: i64, seq: i64, attempts: u32) -> Result<(), SkillError>;

    /// Also stamps `updated_at` (always) and `finished_at` (only when `status` is terminal —
    /// `done`/`failed`/`cancelled`/`interrupted`) — §8.1/§10.
    fn set_run_status(&self, run_id: i64, status: &str) -> Result<(), SkillError>;

    /// Records a run's `execution_id` (the tracing correlation id — §10) and stamps
    /// `started_at`/`updated_at`. Called once, at the top of `RunOrchestrator::run`.
    fn mark_run_started(&self, run_id: i64, execution_id: &str) -> Result<(), SkillError>;

    fn get_run(&self, run_id: i64) -> Result<RunSummary, SkillError>;

    /// The `seq` of `run_id`'s `awaiting_user` step, if it has one — the lookup `skill_resume`
    /// needs to know which paused step to act on (§5.2).
    fn awaiting_user_step(&self, run_id: i64) -> Result<Option<i64>, SkillError>;

    /// Resets a step back to `planned` (clearing its prior outcome/error) so the next `run()` call
    /// picks it up again — how `skill_resume`'s `"continue"` decision re-enters the normal
    /// execution loop rather than needing a bespoke resume path.
    fn reset_step_to_planned(&self, run_id: i64, seq: i64) -> Result<(), SkillError>;

    /// Sets (or clears, via `None`) the human-readable reason a step is paused `awaiting_user` —
    /// the dedicated `waiting_reason` column added in 11F (`docs/skill-runtime-reliability.md`
    /// §8.1), separate from the structured `error` column so a caller can show "why is it waiting"
    /// without deserializing/reformatting a `SkillError`.
    fn set_step_waiting_reason(&self, run_id: i64, seq: i64, reason: Option<&str>) -> Result<(), SkillError>;

    /// The `risk` column of the step at `seq` and every step after it (any status) — exactly the
    /// set `RecoveryDecision::Replan`'s guard (§5.3) must check: the failed step itself plus every
    /// planned step still ahead of it. Earlier (already-terminal) steps are excluded by construction
    /// since their `seq` is smaller.
    fn risk_at_or_after(&self, run_id: i64, seq: i64) -> Result<Vec<String>, SkillError>;

    /// Marks whether the `awaiting_user` step at `seq` passed the `Replan` guard — read back by
    /// `skill_resume`'s `"replan"` decision so the server re-checks eligibility rather than trusting
    /// the caller (11H).
    fn set_step_replan_eligible(&self, run_id: i64, seq: i64, eligible: bool) -> Result<(), SkillError>;

    fn is_step_replan_eligible(&self, run_id: i64, seq: i64) -> Result<bool, SkillError>;

    /// The original natural-language request a run was journaled from (`skill_runs.request`) — the
    /// replanner (11H) appends failure context to this before re-invoking `planner::plan`.
    fn run_request(&self, run_id: i64) -> Result<Option<String>, SkillError>;

    /// The replan mechanism itself (§5.3, mechanism): every `planned` step with `seq >= from_seq`
    /// is marked `skipped` (the old tail is abandoned — `from_seq` itself is the failed step,
    /// already `awaiting_user` and left untouched as the historical record of what failed), then
    /// `new_steps` (`skill_name`, `input_json`, `risk`) are inserted as a fresh `planned` tail
    /// continuing the `seq` numbering, each tagged `replanned_from = from_seq`.
    fn replace_remaining_with(&self, run_id: i64, from_seq: i64, new_steps: &[(String, serde_json::Value, String)]) -> Result<(), SkillError>;
}

/// Pushes step-transition events to whoever's listening — a real run emits a Tauri `skill:step`
/// event; a test just records the payload for assertion.
pub trait EventSink: Send + Sync {
    fn emit_step(&self, payload: SkillStepPayload);

    /// Pushes a run-level progress aggregate (11I, §9) — a real run emits a Tauri `skill:progress`
    /// event; a test records the payload for assertion. Distinct from `emit_step` (per-step
    /// transitions only): this fires on every state-machine transition, including retry attempts
    /// mid-step.
    fn emit_progress(&self, payload: SkillProgressPayload);
}

/// Runs exactly one named skill's full `permission-gate → validate → execute → verify` pipeline —
/// what `SkillEngine::try_step` did inline before this extraction. A real implementation
/// (`LiveStepRunner`) holds a `SkillRegistry` + a per-run `SkillContext`; a test implementation
/// (`ScriptedStepRunner`) returns a pre-programmed sequence of results with no registry or context
/// at all, which is what makes failure injection tractable in a unit test.
#[async_trait]
pub trait StepRunner: Send + Sync {
    /// Whether a skill by this name is registered — checked by the orchestrator *before* entering
    /// the retry loop, so an unknown skill fails immediately with no retry attempt, exactly as
    /// Phase 10's `execute_step` did.
    fn exists(&self, skill_name: &str) -> bool;

    /// The skill's own `RecoveryStrategy`, if it has one — `None` means the orchestrator falls
    /// back to `DefaultRecoveryStrategy`, mirroring `execute_step`'s original
    /// `match &strategy { Some(s) => ..., None => DefaultRecoveryStrategy... }`.
    fn recovery_for(&self, skill_name: &str) -> Option<Arc<dyn RecoveryStrategy>>;

    async fn run(&self, skill_name: &str, input: &SkillInput) -> Result<(SkillOutcome, VerificationResult), SkillError>;
}
