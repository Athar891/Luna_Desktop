//! `RunOrchestrator` — the run/step state machine, generic over `Journal`/`EventSink`/`StepRunner`
//! so it never touches a real `AppHandle`. Started as `SkillEngine::run`/`execute_step`'s pre-11B
//! inline logic (11B); now also drives the full `RecoveryDecision` escalation ladder (11D) — see
//! `docs/skill-runtime-reliability.md` §2, §3, §5, §11.
//!
//! `Cancelled` is handled *before* consulting recovery, not through it (§3.4: "a cancelled step is
//! a direct transition to the `cancelled` step status, not a recovery candidate") — Phase 10 ran it
//! through the generic catch-all (`Abort`), which would have journaled a cancelled step as
//! `"failed"`; this is a real correctness fix, not just a rename.
//!
//! Timeouts (§7, 11E) wrap `StepRunner::run` in `tokio::time::timeout` rather than threading the
//! `Clock` port through — tokio's own pausable clock (`tokio::time::pause`/`advance`, used by this
//! module's own tests) already makes `tokio::time::timeout`/`Instant` deterministically testable
//! with no wall-clock sleeping, so a redundant `Clock` abstraction isn't needed for this purpose.
//! `Clock`/`FakeClock` (11B) remain available for 11I's progress-reporting elapsed-time math.

use std::sync::Arc;
use std::time::Duration;

use crate::skills::engine::{RunSummary, SkillProgressPayload, SkillStepPayload, StepResult};
use crate::skills::recovery::{DefaultRecoveryStrategy, RecoveryDecision, RecoveryStrategy, StepContext};
use crate::skills::result::{SkillError, SkillInput, VerificationResult};

use super::cancel::CancelToken;
use super::ports::{EventSink, Journal, StepRunner};

pub struct RunOrchestrator<J, E, S> {
    journal: J,
    events: E,
    step_runner: S,
    step_deadline: Option<Duration>,
    run_deadline: Option<Duration>,
}

