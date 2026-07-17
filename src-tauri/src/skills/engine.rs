//! `SkillEngine` — journals plans, then executes them step by step. Models `workmode`'s
//! plan/execute split (journal-then-preview-then-execute is the dry-run mechanism) combined with
//! `guidance::GuidanceRegistry`'s at-most-one-active-run discipline. See `docs/skill-engine.md` §7.
//!
//! Deliberate simplification vs. `GuidanceRegistry`: a skill run's lifetime matches the Tauri
//! command call that drives it (no detached background task to join/abort) — a concurrent
//! `skill_cancel` command flips the same shared `CancelToken` the in-flight run already checks
//! between steps, so no `JoinHandle` bookkeeping is needed. Unlike guidance sessions (pure
//! speech/UI state), skill runs have real-world side effects — replacing an in-flight run the way
//! `GuidanceRegistry::replace` replaces a session would be actively dangerous, so a second `run()`
//! while one is active is rejected outright rather than silently superseding it.

use std::sync::Arc;

use rusqlite::params;
use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::coordinate_mapping::CoordinateMapper;
use crate::db::DbState;
use crate::input::InputSynthesizer;
use crate::overlay::OverlayManager;
use crate::world::WorldModel;

use super::capability::{CapabilityInvocation, CapabilityRegistry, SkillStep};
use super::context::SkillContext;
use super::goal_verification::{self, GoalVerification};
use super::metrics::PlannerMetrics;
use super::planner;
use super::registry::SkillRegistry;
use super::result::{SkillError, SkillInput, SkillOutcome};
use super::runtime::{self, CancelToken, Journal as _};

/// Mirrors `workmode::validate::MAX_OPS` — caps blast radius per run.
pub const MAX_STEPS: usize = 500;