impl<J, E, S> RunOrchestrator<J, E, S>
where
    J: Journal,
    E: EventSink,
    S: StepRunner,
{
    pub fn new(journal: J, events: E, step_runner: S) -> Self {
        Self { journal, events, step_runner, step_deadline: None, run_deadline: None }
    }

    /// Bounds how long a single step's `StepRunner::run` may take (`Some`) — elapsing produces
    /// `SkillError::Timeout`, which then flows into ordinary recovery like any other classified
    /// failure — and/or the whole run's total wall-clock budget (`Some`) — elapsing cancels the
    /// run (same path as an explicit `skill_cancel`, reason `"run deadline exceeded"`). `None`
    /// (the default from `new`) means no deadline, identical to Phase 10's never-times-out
    /// behavior.
    pub fn with_deadlines(mut self, step_deadline: Option<Duration>, run_deadline: Option<Duration>) -> Self {
        self.step_deadline = step_deadline;
        self.run_deadline = run_deadline;
        self
    }

    /// Executes every `planned` step of an already-journaled run, in `seq` order. Also how a paused
    /// (`awaiting_user`) run resumes: `SkillEngine::resume`'s `"continue"` path resets the paused
    /// step back to `planned` and calls this again, which picks it up (and any later steps that
    /// were still `planned`) exactly where it left off. Single-active-run enforcement and the
    /// `cancel` token's construction stay in `SkillEngine` (the composition root); this only
    /// consumes the token.
    ///
    /// `execution_id` (a fresh UUID every call, including a resume) is the correlation id that
    /// threads this span, every nested step span/event, and the persisted `skill_runs.execution_id`
    /// column together (`docs/skill-runtime-reliability.md` §10) — one id to grep logs by and one
    /// column to query the journal by for the same run attempt.
    #[tracing::instrument(skip(self, cancel), fields(execution_id = tracing::field::Empty))]
    pub async fn run(&self, run_id: i64, cancel: &CancelToken) -> Result<RunSummary, SkillError> {
        let execution_id = uuid::Uuid::new_v4().to_string();
        tracing::Span::current().record("execution_id", execution_id.as_str());
        let _ = self.journal.mark_run_started(run_id, &execution_id);
        tracing::info!(run_id, %execution_id, "skill run starting");

        let steps = self.journal.planned_steps(run_id)?;
        let start = tokio::time::Instant::now();
        let total_steps = steps.len();

        let mut results = Vec::new();
        let mut run_failed = false;
        let mut awaiting_user = false;
        let mut cancelled_mid_step = false;
        let mut final_waiting_reason = None;
        for (seq, skill_name, input_json) in steps {
            if let Some(run_deadline) = self.run_deadline {
                if start.elapsed() > run_deadline && !cancel.is_cancelled() {
                    tracing::warn!(run_id, ?run_deadline, "run deadline exceeded, cancelling remaining steps");
                    cancel.cancel("run deadline exceeded");
                }
            }
            if cancel.is_cancelled() {
                self.journal.set_step_status(run_id, seq, "cancelled", None, None)?;
                results.push(StepResult { seq, skill_name: skill_name.clone(), status: "cancelled".into(), outcome: None, error: None, attempts: 0, replan_eligible: false, risk: None });
                self.progress(&execution_id, run_id, "cancelled", Some(seq), Some(skill_name), total_steps, results.len(), start.elapsed(), 0, None);
                continue;
            }
            self.progress(&execution_id, run_id, "running", Some(seq), Some(skill_name.clone()), total_steps, results.len(), start.elapsed(), 0, None);
            let result = self.execute_step(&execution_id, run_id, seq, &skill_name, SkillInput(input_json), total_steps, results.len(), start).await;
            let status = result.status.clone();
            let retry_count = result.attempts;
            let waiting_reason = if status == "awaiting_user" { result.error.as_ref().map(|e| e.to_string()) } else { None };
            results.push(result);
            self.progress(&execution_id, run_id, &status, Some(seq), Some(skill_name), total_steps, results.len(), start.elapsed(), retry_count, waiting_reason.clone());
            match status.as_str() {
                "failed" => {
                    run_failed = true;
                    break;
                }
                "awaiting_user" => {
                    awaiting_user = true;
                    final_waiting_reason = waiting_reason;
                    break;
                }
                "cancelled" => {
                    cancelled_mid_step = true;
                    break;
                }
                _ => {}
            }
        }

        let status = if awaiting_user {
            "awaiting_user"
        } else if run_failed {
            "failed"
        } else if cancelled_mid_step || cancel.is_cancelled() {
            "cancelled"
        } else {
            "done"
        };
        self.journal.set_run_status(run_id, status)?;
        tracing::info!(run_id, status, elapsed_ms = start.elapsed().as_millis() as u64, "skill run finished");
        self.progress(&execution_id, run_id, status, None, None, total_steps, results.len(), start.elapsed(), 0, final_waiting_reason);
        Ok(RunSummary { run_id, status: status.to_string(), steps: results, goal_verification: None })
    }

    /// One step's full validate → execute → verify → recover pipeline. Never propagates a Rust
    /// `Err` — every outcome (including infrastructure errors) is captured as a `StepResult` so the
    /// run's journal always reflects exactly what was attempted. `total_steps`/`completed_before`/
    /// `start` are only threaded through to emit `skill:progress` on every retry attempt (11I,
    /// §9) — they carry no other meaning here.
    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(skip(self, input), fields(skill_name = %skill_name))]
    async fn execute_step(
        &self,
        execution_id: &str,
        run_id: i64,
        seq: i64,
        skill_name: &str,
        input: SkillInput,
        total_steps: usize,
        completed_before: usize,
        start: tokio::time::Instant,
    ) -> StepResult {
        if !self.step_runner.exists(skill_name) {
            let err = SkillError::Unknown(skill_name.to_string());
            let structured = serde_json::to_string(&err).ok();
            let _ = self.journal.set_step_status(run_id, seq, "failed", None, structured.as_deref());
            self.emit(run_id, seq, skill_name, "failed", None, Some("unknown skill".to_string()));
            tracing::warn!(run_id, seq, skill_name, "step failed: unknown skill");
            return StepResult { seq, skill_name: skill_name.to_string(), status: "failed".into(), outcome: None, error: Some(err), attempts: 0, replan_eligible: false, risk: None };
        }

        let _ = self.journal.set_step_status(run_id, seq, "running", None, None);
        self.emit(run_id, seq, skill_name, "running", None, None);
        tracing::info!(run_id, seq, skill_name, "step running");

        let mut attempt = 0u32;
        // Swapped to a fallback name only by `RecoveryDecision::AlternativeSkill` — the step
        // otherwise runs the originally-planned skill for every attempt.
        let mut current_skill = skill_name.to_string();
        loop {
            let attempt_result = match self.step_deadline {
                Some(deadline) => match tokio::time::timeout(deadline, self.step_runner.run(&current_skill, &input)).await {
                    Ok(result) => result,
                    Err(_elapsed) => Err(SkillError::Timeout(format!("step exceeded its {deadline:?} deadline"))),
                },
                None => self.step_runner.run(&current_skill, &input).await,
            };
            match attempt_result {
                Ok((outcome, verification)) => {
                    // `stored_error` is what lands in the journal's `error` column — JSON for a
                    // genuine `SkillError` (`Failed`), plain text for a benign "couldn't confirm"
                    // note (`Unverified`, which is not a failure — §8.3 only changes the *failure*
                    // encoding). `display_error` is always the human string shown in the live event.
                    let (status, stored_error, display_error, step_error) = match verification {
                        VerificationResult::Verified => ("verified", None, None, None),
                        VerificationResult::Unverified { reason } => ("done", Some(reason.clone()), Some(reason), None),
                        VerificationResult::Failed { reason } => {
                            let err = SkillError::VerificationFailed(reason);
                            let display = err.to_string();
                            let structured = serde_json::to_string(&err).ok();
                            ("failed", structured, Some(display), Some(err))
                        }
                    };
                    let outcome_json = serde_json::to_string(&outcome).ok();
                    let _ = self.journal.set_step_status(run_id, seq, status, outcome_json.as_deref(), stored_error.as_deref());
                    let _ = self.journal.set_step_attempts(run_id, seq, attempt);
                    self.emit(run_id, seq, skill_name, status, Some(outcome.human_summary.clone()), display_error);
                    tracing::info!(run_id, seq, skill_name, status, "step finished");
                    return StepResult { seq, skill_name: skill_name.to_string(), status: status.to_string(), outcome: Some(outcome), error: step_error, attempts: attempt, replan_eligible: false, risk: None };
                }
                Err(SkillError::Cancelled) => {
                    let _ = self.journal.set_step_status(run_id, seq, "cancelled", None, None);
                    let _ = self.journal.set_step_attempts(run_id, seq, attempt);
                    self.emit(run_id, seq, skill_name, "cancelled", None, None);
                    tracing::info!(run_id, seq, skill_name, "step cancelled");
                    return StepResult { seq, skill_name: skill_name.to_string(), status: "cancelled".into(), outcome: None, error: None, attempts: attempt, replan_eligible: false, risk: None };
                }
                Err(err) => {
                    let strategy: Arc<dyn RecoveryStrategy> = self.step_runner.recovery_for(&current_skill).unwrap_or_else(|| Arc::new(DefaultRecoveryStrategy));
                    let decision = strategy.on_failure(&err, &StepContext { attempt });
                    tracing::warn!(run_id, seq, skill_name, attempt, error = %err, decision = ?decision, "step failed, recovery decision made");
                    match decision {
                        RecoveryDecision::Retry { max_attempts, backoff } if attempt < max_attempts => {
                            let delay = backoff.delay_for(attempt);
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                            attempt += 1;
                            self.progress(execution_id, run_id, "running", Some(seq), Some(skill_name.to_string()), total_steps, completed_before, start.elapsed(), attempt, None);
                            continue;
                        }
                        RecoveryDecision::ReResolveTarget if attempt == 0 => {
                            attempt += 1;
                            self.progress(execution_id, run_id, "running", Some(seq), Some(skill_name.to_string()), total_steps, completed_before, start.elapsed(), attempt, None);
                            continue;
                        }
                        RecoveryDecision::AlternativeSkill { skill: alt } if attempt == 0 && self.step_runner.exists(&alt) => {
                            attempt += 1;
                            current_skill = alt;
                            self.progress(execution_id, run_id, "running", Some(seq), Some(skill_name.to_string()), total_steps, completed_before, start.elapsed(), attempt, None);
                            continue;
                        }
                        // `Replan` gets its own guarded pause (11H, §5.3): eligible only when the
                        // failed step and every remaining planned step is non-`Destructive`; the
                        // guard check and `replan_eligible` flag both live in `pause_for_replan`.
                        RecoveryDecision::Replan => {
                            return self.pause_for_replan(run_id, seq, skill_name, &err, attempt);
                        }
                        // `Rollback` is conservatively treated as a human decision point in this
                        // phase: a generic rollback mechanism needs `SkillOutcome.effects`
                        // populated by real skills, which none do yet (Phase 10's own note) —
                        // pausing rather than silently acting or discarding the failure is the
                        // safe default.
                        RecoveryDecision::AskUser | RecoveryDecision::Rollback => {
                            return self.pause_awaiting_user(run_id, seq, skill_name, &err, attempt, false);
                        }
                        RecoveryDecision::GracefulFail | RecoveryDecision::Abort => {
                            return self.fail_step(run_id, seq, skill_name, err, attempt);
                        }
                        // `Retry`/`ReResolveTarget`/`AlternativeSkill` whose own attempt budget is
                        // exhausted — escalate to a human rather than silently failing.
                        _ => {
                            return self.pause_awaiting_user(run_id, seq, skill_name, &err, attempt, false);
                        }
                    }
                }
            }
        }
    }

    fn fail_step(&self, run_id: i64, seq: i64, skill_name: &str, err: SkillError, attempt: u32) -> StepResult {
        let display = err.to_string();
        let structured = serde_json::to_string(&err).ok();
        let _ = self.journal.set_step_status(run_id, seq, "failed", None, structured.as_deref());
        let _ = self.journal.set_step_attempts(run_id, seq, attempt);
        self.emit(run_id, seq, skill_name, "failed", None, Some(display));
        StepResult { seq, skill_name: skill_name.to_string(), status: "failed".into(), outcome: None, error: Some(err), attempts: attempt, replan_eligible: false, risk: None }
    }

    /// Pauses the run: journals the step `awaiting_user` (the structured error in `error`, the
    /// human-readable reason in the dedicated `waiting_reason` column — §8.1), emits the
    /// transition, and returns a `StepResult` whose status tells `run()` to stop advancing rather
    /// than treat this as a terminal failure. `replan_eligible` is `false` for an ordinary
    /// `AskUser`/`Rollback` pause; `pause_for_replan` is the only caller that ever passes `true`.
    fn pause_awaiting_user(&self, run_id: i64, seq: i64, skill_name: &str, err: &SkillError, attempt: u32, replan_eligible: bool) -> StepResult {
        let display = err.to_string();
        let structured = serde_json::to_string(err).ok();
        let _ = self.journal.set_step_status(run_id, seq, "awaiting_user", None, structured.as_deref());
        let _ = self.journal.set_step_attempts(run_id, seq, attempt);
        let _ = self.journal.set_step_waiting_reason(run_id, seq, Some(&display));
        if replan_eligible {
            let _ = self.journal.set_step_replan_eligible(run_id, seq, true);
        }
        self.emit(run_id, seq, skill_name, "awaiting_user", None, Some(display));
        StepResult { seq, skill_name: skill_name.to_string(), status: "awaiting_user".into(), outcome: None, error: Some(err.clone()), attempts: attempt, replan_eligible, risk: None }
    }

    /// `Replan`'s guard (§5.3): eligible only when the failed step at `seq` and every step still
    /// ahead of it (`Journal::risk_at_or_after`) is `ReadOnly`/`Reversible` — never when a
    /// `Destructive` step is anywhere in that range. The pause itself happens either way (a failed
    /// guard degrades to an ordinary `AskUser` pause with no replan option, never a silent
    /// discard); only the `replan_eligible` flag differs.
    fn pause_for_replan(&self, run_id: i64, seq: i64, skill_name: &str, err: &SkillError, attempt: u32) -> StepResult {
        let risks = self.journal.risk_at_or_after(run_id, seq).unwrap_or_default();
        let guard_passes = !risks.is_empty() && risks.iter().all(|r| r != "Destructive");
        if guard_passes {
            tracing::info!(run_id, seq, skill_name, "step paused awaiting_user, replan is available");
        } else {
            tracing::info!(run_id, seq, skill_name, "step paused awaiting_user, replan guard failed (a remaining step is Destructive)");
        }
        self.pause_awaiting_user(run_id, seq, skill_name, err, attempt, guard_passes)
    }

    fn emit(&self, run_id: i64, seq: i64, skill_name: &str, status: &str, human_summary: Option<String>, error: Option<String>) {
        self.events.emit_step(SkillStepPayload { run_id, seq, skill_name: skill_name.to_string(), status: status.to_string(), human_summary, error });
    }

    /// `skill:progress` (11I, §9) — a run-level aggregate emitted on every state-machine
    /// transition, not just step transitions: before each step starts, on each retry attempt
    /// mid-step, after each step finishes, and once more with the run's final status.
    #[allow(clippy::too_many_arguments)]
    fn progress(
        &self,
        execution_id: &str,
        run_id: i64,
        state: &str,
        current_seq: Option<i64>,
        current_skill: Option<String>,
        total_steps: usize,
        completed_steps: usize,
        elapsed: Duration,
        retry_count: u32,
        waiting_reason: Option<String>,
    ) {
        let remaining_steps = total_steps.saturating_sub(completed_steps);
        let estimated_fraction = if total_steps == 0 { 1.0 } else { completed_steps as f32 / total_steps as f32 };
        self.events.emit_progress(SkillProgressPayload {
            execution_id: execution_id.to_string(),
            run_id,
            state: state.to_string(),
            current_seq,
            current_skill,
            total_steps,
            completed_steps,
            remaining_steps,
            elapsed_ms: elapsed.as_millis() as u64,
            retry_count,
            waiting_reason,
            estimated_fraction,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::recovery::{Backoff, RecoveryDecision as Decision, RecoveryStrategy as Strategy, StepContext as SCtx};
    use crate::skills::result::{OutcomeStatus, SkillOutcome};
    use crate::skills::runtime::fakes::{InMemoryJournal, RecordingEventSink, ScriptedStepRunner, StepScript};

    fn orch(journal: InMemoryJournal, events: RecordingEventSink, runner: ScriptedStepRunner) -> RunOrchestrator<InMemoryJournal, RecordingEventSink, ScriptedStepRunner> {
        RunOrchestrator::new(journal, events, runner)
    }

    #[tokio::test]
    async fn a_single_successful_step_marks_the_run_done() {
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("click_element", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new().script("click_element", vec![StepScript::Verified]);

        let summary = orch(journal.clone(), events.clone(), runner).run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "done");
        assert_eq!(summary.steps.len(), 1);
        assert_eq!(summary.steps[0].status, "verified");
        assert_eq!(journal.run_status(run_id), "done");
        assert_eq!(journal.step_status(run_id, 0), "verified");
    }

    #[tokio::test]
    async fn get_run_surfaces_each_steps_journaled_risk_level() {
        // 12F, `docs/intelligent-planner.md` §9: `skill_steps.risk` was always journaled but
        // never read back before this — a Preview-mode plan couldn't be shown to the user with
        // risk info before approval. Confirms `Journal::get_run` (not the live per-step event
        // path, which stays `None` — see `StepResult::risk`'s own doc comment) actually surfaces it.
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run_with_risk(&[("click_element", serde_json::json!({}), "Destructive"), ("observe_ui", serde_json::json!({}), "ReadOnly")]);

        let summary = journal.get_run(run_id).unwrap();

        assert_eq!(summary.steps[0].risk.as_deref(), Some("Destructive"));
        assert_eq!(summary.steps[1].risk.as_deref(), Some("ReadOnly"));
    }

    #[tokio::test]
    async fn progress_events_track_a_successful_run_from_start_to_finish() {
        // 11I, §9: `skill:progress` fires before the step starts, after it finishes, and once
        // more with the run's final state — not just the per-step `skill:step` events.
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("a", serde_json::json!({})), ("b", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new().script("a", vec![StepScript::Verified]).script("b", vec![StepScript::Verified]);

        orch(journal.clone(), events.clone(), runner).run(run_id, &CancelToken::new()).await.unwrap();

        let progress = events.progress_payloads();
        assert!(progress.len() >= 5, "expected at least: pre-a, post-a, pre-b, post-b, final — got {progress:?}");
        assert_eq!(progress.first().unwrap().state, "running");
        assert_eq!(progress.first().unwrap().total_steps, 2);
        assert_eq!(progress.first().unwrap().completed_steps, 0);
        let last = progress.last().unwrap();
        assert_eq!(last.state, "done");
        assert_eq!(last.completed_steps, 2);
        assert_eq!(last.current_seq, None); // the final event is run-level, not step-level
        assert!((last.estimated_fraction - 1.0).abs() < f32::EPSILON);
        // Every event in the stream carries the same execution_id, matching the one persisted to
        // the journal (§10's correlation id, threaded through progress events too).
        let persisted = journal.run_execution_id(run_id).expect("execution_id recorded");
        assert!(progress.iter().all(|p| p.execution_id == persisted));
    }

    #[tokio::test]
    async fn progress_retry_count_increments_across_attempts_and_resets_on_a_verified_final_status() {
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("flaky", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new().script(
            "flaky",
            vec![StepScript::Fail(SkillError::Superseded("moved".into())), StepScript::Verified],
        );

        orch(journal, events.clone(), runner).run(run_id, &CancelToken::new()).await.unwrap();

        let progress = events.progress_payloads();
        // At least one mid-run event reflects the retry (attempt 1) before the step's own
        // eventual success is reported.
        assert!(progress.iter().any(|p| p.retry_count == 1), "expected a retry_count=1 event, got {progress:?}");
    }

    #[tokio::test]
    async fn progress_final_event_carries_the_waiting_reason_when_paused() {
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("a", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new()
            .script("a", vec![StepScript::Fail(SkillError::TargetAmbiguous { best_confidence: 0.5, second_confidence: 0.48 })]);

        orch(journal, events.clone(), runner).run(run_id, &CancelToken::new()).await.unwrap();

        let last = events.progress_payloads().pop().unwrap();
        assert_eq!(last.state, "awaiting_user");
        assert!(last.waiting_reason.is_some());
    }

    #[tokio::test]
    async fn an_unknown_skill_fails_immediately_with_no_retry() {
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("no_such_skill", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new(); // no script registered — `exists` returns false

        let summary = orch(journal, events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "failed");
        assert!(matches!(summary.steps[0].error, Some(SkillError::Unknown(_))));
    }

    #[tokio::test]
    async fn superseded_on_first_attempt_retries_once_then_succeeds() {
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("click_element", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new().script("click_element", vec![StepScript::Fail(SkillError::Superseded("moved".into())), StepScript::Verified]);

        let summary = orch(journal, events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "done");
        assert_eq!(summary.steps[0].status, "verified");
    }

    #[tokio::test]
    async fn superseded_twice_in_a_row_aborts_the_step() {
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("click_element", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner =
            ScriptedStepRunner::new().script("click_element", vec![StepScript::Fail(SkillError::Superseded("a".into())), StepScript::Fail(SkillError::Superseded("b".into()))]);

        let summary = orch(journal, events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "failed");
        assert_eq!(summary.steps.len(), 1);
    }

    #[tokio::test]
    async fn ambiguous_target_pauses_the_run_awaiting_user() {
        // 11D: `AskUser` is a real pause now, not a synonym for `Abort` (Phase 10's gap).
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("click_element", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new()
            .script("click_element", vec![StepScript::Fail(SkillError::TargetAmbiguous { best_confidence: 0.5, second_confidence: 0.48 })]);

        let summary = orch(journal.clone(), events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "awaiting_user");
        assert_eq!(summary.steps[0].status, "awaiting_user");
        assert_eq!(journal.run_status(run_id), "awaiting_user");
        assert_eq!(journal.step_status(run_id, 0), "awaiting_user");
    }

    #[tokio::test]
    async fn resuming_with_continue_reruns_the_paused_step_and_finishes_the_run() {
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("click_element", serde_json::json!({})), ("b", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new()
            .script("click_element", vec![StepScript::Fail(SkillError::TargetAmbiguous { best_confidence: 0.5, second_confidence: 0.48 })])
            .script("b", vec![StepScript::Verified]);

        let first = orch(journal.clone(), events.clone(), runner).run(run_id, &CancelToken::new()).await.unwrap();
        assert_eq!(first.status, "awaiting_user");
        // Step "b" was never attempted — the run stopped at the paused step.
        assert_eq!(first.steps.len(), 1);

        // `SkillEngine::resume`'s "continue" path: find the paused step, reset it, re-enter run().
        let seq = journal.awaiting_user_step(run_id).unwrap().unwrap();
        journal.reset_step_to_planned(run_id, seq).unwrap();
        let runner2 = ScriptedStepRunner::new().script("click_element", vec![StepScript::Verified]).script("b", vec![StepScript::Verified]);
        let second = orch(journal.clone(), events, runner2).run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(second.status, "done");
        assert_eq!(second.steps.len(), 2);
        assert_eq!(journal.run_status(run_id), "done");
    }

    #[tokio::test]
    async fn permission_revoked_gracefully_fails_without_pausing() {
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("a", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new()
            .script("a", vec![StepScript::Fail(SkillError::PermissionRevoked { category: "computer_control".into(), scope: "screen".into() })]);

        let summary = orch(journal, events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "failed");
        assert!(matches!(summary.steps[0].error, Some(SkillError::PermissionRevoked { .. })));
    }

    #[tokio::test]
    async fn cancelled_returned_mid_step_marks_cancelled_not_failed() {
        // Distinct from the between-steps cancel check: here the *step itself* returns
        // `SkillError::Cancelled` (e.g. `ctx.is_cancelled()` was true when `LiveStepRunner`
        // checked mid-execution) — this must not be journaled as a generic recovery-consulted
        // failure (§3.4).
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("a", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new().script("a", vec![StepScript::Fail(SkillError::Cancelled)]);

        let summary = orch(journal.clone(), events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "cancelled");
        assert_eq!(summary.steps[0].status, "cancelled");
        assert_eq!(summary.steps[0].error.is_none(), true);
        assert_eq!(journal.run_status(run_id), "cancelled");
    }

    #[tokio::test]
    async fn alternative_skill_recovery_swaps_to_the_fallback() {
        struct UseAlternative;
        impl Strategy for UseAlternative {
            fn on_failure(&self, _err: &SkillError, _ctx: &SCtx) -> Decision {
                Decision::AlternativeSkill { skill: "fallback".into() }
            }
        }

        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("primary", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new()
            .script("primary", vec![StepScript::Fail(SkillError::ExecutionFailed("primary is down".into()))])
            .script("fallback", vec![StepScript::Verified])
            .recovery("primary", Arc::new(UseAlternative));

        let summary = orch(journal, events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "done");
        // The journaled skill_name stays the originally-planned one — only the *execution*
        // swapped, matching the plan the user approved.
        assert_eq!(summary.steps[0].skill_name, "primary");
    }

    #[tokio::test]
    async fn retry_with_backoff_eventually_succeeds() {
        struct RetryTwice;
        impl Strategy for RetryTwice {
            fn on_failure(&self, _err: &SkillError, _ctx: &SCtx) -> Decision {
                Decision::Retry { max_attempts: 2, backoff: Backoff::none() }
            }
        }

        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("flaky", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new()
            .script(
                "flaky",
                vec![
                    StepScript::Fail(SkillError::ExecutionFailed("try 1".into())),
                    StepScript::Fail(SkillError::ExecutionFailed("try 2".into())),
                    StepScript::Verified,
                ],
            )
            .recovery("flaky", Arc::new(RetryTwice));

        let summary = orch(journal, events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "done");
    }

    #[tokio::test]
    async fn retry_budget_exhaustion_escalates_to_awaiting_user() {
        struct RetryOnceOnly;
        impl Strategy for RetryOnceOnly {
            fn on_failure(&self, _err: &SkillError, _ctx: &SCtx) -> Decision {
                Decision::Retry { max_attempts: 1, backoff: Backoff::none() }
            }
        }

        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("flaky", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new()
            .script("flaky", vec![StepScript::Fail(SkillError::ExecutionFailed("1".into())), StepScript::Fail(SkillError::ExecutionFailed("2".into()))])
            .recovery("flaky", Arc::new(RetryOnceOnly));

        let summary = orch(journal, events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        // Budget was 1 retry (2 attempts total); the second failure has nowhere left to escalate
        // to except a human.
        assert_eq!(summary.status, "awaiting_user");
    }

    #[tokio::test]
    async fn a_failed_step_aborts_the_run_leaving_later_steps_untouched() {
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("a", serde_json::json!({})), ("b", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new()
            .script("a", vec![StepScript::Fail(SkillError::ExecutionFailed("boom".into()))])
            .script("b", vec![StepScript::Verified]);

        let summary = orch(journal, events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "failed");
        // Only step "a" was attempted — the loop breaks on first failure, matching Phase 10.
        assert_eq!(summary.steps.len(), 1);
    }

    #[tokio::test]
    async fn cancelling_before_a_step_marks_it_cancelled_not_failed() {
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("a", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new().script("a", vec![StepScript::Verified]);
        let cancel = CancelToken::new();
        cancel.cancel("test");

        let summary = orch(journal, events, runner).run(run_id, &cancel).await.unwrap();

        assert_eq!(summary.status, "cancelled");
        assert_eq!(summary.steps[0].status, "cancelled");
    }

    #[tokio::test]
    async fn a_skills_own_recovery_strategy_overrides_the_default() {
        struct AlwaysRetryOnce;
        impl Strategy for AlwaysRetryOnce {
            fn on_failure(&self, _err: &SkillError, _ctx: &SCtx) -> Decision {
                Decision::Retry { max_attempts: 1, backoff: Backoff::none() }
            }
        }

        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("custom", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new()
            .script("custom", vec![StepScript::Fail(SkillError::ExecutionFailed("transient".into())), StepScript::Verified])
            .recovery("custom", Arc::new(AlwaysRetryOnce));

        let summary = orch(journal, events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        // Without the override, ExecutionFailed would Abort on the first attempt (Phase 10's
        // DefaultRecoveryStrategy catch-all) — the custom strategy's Retry is what lets step 2 of
        // the script (Verified) ever run.
        assert_eq!(summary.status, "done");
    }

    #[tokio::test]
    async fn outcome_and_summary_are_journaled_and_emitted() {
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("a", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new().script(
            "a",
            vec![StepScript::Outcome(SkillOutcome { status: OutcomeStatus::Success, human_summary: "did the thing".into(), data: serde_json::Value::Null, effects: vec![], resolved_target_currency: None })],
        );

        orch(journal.clone(), events.clone(), runner).run(run_id, &CancelToken::new()).await.unwrap();

        assert!(journal.step_outcome_json(run_id, 0).unwrap().contains("did the thing"));
        assert!(events.payloads().iter().any(|p| p.human_summary.as_deref() == Some("did the thing")));
    }

    #[tokio::test(start_paused = true)]
    async fn step_deadline_interrupts_a_step_that_never_resolves() {
        // Relies on tokio's paused-clock test runtime auto-advancing virtual time once the only
        // thing blocking progress is a timer — no manual `advance()`/spawn needed. Proves a step
        // that never completes (`StepScript::Hang`) is genuinely interrupted rather than blocking
        // the run forever (the exact Phase 10 gap this milestone closes).
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("stuck", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new().script("stuck", vec![StepScript::Hang]);
        let orchestrator = RunOrchestrator::new(journal.clone(), events, runner).with_deadlines(Some(Duration::from_secs(5)), None);

        let summary = orchestrator.run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "failed");
        assert!(matches!(summary.steps[0].error, Some(SkillError::Timeout(_))));
    }

    #[tokio::test(start_paused = true)]
    async fn run_deadline_cancels_remaining_steps_once_exceeded() {
        struct RetryWithLongBackoff;
        impl Strategy for RetryWithLongBackoff {
            fn on_failure(&self, _err: &SkillError, _ctx: &SCtx) -> Decision {
                Decision::Retry { max_attempts: 1, backoff: Backoff::exponential(Duration::from_secs(10), 1.0) }
            }
        }

        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("a", serde_json::json!({})), ("b", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new()
            .script("a", vec![StepScript::Fail(SkillError::ExecutionFailed("transient".into())), StepScript::Verified])
            .script("b", vec![StepScript::Verified])
            .recovery("a", Arc::new(RetryWithLongBackoff));
        let orchestrator = RunOrchestrator::new(journal.clone(), events, runner).with_deadlines(None, Some(Duration::from_secs(5)));

        // Step "a"'s own 10s backoff sleep pushes elapsed past the 5s run deadline; the deadline
        // check (run before every step) catches it before "b" ever starts.
        let summary = orchestrator.run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "cancelled");
        assert_eq!(summary.steps[0].status, "verified");
        assert_eq!(summary.steps.len(), 2);
        assert_eq!(summary.steps[1].status, "cancelled");
    }

    #[tokio::test]
    async fn with_deadlines_defaults_to_none_and_never_times_out() {
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("a", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new().script("a", vec![StepScript::Verified]);

        // No `.with_deadlines(...)` call at all — identical to Phase 10's never-times-out default.
        let summary = orch(journal, events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "done");
    }

    #[tokio::test]
    async fn replan_decision_pauses_and_marks_eligible_when_all_remaining_steps_are_non_destructive() {
        // 11H: a `Replan` recovery decision, when every remaining planned step (and the failed
        // one) is ReadOnly/Reversible, pauses `awaiting_user` *and* flags `replan_eligible` so
        // `skill_resume("replan")` knows the option is safe to offer.
        struct AlwaysReplan;
        impl Strategy for AlwaysReplan {
            fn on_failure(&self, _err: &SkillError, _ctx: &SCtx) -> Decision {
                Decision::Replan
            }
        }

        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run_with_risk(&[
            ("a", serde_json::json!({}), "Reversible"),
            ("b", serde_json::json!({}), "ReadOnly"),
        ]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new()
            .script("a", vec![StepScript::Fail(SkillError::ExecutionFailed("boom".into()))])
            .recovery("a", Arc::new(AlwaysReplan));

        let summary = orch(journal.clone(), events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "awaiting_user");
        assert_eq!(journal.step_status(run_id, 0), "awaiting_user");
        assert!(journal.step_replan_eligible(run_id, 0));
    }

    #[tokio::test]
    async fn replan_decision_pauses_without_eligibility_when_a_remaining_step_is_destructive() {
        // The guard fails the moment any remaining step (here, "b") is Destructive — the run still
        // pauses awaiting_user (never silently discarded or auto-replanned), but `replan_eligible`
        // stays false, so no replan affordance is offered.
        struct AlwaysReplan;
        impl Strategy for AlwaysReplan {
            fn on_failure(&self, _err: &SkillError, _ctx: &SCtx) -> Decision {
                Decision::Replan
            }
        }

        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run_with_risk(&[
            ("a", serde_json::json!({}), "Reversible"),
            ("b", serde_json::json!({}), "Destructive"),
        ]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new()
            .script("a", vec![StepScript::Fail(SkillError::ExecutionFailed("boom".into()))])
            .recovery("a", Arc::new(AlwaysReplan));

        let summary = orch(journal.clone(), events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "awaiting_user");
        assert_eq!(journal.step_status(run_id, 0), "awaiting_user");
        assert!(!journal.step_replan_eligible(run_id, 0));
    }

    #[tokio::test]
    async fn replan_decision_on_the_last_step_is_eligible_based_on_its_own_risk_alone() {
        // No steps remain after the failed one — the guard degenerates to just the failed step's
        // own risk, and a non-Destructive failed step alone is enough to be eligible.
        struct AlwaysReplan;
        impl Strategy for AlwaysReplan {
            fn on_failure(&self, _err: &SkillError, _ctx: &SCtx) -> Decision {
                Decision::Replan
            }
        }

        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run_with_risk(&[("a", serde_json::json!({}), "ReadOnly")]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new()
            .script("a", vec![StepScript::Fail(SkillError::ExecutionFailed("boom".into()))])
            .recovery("a", Arc::new(AlwaysReplan));

        let summary = orch(journal.clone(), events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        assert_eq!(summary.status, "awaiting_user");
        assert!(journal.step_replan_eligible(run_id, 0));
    }

    #[test]
    fn replace_remaining_with_skips_the_old_tail_and_appends_a_fresh_one() {
        // The `Journal::replace_remaining_with` mechanics `SkillEngine::replan` (11H) relies on:
        // the failed step (seq 0) is left alone, the old un-reached tail (seq 1) is skipped, and
        // the new steps land as a fresh tail continuing the seq numbering.
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("a", serde_json::json!({})), ("b", serde_json::json!({}))]);
        journal.reset_step_to_planned(run_id, 0).unwrap(); // pretend it's the failed/awaiting_user step

        journal.replace_remaining_with(run_id, 0, &[("c".to_string(), serde_json::json!({"x": 1}), "ReadOnly".to_string())]).unwrap();

        assert_eq!(journal.step_status(run_id, 0), "planned"); // untouched
        assert_eq!(journal.step_status(run_id, 1), "skipped"); // old tail abandoned
        assert_eq!(journal.max_seq(run_id), 2);
        assert_eq!(journal.step_skill_name(run_id, 2), "c");
        assert_eq!(journal.step_status(run_id, 2), "planned");
    }

    #[test]
    fn replace_remaining_with_only_skips_planned_steps_never_terminal_ones() {
        // A step already `verified`/`failed`/etc. before the failure point must never be
        // clobbered by a replan — only steps still `planned` (the un-reached tail) are skipped.
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("a", serde_json::json!({})), ("b", serde_json::json!({}))]);
        journal.set_step_status(run_id, 0, "verified", None, None).unwrap();

        journal.replace_remaining_with(run_id, 0, &[("c".to_string(), serde_json::json!({}), "ReadOnly".to_string())]).unwrap();

        assert_eq!(journal.step_status(run_id, 0), "verified");
        assert_eq!(journal.step_status(run_id, 1), "skipped");
    }

    #[test]
    fn run_request_round_trips_and_is_step_replan_eligible_defaults_false() {
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("a", serde_json::json!({}))]);
        journal.set_request(run_id, "organize my downloads folder");

        assert_eq!(journal.run_request(run_id).unwrap().as_deref(), Some("organize my downloads folder"));
        assert!(!journal.is_step_replan_eligible(run_id, 0).unwrap());

        journal.set_step_replan_eligible(run_id, 0, true).unwrap();
        assert!(journal.is_step_replan_eligible(run_id, 0).unwrap());
    }

    #[tokio::test]
    async fn a_run_records_its_execution_id_and_timing() {
        let journal = InMemoryJournal::new();
        let run_id = journal.seed_run(&[("a", serde_json::json!({}))]);
        let events = RecordingEventSink::new();
        let runner = ScriptedStepRunner::new().script("a", vec![StepScript::Verified]);

        orch(journal.clone(), events, runner).run(run_id, &CancelToken::new()).await.unwrap();

        // A fresh UUID was generated and persisted — §10's correlation id.
        let execution_id = journal.run_execution_id(run_id).expect("execution_id recorded");
        assert_eq!(execution_id.len(), 36); // UUID v4 string length, incl. hyphens
        assert!(journal.run_finished_at(run_id).is_some());
        assert!(journal.step_started_at(run_id, 0).is_some());
    }
}