/// Plan Optimizer (12E, `docs/intelligent-planner.md` §8) — drops exact-duplicate *adjacent*
/// resolved steps (same skill, identical params). A redundant plan (e.g. the same click twice in
/// a row) wastes an attempt and, for a `Destructive` skill, could double-act. Deliberately
/// adjacent-only, not whole-plan dedup: the same step recurring later, separated by other steps,
/// may be intentional (e.g. re-clicking the same button after an intervening wait is not obviously
/// redundant the way two back-to-back identical actions are). A pure function over
/// `Vec<SkillStep>` rather than inline in `plan_capabilities` so it's directly unit-testable —
/// `plan_capabilities` itself needs a real `AppHandle`/`db()` and can't be cheaply constructed in
/// a unit test (`docs/skill-engine.md` §3).
fn dedup_adjacent_steps(mut steps: Vec<SkillStep>) -> Vec<SkillStep> {
    steps.dedup_by(|a, b| a.skill == b.skill && a.input.0 == b.input.0);
    steps
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunMode {
    /// Journal the plan and execute it immediately.
    Auto,
    /// Journal the plan only; a separate, explicit `run()` call (after user approval) executes it.
    Preview,
}

impl RunMode {
    fn as_db_str(self) -> &'static str {
        match self {
            RunMode::Auto => "auto",
            RunMode::Preview => "preview",
        }
    }

    fn from_db_str(s: &str) -> Self {
        if s == "auto" {
            RunMode::Auto
        } else {
            RunMode::Preview
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StepResult {
    pub seq: i64,
    pub skill_name: String,
    pub status: String,
    pub outcome: Option<SkillOutcome>,
    pub error: Option<SkillError>,
    /// How many recovery attempts this step went through before reaching `status` — 0 means it
    /// succeeded (or failed/paused) on the first try. Persisted in `skill_steps.attempts` (11F);
    /// surfaced here so `get_run` can reconstruct progress after a reload without a live event
    /// stream (§9, 11I).
    pub attempts: u32,
    /// Whether this `awaiting_user` step passed `Replan`'s guard (11H, §5.3) — the frontend only
    /// offers a "replan" affordance (`skill_resume(run_id, "replan")`) when this is true. Always
    /// `false` for any status other than `awaiting_user`.
    pub replan_eligible: bool,
    /// The step's `RiskLevel` (`"ReadOnly"`/`"Reversible"`/`"Destructive"`), from the already-
    /// journaled `skill_steps.risk` column (12F, `docs/intelligent-planner.md` §9) — so a
    /// Preview-mode plan can actually be shown to the user, risk and all, before they approve it,
    /// rather than approving blind. `None` on the live per-step event path
    /// (`runtime::orchestrator`'s own `StepResult` constructions) — deliberately not threaded
    /// through the core execution loop for this; every value the frontend actually needs it for
    /// (informing an *unapproved* plan) is always read via `get_run`, which does populate it.
    pub risk: Option<String>,
}

/// Emitted as a `skill:progress` Tauri event on every run/step state-machine transition — a
/// run-level aggregate, unlike `SkillStepPayload`'s per-step transitions. See
/// `docs/skill-runtime-reliability.md` §9.
#[derive(Debug, Clone, Serialize)]
pub struct SkillProgressPayload {
    pub execution_id: String,
    pub run_id: i64,
    pub state: String,
    pub current_seq: Option<i64>,
    pub current_skill: Option<String>,
    pub total_steps: usize,
    pub completed_steps: usize,
    pub remaining_steps: usize,
    pub elapsed_ms: u64,
    pub retry_count: u32,
    pub waiting_reason: Option<String>,
    pub estimated_fraction: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunSummary {
    pub run_id: i64,
    pub status: String,
    pub steps: Vec<StepResult>,
    /// Holistic, LLM-mediated "does the overall goal look accomplished" check (12H,
    /// `docs/intelligent-planner.md` §11) — distinct from each step's own `Skill::verify()`.
    /// Computed once, only by `SkillEngine::run()` right after a successful ("done") run
    /// finishes — `None` from every other `RunSummary` source (`Journal::get_run`'s plain DB
    /// read, and every non-"done" outcome), since it's advisory and not worth recomputing on
    /// every reload.
    pub goal_verification: Option<GoalVerification>,
}

/// Phase 12.4B — decides whether a run's plan is simple/deterministic enough that the expensive
/// holistic `goal_verification::verify_goal_completion` check (a fresh `world.snapshot()` plus up
/// to two Ollama calls) is redundant on top of the step's own cheap `Skill::verify()`. `true` for
/// an empty plan (`launch_app` resolved to "already frontmost" — nothing was even executed) or a
/// single step whose capability already does its own frontmost-app check (`launch_app`/
/// `focus_window`, both via `platform::frontmost_app_name()` — see `HANDOFF.md`'s app-launch
/// reliability write-up). Deliberately narrow: a `click_element`/`type_text`/`press_key` step
/// (12.4A's own execution fast path) still gets the full holistic check, because confirming a
/// click or keystroke actually landed genuinely requires looking at the screen, unlike confirming
/// an app came to front.
fn plan_is_lightweight_verifiable(steps: &[StepResult]) -> bool {
    match steps {
        [] => true,
        [only] => matches!(only.skill_name.as_str(), "launch_app" | "focus_window"),
        _ => false,
    }
}

/// Emitted as a `skill:step` Tauri event, tagged with `run_id` so the frontend can discard stale
/// events from a run it has already moved past — mirrors `guidance::GuidanceStepPayload`'s
/// `session_id` tagging.
#[derive(Debug, Clone, Serialize)]
pub struct SkillStepPayload {
    pub run_id: i64,
    pub seq: i64,
    pub skill_name: String,
    pub status: String,
    pub human_summary: Option<String>,
    pub error: Option<String>,
}

struct ActiveRun {
    run_id: i64,
    cancel: CancelToken,
}

/// How many `goal → launch_app-only plan` entries `SkillEngine::plan_cache` keeps before clearing
/// itself. The realistic vocabulary of "phrasings that resolve to a pure app launch" is small and
/// bounded (a handful of installed application names, phrased a handful of ways) — a simple cap
/// with clear-on-overflow is more than sufficient; no LRU crate needed for this (12.2H).
const PLAN_CACHE_CAP: usize = 128;

/// The Plan Cache's entire safety boundary (12.2H), pulled out as a pure function so it's directly
/// unit-testable without a live `SkillEngine` (which — like every phase before this one has found —
/// can't be cheaply constructed in a unit test; no fake `AppHandle` for the concrete Tauri runtime
/// type). A plan is cacheable only if it is non-empty and every invocation targets `launch_app` —
/// the one capability provably safe to replay regardless of screen state, since it carries no
/// screen-derived detail and its own feasibility/already-frontmost check always re-runs fresh at
/// resolve time.
fn is_cacheable_plan(invocations: &[CapabilityInvocation]) -> bool {
    !invocations.is_empty() && invocations.iter().all(|i| i.capability == "launch_app")
}

pub struct SkillEngine {
    app: AppHandle,
    ollama: reqwest::Client,
    world: Arc<WorldModel>,
    coordinate_mapper: Arc<CoordinateMapper>,
    overlay: Arc<OverlayManager>,
    input: Arc<dyn InputSynthesizer>,
    registry: Arc<SkillRegistry>,
    capabilities: Arc<CapabilityRegistry>,
    active: tokio::sync::Mutex<Option<ActiveRun>>,
    /// Phase 12.2H: caches a planner-produced `Vec<CapabilityInvocation>` keyed by the (intent-
    /// normalized) goal that produced it, but **only** ever when every invocation in that plan
    /// targets `launch_app` — enforced by `cache_plan_if_safe`, not just a naming convention. Safe
    /// to replay regardless of screen state because a `launch_app` invocation carries no
    /// screen-derived detail, and `LaunchAppCapability::resolve` always re-runs its feasibility/
    /// already-frontmost check fresh at resolve time no matter how old the cached invocation list
    /// is — so caching the *invocations*, never resolved steps, is what makes this safe.
    plan_cache: tokio::sync::Mutex<std::collections::HashMap<String, Vec<CapabilityInvocation>>>,
    /// Phase 12.4B — shared with `commands::skills::PlannerMetricsState` (same `Arc`, constructed
    /// once in `lib.rs`'s `.setup()`) so the verification-skip decision, made here inside `run()`,
    /// can record its own counters at the exact point it's decided, without `run()` needing to
    /// return anything new for the command layer to re-derive the same decision from.
    metrics: Arc<PlannerMetrics>,
}

impl SkillEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        app: AppHandle,
        ollama: reqwest::Client,
        world: Arc<WorldModel>,
        coordinate_mapper: Arc<CoordinateMapper>,
        overlay: Arc<OverlayManager>,
        input: Arc<dyn InputSynthesizer>,
        registry: Arc<SkillRegistry>,
        capabilities: Arc<CapabilityRegistry>,
        metrics: Arc<PlannerMetrics>,
    ) -> Self {
        Self {
            app,
            ollama,
            world,
            coordinate_mapper,
            overlay,
            input,
            registry,
            capabilities,
            active: tokio::sync::Mutex::new(None),
            plan_cache: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            metrics,
        }
    }

    /// Phase 12.2H — a cache hit skips the planner LLM call entirely; the caller still runs the
    /// returned invocations through the normal `run_plan → resolve` path, so feasibility/already-
    /// frontmost checks always happen fresh regardless of cache age.
    pub async fn cached_plan(&self, goal: &str) -> Option<Vec<CapabilityInvocation>> {
        self.plan_cache.lock().await.get(goal).cloned()
    }

    /// Inserts `invocations` under `goal` only if `is_cacheable_plan` accepts it — an explicit
    /// runtime assertion, not just a naming convention, so no future capability can enter this
    /// cache by accident. Clears the whole cache on overflow rather than implementing LRU
    /// eviction — simple, and the cap is generous enough that this should be rare in practice.
    pub async fn cache_plan_if_safe(&self, goal: &str, invocations: &[CapabilityInvocation]) {
        if !is_cacheable_plan(invocations) {
            return;
        }
        let mut cache = self.plan_cache.lock().await;
        if cache.len() >= PLAN_CACHE_CAP {
            cache.clear();
        }
        cache.insert(goal.to_string(), invocations.to_vec());
    }

    pub fn registry(&self) -> &Arc<SkillRegistry> {
        &self.registry
    }

    pub fn capabilities(&self) -> &Arc<CapabilityRegistry> {
        &self.capabilities
    }

    pub fn world(&self) -> &Arc<WorldModel> {
        &self.world
    }

    fn db(&self) -> tauri::State<'_, DbState> {
        self.app.state::<DbState>()
    }

    fn fresh_context(&self, cancel: CancelToken) -> SkillContext {
        SkillContext {
            app: self.app.clone(),
            ollama: self.ollama.clone(),
            world: self.world.clone(),
            coordinate_mapper: self.coordinate_mapper.clone(),
            overlay: self.overlay.clone(),
            input: self.input.clone(),
            cancel,
        }
    }

    /// Journals a single-skill run as one `planned` step. Returns the run id. Does not execute
    /// anything — this is the dry-run, same as `workmode_plan`.
    pub fn plan_single(&self, skill_name: &str, input: SkillInput, request: Option<&str>, mode: RunMode) -> Result<i64, SkillError> {
        let skill = self.registry.get(skill_name).ok_or_else(|| SkillError::Unknown(format!("unknown skill: {skill_name}")))?;
        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute(
            "INSERT INTO skill_runs (kind, request, mode, status) VALUES ('single', ?1, ?2, 'planned')",
            params![request, mode.as_db_str()],
        )
        .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        let run_id = conn.last_insert_rowid();
        let risk = format!("{:?}", skill.metadata().risk);
        let input_json = serde_json::to_string(&input.0).map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute(
            "INSERT INTO skill_steps (run_id, seq, skill_name, input_json, risk, status) VALUES (?1, 0, ?2, ?3, ?4, 'planned')",
            params![run_id, skill_name, input_json, risk],
        )
        .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(run_id)
    }

    /// Resolves each capability invocation (consulting live observation) and journals the
    /// resulting concrete skill steps as a multi-step plan run. Rejects a plan whose resolved
    /// step count exceeds `MAX_STEPS`.
    pub async fn plan_capabilities(&self, invocations: &[CapabilityInvocation], request: Option<&str>, mode: RunMode) -> Result<i64, SkillError> {
        let resolve_start = std::time::Instant::now();
        let mut resolved_steps = Vec::new();
        for invocation in invocations {
            let steps = self.capabilities.resolve(invocation, &self.world).await?;
            resolved_steps.extend(steps);
        }
        let resolve_ms = resolve_start.elapsed().as_millis() as u64;
        let resolved_steps = dedup_adjacent_steps(resolved_steps);
        tracing::info!(resolve_ms, step_count = resolved_steps.len(), "plan_capabilities: resolved");
        if resolved_steps.len() > MAX_STEPS {
            return Err(SkillError::PreconditionFailed(format!("plan exceeds MAX_STEPS ({} > {MAX_STEPS})", resolved_steps.len())));
        }
        for step in &resolved_steps {
            if self.registry.get(&step.skill).is_none() {
                return Err(SkillError::Unknown(format!("capability resolved to unknown skill: {}", step.skill)));
            }
        }

        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute(
            "INSERT INTO skill_runs (kind, request, mode, status) VALUES ('plan', ?1, ?2, 'planned')",
            params![request, mode.as_db_str()],
        )
        .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        let run_id = conn.last_insert_rowid();
        for (seq, step) in resolved_steps.iter().enumerate() {
            let skill = self.registry.get(&step.skill).expect("checked above");
            let risk = format!("{:?}", skill.metadata().risk);
            let input_json = serde_json::to_string(&step.input.0).map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
            conn.execute(
                "INSERT INTO skill_steps (run_id, seq, skill_name, input_json, risk, status) VALUES (?1, ?2, ?3, ?4, ?5, 'planned')",
                params![run_id, seq as i64, step.skill, input_json, risk],
            )
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        }
        Ok(run_id)
    }

    /// Convenience: `plan_single`, then (Auto mode only) `run` immediately. Returns the run id
    /// either way — Preview Mode callers use it to fetch/display the journaled plan before a
    /// separate `run()` call.
    pub async fn run_single(&self, skill_name: &str, input: SkillInput, request: Option<&str>, mode: RunMode) -> Result<i64, SkillError> {
        let run_id = self.plan_single(skill_name, input, request, mode)?;
        if mode == RunMode::Auto {
            self.run(run_id).await?;
        }
        Ok(run_id)
    }

    /// Convenience: `plan_capabilities`, then (Auto mode only) `run` immediately.
    pub async fn run_plan(&self, invocations: Vec<CapabilityInvocation>, request: Option<&str>, mode: RunMode) -> Result<i64, SkillError> {
        let run_id = self.plan_capabilities(&invocations, request, mode).await?;
        if mode == RunMode::Auto {
            self.run(run_id).await?;
        }
        Ok(run_id)
    }

    /// Executes every `planned` step of an already-journaled run, in `seq` order. Rejects a
    /// second concurrent run rather than superseding it (see module docs).
    ///
    /// The actual state machine lives in `runtime::RunOrchestrator` (see `docs/skill-runtime-
    /// reliability.md` §2) — this method only owns the single-active-run bookkeeping (unchanged
    /// from Phase 10) and wires the real, `AppHandle`-backed ports (`DbJournal`, `TauriEventSink`,
    /// `LiveStepRunner`) the orchestrator needs.
    pub async fn run(&self, run_id: i64) -> Result<RunSummary, SkillError> {
        let cancel = {
            let mut guard = self.active.lock().await;
            if guard.is_some() {
                return Err(SkillError::PreconditionFailed("a skill run is already active".into()));
            }
            let cancel = CancelToken::new();
            *guard = Some(ActiveRun { run_id, cancel: cancel.clone() });
            cancel
        };
        let ctx = self.fresh_context(cancel.clone());

        let journal = runtime::DbJournal::new(self.app.clone());
        let events = runtime::TauriEventSink::new(self.app.clone());
        let step_runner = runtime::LiveStepRunner::new(self.registry.clone(), ctx);
        // Deadlines are intentionally not yet configured here — `RunOrchestrator::with_deadlines`
        // defaults to "no deadline" (identical to Phase 10's never-times-out behavior) until a
        // product decision sets real defaults; the mechanism is fully implemented and tested
        // (`docs/skill-runtime-reliability.md` §7).
        let orchestrator = runtime::RunOrchestrator::new(journal, events, step_runner);
        let result = orchestrator.run(run_id, &cancel).await;

        {
            let mut guard = self.active.lock().await;
            guard.take();
        }

        // 12H: goal-level verification, advisory only — never changes `status`, never turns an
        // `Ok` into an `Err`. Only attempted for a genuinely successful run; a failed/cancelled/
        // paused run already has a clear enough signal without asking the model too.
        // 12.4B: skipped entirely for a "lightweight verifiable" plan (see
        // `plan_is_lightweight_verifiable`'s own doc comment) — its step(s) already confirmed
        // themselves cheaply, so a second, expensive holistic check adds latency with no new
        // signal. `goal_verification` stays `None` on this path, the same value it already takes
        // on a snapshot failure — a caller-visible value the frontend already handles.
        match result {
            Ok(mut summary) if summary.status == "done" => {
                if plan_is_lightweight_verifiable(&summary.steps) {
                    self.metrics.record_verification_skipped();
                    tracing::info!(run_id, "run: goal verification skipped (lightweight deterministic plan)");
                    return Ok(summary);
                }
                self.metrics.record_verification_run();
                let journal = runtime::DbJournal::new(self.app.clone());
                if let Ok(Some(request)) = journal.run_request(run_id) {
                    let goal_verify_start = std::time::Instant::now();
                    summary.goal_verification = goal_verification::verify_goal_completion(&request, &self.ollama, crate::commands::chat::DEFAULT_MODEL, &self.world).await;
                    tracing::info!(run_id, goal_verify_ms = goal_verify_start.elapsed().as_millis() as u64, "run: goal verification finished");
                }
                Ok(summary)
            }
            other => other,
        }
    }

    /// Flags the active run (if it matches `run_id`) for cooperative cancellation, checked
    /// between steps. Returns whether a matching active run was found.
    pub async fn cancel(&self, run_id: i64) -> bool {
        let guard = self.active.lock().await;
        match guard.as_ref() {
            Some(active) if active.run_id == run_id => {
                active.cancel.cancel("user requested cancellation");
                true
            }
            _ => false,
        }
    }

    /// Delegates to `runtime::DbJournal` — kept as a `SkillEngine` method since every existing
    /// caller (`commands/skills.rs`) already calls `engine.get_run(...)`.
    pub fn get_run(&self, run_id: i64) -> Result<RunSummary, SkillError> {
        runtime::DbJournal::new(self.app.clone()).get_run(run_id)
    }

    /// Resumes a run paused in `awaiting_user` — the only way out of that state (§5.2 of
    /// `docs/skill-runtime-reliability.md`). `Continue` resets the paused step back to `planned`
    /// and re-enters `run()`, which picks it up (and any later steps that were still `planned`)
    /// exactly where it left off; `Cancel`/`Fail` mark the step and run terminal without
    /// re-attempting anything; `Replan` (11H, §5.3) is the one path that does new work before
    /// re-entering `run()` — see `replan`.
    pub async fn resume(&self, run_id: i64, decision: ResumeDecision) -> Result<RunSummary, SkillError> {
        let journal = runtime::DbJournal::new(self.app.clone());
        let seq = journal.awaiting_user_step(run_id)?.ok_or_else(|| SkillError::PreconditionFailed("run is not awaiting user input".into()))?;
        match decision {
            ResumeDecision::Cancel => {
                journal.set_step_status(run_id, seq, "cancelled", None, None)?;
                journal.set_run_status(run_id, "cancelled")?;
                journal.get_run(run_id)
            }
            ResumeDecision::Fail => {
                journal.set_step_status(run_id, seq, "failed", None, Some("user chose to fail the run"))?;
                journal.set_run_status(run_id, "failed")?;
                journal.get_run(run_id)
            }
            ResumeDecision::Continue => {
                journal.reset_step_to_planned(run_id, seq)?;
                self.run(run_id).await
            }
            ResumeDecision::Replan => {
                self.replan(&journal, run_id, seq).await?;
                self.run(run_id).await
            }
        }
    }

    /// The `Replan` mechanism (11H, §5.3, "mechanism"): re-checks the orchestrator's guard flag
    /// server-side (never trusts the caller just because they asked), re-invokes `planner::plan`
    /// with the original request plus the failure as context, resolves the new capability
    /// invocations through the same `CapabilityRegistry` path `plan_capabilities` uses, and
    /// journals the result as a fresh tail via `Journal::replace_remaining_with`. The failed step
    /// itself (`seq`, still `awaiting_user`) is left untouched as the historical record of what
    /// failed — only steps after it are ever replaced.
    async fn replan(&self, journal: &runtime::DbJournal, run_id: i64, seq: i64) -> Result<(), SkillError> {
        if !journal.is_step_replan_eligible(run_id, seq)? {
            return Err(SkillError::PreconditionFailed("this run's paused step did not pass the replan guard (a remaining step is Destructive)".into()));
        }
        let run = journal.get_run(run_id)?;
        let failed_step = run.steps.iter().find(|s| s.seq == seq);
        let failure_reason = failed_step.and_then(|s| s.error.as_ref()).map(|e| e.to_string()).unwrap_or_else(|| "the step failed".to_string());
        let original_request = journal.run_request(run_id)?.unwrap_or_default();
        let augmented_request = format!(
            "{original_request}\n\nA previous attempt at this task failed at the step \"{}\": {failure_reason}. \
             Produce a revised plan, starting from this point, that avoids repeating this failure.",
            failed_step.map(|s| s.skill_name.as_str()).unwrap_or("unknown")
        );

        // No intent-derived categories available on the replan path (12.2C) — `&[]` shows the
        // full, unfiltered vocabulary, exactly today's pre-12.2 behavior.
        let outcome = planner::plan(&augmented_request, &self.ollama, crate::commands::chat::DEFAULT_MODEL, &self.capabilities, &self.world, &[]).await?;
        let invocations = match outcome {
            planner::PlanOutcome::Steps(invocations) => invocations,
            // Phase 12.1: a replan that comes back "unsupported" cannot proceed — there is no
            // resolved-steps path to build. Reported as a plain execution failure, matching
            // `replan`'s existing "produced no steps"/precondition failure handling below.
            planner::PlanOutcome::Unsupported { reason, .. } => {
                return Err(SkillError::ExecutionFailed(format!("replan found no capability that can recover from this failure: {reason}")));
            }
        };
        let mut resolved_steps = Vec::new();
        for invocation in &invocations {
            let steps = self.capabilities.resolve(invocation, &self.world).await?;
            resolved_steps.extend(steps);
        }
        if resolved_steps.is_empty() {
            return Err(SkillError::ExecutionFailed("replan produced no steps".into()));
        }
        let mut with_risk = Vec::with_capacity(resolved_steps.len());
        for step in &resolved_steps {
            let skill = self.registry.get(&step.skill).ok_or_else(|| SkillError::Unknown(format!("replanned capability resolved to unknown skill: {}", step.skill)))?;
            let risk = format!("{:?}", skill.metadata().risk);
            with_risk.push((step.skill.clone(), step.input.0.clone(), risk));
        }
        journal.replace_remaining_with(run_id, seq, &with_risk)
    }
}

/// The four ways a user can respond to a run paused `awaiting_user`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeDecision {
    Continue,
    Cancel,
    Fail,
    /// Only valid when the paused step's `replan_eligible` flag is set (11H) — re-invokes the
    /// planner with the failure as context instead of blindly retrying or giving up.
    Replan,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_mode_db_string_round_trips() {
        assert_eq!(RunMode::from_db_str(RunMode::Auto.as_db_str()), RunMode::Auto);
        assert_eq!(RunMode::from_db_str(RunMode::Preview.as_db_str()), RunMode::Preview);
    }

    #[test]
    fn unrecognized_db_string_falls_back_to_preview() {
        // Preview is the conservative default — an unrecognized/corrupt `mode` column value
        // must never be silently treated as Auto (which would execute immediately).
        assert_eq!(RunMode::from_db_str("garbage"), RunMode::Preview);
    }

    // ==== is_cacheable_plan (Phase 12.2H) ====

    fn invocation(capability: &str) -> CapabilityInvocation {
        CapabilityInvocation { capability: capability.to_string(), params: serde_json::json!({}) }
    }

    #[test]
    fn is_cacheable_plan_accepts_a_pure_launch_app_plan() {
        assert!(is_cacheable_plan(&[invocation("launch_app")]));
    }

    #[test]
    fn is_cacheable_plan_rejects_a_plan_containing_any_non_launch_app_step() {
        assert!(!is_cacheable_plan(&[invocation("launch_app"), invocation("click_element")]));
        assert!(!is_cacheable_plan(&[invocation("organize_folder")]));
    }

    #[test]
    fn is_cacheable_plan_rejects_an_empty_plan() {
        assert!(!is_cacheable_plan(&[]));
    }

    // ==== plan_is_lightweight_verifiable (Phase 12.4B) ====

    fn step_result(skill_name: &str) -> StepResult {
        StepResult {
            seq: 1,
            skill_name: skill_name.to_string(),
            status: "done".to_string(),
            outcome: None,
            error: None,
            attempts: 0,
            replan_eligible: false,
            risk: None,
        }
    }

    #[test]
    fn plan_is_lightweight_verifiable_for_an_empty_plan() {
        // `launch_app` resolved to "already frontmost" — nothing was even executed.
        assert!(plan_is_lightweight_verifiable(&[]));
    }

    #[test]
    fn plan_is_lightweight_verifiable_for_a_single_launch_app_or_focus_window_step() {
        assert!(plan_is_lightweight_verifiable(&[step_result("launch_app")]));
        assert!(plan_is_lightweight_verifiable(&[step_result("focus_window")]));
    }

    #[test]
    fn plan_is_not_lightweight_verifiable_for_a_single_step_of_any_other_capability() {
        // click_element/type_text/press_key genuinely need a look at the screen to confirm —
        // unlike launch_app/focus_window, they have no cheap frontmost-app check standing in.
        assert!(!plan_is_lightweight_verifiable(&[step_result("click_element")]));
        assert!(!plan_is_lightweight_verifiable(&[step_result("type_text")]));
        assert!(!plan_is_lightweight_verifiable(&[step_result("organize_folder")]));
    }

    #[test]
    fn plan_is_not_lightweight_verifiable_for_a_multi_step_plan() {
        assert!(!plan_is_lightweight_verifiable(&[step_result("launch_app"), step_result("focus_window")]));
    }

    // ==== dedup_adjacent_steps (12E) ====

    fn step(skill: &str, value: i64) -> SkillStep {
        SkillStep::new(skill, serde_json::json!({ "x": value }))
    }

    #[test]
    fn dedup_adjacent_steps_drops_a_consecutive_exact_duplicate() {
        let steps = vec![step("click_element", 1), step("click_element", 1)];
        let deduped = dedup_adjacent_steps(steps);
        assert_eq!(deduped.len(), 1);
    }

    #[test]
    fn dedup_adjacent_steps_keeps_non_adjacent_duplicates() {
        let steps = vec![step("click_element", 1), step("type_text", 2), step("click_element", 1)];
        let deduped = dedup_adjacent_steps(steps);
        assert_eq!(deduped.len(), 3, "the same step recurring later, separated by another step, is not adjacent-redundant");
    }

    #[test]
    fn dedup_adjacent_steps_keeps_steps_with_different_params() {
        let steps = vec![step("click_element", 1), step("click_element", 2)];
        let deduped = dedup_adjacent_steps(steps);
        assert_eq!(deduped.len(), 2);
    }

    #[test]
    fn dedup_adjacent_steps_keeps_steps_with_different_skills_but_identical_params() {
        let steps = vec![step("click_element", 1), step("type_text", 1)];
        let deduped = dedup_adjacent_steps(steps);
        assert_eq!(deduped.len(), 2);
    }

    #[test]
    fn dedup_adjacent_steps_collapses_a_longer_consecutive_run() {
        let steps = vec![step("click_element", 1), step("click_element", 1), step("click_element", 1), step("type_text", 2)];
        let deduped = dedup_adjacent_steps(steps);
        assert_eq!(deduped.len(), 2);
    }
}
