//! Phase 9E+9F: the automatic guidance *execution* layer — consumes
//! `live_share::LiveShareGuidanceDecisionEngine`'s completed [`GuidanceDecision`]s (Phase 9D) and,
//! for each one it accepts, actually shows the guidance to the user: resolving a `Guide` target
//! through the existing (Phase 8) resolve→coordinate-map→overlay pipeline, speaking the instruction
//! exactly once, and handling the terminal `Complete`/`Fail` decisions by clearing the overlay,
//! speaking a completion/failure message, and closing the loop — calling back (detached) into the
//! session controller so the whole automatic pipeline actually stops once the goal is reached.
//! Publishes a metadata-plus-outcome [`GuidanceExecution`] record on a watch channel, exactly like
//! every previous phase.
//!
//! **Why this is "9E+9F" in one module, not two**: the audit behind this phase found that most of
//! what the brief called "9F adaptive reasoning" already happens for free, because 9B/9C/9D never
//! stop running while a session is `Active` — every new stable screen already produces a fresh
//! reasoning cycle and a fresh LLM decision, with the previous instruction already threaded into the
//! prompt (see `guidance_decision_engine`'s own `last_instruction` threading). What was actually
//! missing was thin: (1) nothing stopped the pipeline once `Complete`/`Fail` was reached — this
//! module's terminal handling fixes that; (2) nothing prevented re-speaking an identical instruction
//! if the LLM re-issues the same `Guide{target,instruction}` on a reconfirmed screen — this module's
//! `throttled` field and skip-on-repeat logic fixes that; (3) there was no step-lifecycle record to
//! inspect — this module publishes one. None of that needed a second reasoning engine or a second
//! observation system, so it lives here, as the executor's own richer presentation logic, rather
//! than as an invented separate subsystem with little independent substance of its own.
//!
//! **Ownership**: lives in `live_share::` (never `commands::`) — mirrors
//! `guidance_decision_engine.rs`'s dependency discipline exactly. Constructed and driven entirely by
//! `commands::live_share_session::LiveShareSessionController`, as the fourth and final subsystem,
//! downstream of the decision engine.
//!
//! **Why this module never names `AppHandle`/`SpeechState`/`CoordinateMapper`/`OverlayManager`**: all
//! of those are `commands::`-adjacent or Tauri-runtime concerns. The actual "resolve + show overlay +
//! speak + tell the frontend" work is injected as caller-supplied async closures
//! ([`PerformGuidanceExecution`], [`PerformTerminalGuidance`]) built once by the command layer per
//! session start — the exact same boundary-crossing pattern `PerformVisualContext`/
//! `PerformGuidanceDecision` already use. This keeps this module's own test suite fully isolated (no
//! Ollama/AX/overlay/TTS harness needed).
//!
//! **Currency model** — identical discipline to `LiveShareGuidanceDecisionEngine` (see that module's
//! own docs for the full deadlock rationale): a running generation's own currency check
//! (`try_commit`) reads a single lock-free `AtomicU64` (`current_generation`), never re-acquiring
//! `inner`'s mutex.
//!
//! **Screen currency (9E.4) and overlay lifecycle (9F.6) need no new mechanism.** A `GuidanceDecision`
//! for a superseded screen never reaches `Completed` classification in the first place (9C/9D's own
//! dedup/currency already gate that); if a newer decision arrives while one is executing, the
//! existing single-flight+latest-wins discipline (below) handles it exactly like 9C/9D — the
//! in-flight call is allowed to finish (not preemptively aborted, matching precedent), and
//! `try_commit`'s generation check silently drops a result if the session has since been
//! superseded/stopped. And `OverlayManager::show()` already unconditionally supersedes whatever
//! highlight was showing (Phase 8), so a new Guide's resolve naturally replaces the old overlay the
//! moment it completes — no explicit "hide A before showing B" step is needed here.
use super::guidance_decision_engine::{GuidanceDecision, GuidanceDecisionStatus, GuidanceOutcome};
use serde::Serialize;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, Mutex as AsyncMutex, Notify};

/// How long `start`/`stop_if_session` will wait for a cancelled executor generation to actually
/// exit before aborting it outright — the same bounded-shutdown pattern
/// `LiveShareGuidanceDecisionEngine`/`LiveShareReasoningPlanner` use.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// `current_generation`'s sentinel meaning "no generation is currently installed" — `0` is safe
/// because real generations always start at `1`.
const NO_GENERATION: u64 = 0;

/// One "present this guidance" request for a `Guide` decision — bundled together (resolve, map,
/// show overlay, speak, emit the frontend event) as a single atomic operation built by the command
/// layer, which is what gives "one Guide decision → one spoken instruction" for free: single-flight
/// coalescing already prevents this from ever being called concurrently or more than once for the
/// same accepted decision.
pub struct GuidanceExecutionRequest {
    pub target: String,
    pub instruction: String,
}

/// Built in the command layer (the only place `GuidanceTarget`/`CoordinateMapper`/`OverlayManager`/
/// `AppHandle`/`SpeechState` may be named). Called at most once per accepted, non-throttled `Guide`
/// decision. Must resolve `target` fresh via the existing `perform_visual_guidance_request` pipeline
/// (never a duplicate resolve/overlay implementation), reading `VisionRouting` fresh from SQLite on
/// every call (Phase 8C.6 principle).
///
/// `Ok(outcome)` means resolution completed (Resolved/NoMatch/Ambiguous all count — mirrors 9C's own
/// "any resolution outcome counts as completed" precedent). `Err(())` means a genuine per-decision
/// failure (vision unavailable, AX failed, session no longer current, geometry failed) — non-fatal,
/// never escalated to session failure.
pub type PerformGuidanceExecution =
    Arc<dyn Fn(GuidanceExecutionRequest) -> Pin<Box<dyn Future<Output = Result<ExecutionOutcome, ()>> + Send>> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ExecutionOutcome {
    Resolved { overlay_presented: bool },
    NoMatch,
    Ambiguous,
}

/// Which terminal message `PerformTerminalGuidance` should speak/emit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalKind {
    GoalComplete,
    GoalFailed,
}

/// Built in the command layer. Called at most once per accepted `Complete`/`Fail` decision. Must
/// clear the overlay as its own first action (do not wait for session teardown to eventually get to
/// it), speak a templated completion/failure message built from the session's own goal text, and
/// emit the existing `guidance:step` event with `status: "task_complete"`/`"error"` — the same event
/// `guidance::run_guidance_loop` already used, so the frontend needs zero changes.
pub type PerformTerminalGuidance = Arc<dyn Fn(TerminalKind) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Monotonic, overflow-checked, never reused — identical discipline to
/// `guidance_decision_engine::allocate_id`.
fn allocate_id(counter: &AtomicU64) -> Option<u64> {
    let mut current = counter.load(Ordering::SeqCst);
    loop {
        let next = current.checked_add(1)?;
        match counter.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return Some(next),
            Err(actual) => current = actual,
        }
    }
}

/// Lifecycle status of one guidance execution — this executor's OWN processing lifecycle, never to
/// be confused with `GuidanceOutcome::Fail` (the LLM's own verdict, carried unchanged in the
/// `outcome` field alongside this `status`). `Failed` here specifically means "the resolve/overlay
/// attempt for a `Guide` decision itself failed" — deliberately still published (not silently
/// skipped like `guidance_decision_engine`'s own per-cycle LLM failure) because there is no
/// `GuidanceOutcome::Fail`-shaped ambiguity to avoid: `outcome` stays `Guide{..}` here, so a
/// `status: Failed` alongside it unambiguously means "the presentation attempt failed," useful for
/// both tests and any future consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GuidanceExecutionStatus {
    Planned,
    Executing,
    Completed,
    Cancelled,
    Failed,
}

/// The published record of one *processed* guidance decision — never published for
/// rejected/coalesced-away decisions or a superseded/discarded late commit (see `try_commit`).
/// `guidance_execution_id` is this layer's own independent identity, distinct from
/// `guidance_decision_id`/`reasoning_cycle_id`/`screen_observation_id` (all carried through for
/// provenance/correlation only). Metadata-plus-outcome only — safe to log, safe to hold in
/// application state indefinitely.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GuidanceExecution {
    pub session_id: String,
    pub guidance_execution_id: u64,
    pub guidance_decision_id: u64,
    pub reasoning_cycle_id: u64,
    pub screen_observation_id: u64,
    pub outcome: GuidanceOutcome,
    pub status: GuidanceExecutionStatus,
    /// 9F: true when this `Guide` repeats the immediately-previous *actually presented* Guide's
    /// exact `target`+`instruction` (the screen was reconfirmed with no real progress) — voice and
    /// overlay were skipped for this one. Always `false` for a genuinely new
    /// `Guide`/`Ignore`/`Wait`/`Complete`/`Fail`.
    pub throttled: bool,
    /// `Some(..)` only for an actually-attempted (non-throttled) `Guide` resolve; `None` for
    /// `Ignore`/`Wait`/`Complete`/`Fail`/throttled `Guide`/a failed resolve.
    pub resolution: Option<ExecutionOutcome>,
}

struct ActiveExecutor {
    session_id: String,
    generation: u64,
    stop_notify: Arc<Notify>,
    handle: tauri::async_runtime::JoinHandle<()>,
}

/// Owns at most one running guidance-executor generation and the latest published
/// [`GuidanceExecution`] (or `None`). See the module docs for the currency/locking discipline —
/// identical shape to `live_share::LiveShareGuidanceDecisionEngine`, deliberately not reinvented.
pub struct LiveShareGuidanceExecutor {
    inner: AsyncMutex<Option<ActiveExecutor>>,
    current_generation: AtomicU64,
    next_generation: AtomicU64,
    next_guidance_execution_id: AtomicU64,
    latest_tx: watch::Sender<Option<GuidanceExecution>>,
    latest_rx: watch::Receiver<Option<GuidanceExecution>>,
}

impl LiveShareGuidanceExecutor {
    pub fn new() -> Self {
        let (latest_tx, latest_rx) = watch::channel(None);
        Self { inner: AsyncMutex::new(None), current_generation: AtomicU64::new(NO_GENERATION), next_generation: AtomicU64::new(0), next_guidance_execution_id: AtomicU64::new(0), latest_tx, latest_rx }
    }

    /// Never a Tauri event — internal Rust-to-Rust orchestration is authoritative. A fresh
    /// subscriber may immediately observe whatever the latest committed execution already is.
    pub fn subscribe(&self) -> watch::Receiver<Option<GuidanceExecution>> {
        self.latest_rx.clone()
    }

    /// Starts a fresh executor generation for `session_id`, atomically replacing whatever
    /// generation was previously running — mirrors `LiveShareGuidanceDecisionEngine::start`'s exact
    /// discipline. `on_infrastructure_failure` fires at most once, detached, only for a genuinely
    /// unexpected failure (`guidance_execution_id` exhaustion, or the upstream decision channel
    /// closing) — never for ordinary cancellation or a per-decision `PerformGuidanceExecution`
    /// failure. `on_goal_reached`/`on_goal_failed` fire at most once, detached, when a `Complete`/
    /// `Fail` decision is actually executed — detaching is what lets the caller safely call back
    /// into `complete_session`/`fail_session` (which itself calls `stop_if_session` on *this*
    /// executor) without the executor's own task ever awaiting its own join.
    #[allow(clippy::too_many_arguments)]
    pub async fn start<G, GFut, G2, G2Fut, G3, G3Fut>(
        self: &Arc<Self>,
        session_id: String,
        decision_rx: watch::Receiver<Option<GuidanceDecision>>,
        perform_execution: PerformGuidanceExecution,
        perform_terminal: PerformTerminalGuidance,
        on_infrastructure_failure: G,
        on_goal_reached: G2,
        on_goal_failed: G3,
    ) where
        G: FnOnce() -> GFut + Send + 'static,
        GFut: Future<Output = ()> + Send + 'static,
        G2: FnOnce() -> G2Fut + Send + 'static,
        G2Fut: Future<Output = ()> + Send + 'static,
        G3: FnOnce() -> G3Fut + Send + 'static,
        G3Fut: Future<Output = ()> + Send + 'static,
    {
        self.start_inner(session_id, decision_rx, perform_execution, perform_terminal, on_infrastructure_failure, on_goal_reached, on_goal_failed, None).await;
    }

    /// `commit_barrier` is a private, always-present (never `#[cfg(test)]`-gated) parameter: `None`
    /// in every production call path, `Some(..)` only from `start_with_commit_barrier` below.
    #[allow(clippy::too_many_arguments)]
    async fn start_inner<G, GFut, G2, G2Fut, G3, G3Fut>(
        self: &Arc<Self>,
        session_id: String,
        decision_rx: watch::Receiver<Option<GuidanceDecision>>,
        perform_execution: PerformGuidanceExecution,
        perform_terminal: PerformTerminalGuidance,
        on_infrastructure_failure: G,
        on_goal_reached: G2,
        on_goal_failed: G3,
        commit_barrier: Option<Arc<tokio::sync::Barrier>>,
    ) where
        G: FnOnce() -> GFut + Send + 'static,
        GFut: Future<Output = ()> + Send + 'static,
        G2: FnOnce() -> G2Fut + Send + 'static,
        G2Fut: Future<Output = ()> + Send + 'static,
        G3: FnOnce() -> G3Fut + Send + 'static,
        G3Fut: Future<Output = ()> + Send + 'static,
    {
        let generation = self.next_generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.current_generation.store(generation, Ordering::SeqCst);
        let _ = self.latest_tx.send(None);

        let mut guard = self.inner.lock().await;
        if let Some(active) = guard.take() {
            stop_and_join(active).await;
        }

        let stop_notify = Arc::new(Notify::new());
        let owner = self.clone();
        let sid = session_id.clone();
        let handle = tauri::async_runtime::spawn(run_execution_loop(
            owner,
            generation,
            sid,
            decision_rx,
            stop_notify.clone(),
            perform_execution,
            perform_terminal,
            on_infrastructure_failure,
            on_goal_reached,
            on_goal_failed,
            commit_barrier,
        ));

        *guard = Some(ActiveExecutor { session_id, generation, stop_notify, handle });
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    async fn start_with_commit_barrier<G, GFut, G2, G2Fut, G3, G3Fut>(
        self: &Arc<Self>,
        session_id: String,
        decision_rx: watch::Receiver<Option<GuidanceDecision>>,
        perform_execution: PerformGuidanceExecution,
        perform_terminal: PerformTerminalGuidance,
        on_infrastructure_failure: G,
        on_goal_reached: G2,
        on_goal_failed: G3,
        barrier: Arc<tokio::sync::Barrier>,
    ) where
        G: FnOnce() -> GFut + Send + 'static,
        GFut: Future<Output = ()> + Send + 'static,
        G2: FnOnce() -> G2Fut + Send + 'static,
        G2Fut: Future<Output = ()> + Send + 'static,
        G3: FnOnce() -> G3Fut + Send + 'static,
        G3Fut: Future<Output = ()> + Send + 'static,
    {
        self.start_inner(session_id, decision_rx, perform_execution, perform_terminal, on_infrastructure_failure, on_goal_reached, on_goal_failed, Some(barrier)).await;
    }

    /// Stops the executor only if it's still running for `session_id` — matches
    /// `LiveShareGuidanceDecisionEngine::stop_if_session`'s own ownership-guard discipline.
    pub async fn stop_if_session(&self, session_id: &str) {
        let mut guard = self.inner.lock().await;
        if !guard.as_ref().is_some_and(|a| a.session_id == session_id) {
            return;
        }
        self.current_generation.store(NO_GENERATION, Ordering::SeqCst);
        if let Some(active) = guard.take() {
            stop_and_join(active).await;
        }
        let _ = self.latest_tx.send(None);
    }

    /// Lock-free currency check + commit. Returns whether `generation` was still current.
    fn try_commit(&self, generation: u64, execution: GuidanceExecution) -> bool {
        if self.current_generation.load(Ordering::SeqCst) != generation {
            return false;
        }
        let _ = self.latest_tx.send(Some(execution));
        true
    }

    #[cfg(test)]
    fn is_running(&self) -> bool {
        self.current_generation.load(Ordering::SeqCst) != NO_GENERATION
    }
}

impl Default for LiveShareGuidanceExecutor {
    fn default() -> Self {
        Self::new()
    }
}

async fn stop_and_join(active: ActiveExecutor) {
    let sid = active.session_id.clone();
    active.stop_notify.notify_one();
    let mut handle = active.handle;
    tokio::select! {
        res = &mut handle => {
            match res {
                Ok(()) => eprintln!("live_share_guidance_executor stopped session_id={sid}"),
                Err(e) => eprintln!("live_share_guidance_executor join error session_id={sid} error={e}"),
            }
        }
        _ = tokio::time::sleep(STOP_TIMEOUT) => {
            handle.abort();
            eprintln!("live_share_guidance_executor stop timed out after {STOP_TIMEOUT:?}, aborted session_id={sid}");
        }
    }
}

/// Pure accept/reject gate — independently unit-testable. Mirrors
/// `guidance_decision_engine::classify_cycle` exactly, just against `GuidanceDecision`/
/// `guidance_decision_id`.
fn classify_decision(decision: &GuidanceDecision, expected_session_id: &str, baseline_guidance_decision_id: Option<u64>, last_accepted_guidance_decision_id: Option<u64>) -> bool {
    if decision.session_id != expected_session_id {
        return false;
    }
    if decision.status != GuidanceDecisionStatus::Completed {
        return false;
    }
    if decision.outcome.is_none() {
        return false;
    }
    if Some(decision.guidance_decision_id) == baseline_guidance_decision_id && last_accepted_guidance_decision_id.is_none() {
        return false;
    }
    if Some(decision.guidance_decision_id) == last_accepted_guidance_decision_id {
        return false;
    }
    true
}

/// The terminal result of one in-flight decision's execution.
struct ExecutionResult {
    guidance_execution_id: u64,
    guidance_decision_id: u64,
    reasoning_cycle_id: u64,
    screen_observation_id: u64,
    outcome: GuidanceOutcome,
    status: GuidanceExecutionStatus,
    throttled: bool,
    resolution: Option<ExecutionOutcome>,
}

type InFlight = Pin<Box<dyn Future<Output = ExecutionResult> + Send>>;

async fn drive(in_flight: &mut Option<InFlight>) -> ExecutionResult {
    match in_flight {
        Some(fut) => fut.await,
        None => std::future::pending().await,
    }
}

/// Allocates a `guidance_execution_id` (only ever here) and installs the in-flight future for
/// `decision`. Publishes `Planned` then `Executing` before any real work starts (best-effort
/// intermediate publications, same rationale as `guidance_decision_engine::start_decision`). Branches
/// by `decision.outcome`:
/// - `Ignore`/`Wait`: no closure call, resolves immediately to `Completed`.
/// - `Guide{target,instruction}`: if it repeats `last_presented` verbatim, resolves immediately to
///   `Completed{throttled:true}` with no closure call (9F.5's no-spam guarantee); otherwise calls
///   `perform_execution` once.
/// - `Complete`/`Fail`: calls `perform_terminal` once (which must clear the overlay as its own first
///   action) — the detached `on_goal_reached`/`on_goal_failed` escalation happens in
///   `run_execution_loop` itself, only after this result successfully commits (so a session that was
///   *already* superseded before this terminal decision finished executing never tears down the
///   session that superseded it).
#[allow(clippy::too_many_arguments)]
fn start_execution(
    session_id: &str,
    decision: GuidanceDecision,
    perform_execution: &PerformGuidanceExecution,
    perform_terminal: &PerformTerminalGuidance,
    last_accepted: &mut Option<u64>,
    last_presented: &Option<(String, String)>,
    in_flight: &mut Option<InFlight>,
    next_id: &AtomicU64,
) -> Result<(), ()> {
    let _ = session_id;
    let guidance_execution_id = allocate_id(next_id).ok_or(())?;
    *last_accepted = Some(decision.guidance_decision_id);
    let outcome = decision.outcome.expect("classify_decision only accepts Some(outcome)");
    let guidance_decision_id = decision.guidance_decision_id;
    let reasoning_cycle_id = decision.reasoning_cycle_id;
    let screen_observation_id = decision.screen_observation_id;

    match outcome {
        GuidanceOutcome::Ignore | GuidanceOutcome::Wait => {
            *in_flight = Some(Box::pin(async move {
                ExecutionResult { guidance_execution_id, guidance_decision_id, reasoning_cycle_id, screen_observation_id, outcome, status: GuidanceExecutionStatus::Completed, throttled: false, resolution: None }
            }));
        }
        GuidanceOutcome::Guide { ref target, ref instruction } => {
            if last_presented.as_ref().is_some_and(|(t, i)| t == target && i == instruction) {
                *in_flight = Some(Box::pin(async move {
                    ExecutionResult { guidance_execution_id, guidance_decision_id, reasoning_cycle_id, screen_observation_id, outcome, status: GuidanceExecutionStatus::Completed, throttled: true, resolution: None }
                }));
            } else {
                let perform = perform_execution.clone();
                let request = GuidanceExecutionRequest { target: target.clone(), instruction: instruction.clone() };
                *in_flight = Some(Box::pin(async move {
                    let result = perform(request).await;
                    let (status, resolution) = match result {
                        Ok(resolved) => (GuidanceExecutionStatus::Completed, Some(resolved)),
                        Err(()) => (GuidanceExecutionStatus::Failed, None),
                    };
                    ExecutionResult { guidance_execution_id, guidance_decision_id, reasoning_cycle_id, screen_observation_id, outcome, status, throttled: false, resolution }
                }));
            }
        }
        GuidanceOutcome::Complete | GuidanceOutcome::Fail => {
            let terminal_kind = if matches!(outcome, GuidanceOutcome::Complete) { TerminalKind::GoalComplete } else { TerminalKind::GoalFailed };
            let perform = perform_terminal.clone();
            *in_flight = Some(Box::pin(async move {
                perform(terminal_kind).await;
                ExecutionResult { guidance_execution_id, guidance_decision_id, reasoning_cycle_id, screen_observation_id, outcome, status: GuidanceExecutionStatus::Completed, throttled: false, resolution: None }
            }));
        }
    }
    Ok(())
}

/// Event-driven only: waits on `decision_rx.changed()`, the in-flight execution future (if any), and
/// `stop_notify.notified()` — no polling, no timer. `biased` ordering + the `try_commit` currency
/// re-check give the same Required Race guarantees as `guidance_decision_engine::run_decision_loop`.
/// Single-flight: while an execution is in flight, further accepted decisions only ever replace
/// `pending_latest` (bounded to one).
#[allow(clippy::too_many_arguments)]
async fn run_execution_loop<G, GFut, G2, G2Fut, G3, G3Fut>(
    owner: Arc<LiveShareGuidanceExecutor>,
    generation: u64,
    session_id: String,
    mut decision_rx: watch::Receiver<Option<GuidanceDecision>>,
    stop_notify: Arc<Notify>,
    perform_execution: PerformGuidanceExecution,
    perform_terminal: PerformTerminalGuidance,
    on_infrastructure_failure: G,
    on_goal_reached: G2,
    on_goal_failed: G3,
    commit_barrier: Option<Arc<tokio::sync::Barrier>>,
) where
    G: FnOnce() -> GFut + Send + 'static,
    GFut: Future<Output = ()> + Send + 'static,
    G2: FnOnce() -> G2Fut + Send + 'static,
    G2Fut: Future<Output = ()> + Send + 'static,
    G3: FnOnce() -> G3Fut + Send + 'static,
    G3Fut: Future<Output = ()> + Send + 'static,
{
    let baseline = decision_rx.borrow().as_ref().map(|d| d.guidance_decision_id);
    let mut last_accepted: Option<u64> = None;
    let mut last_presented: Option<(String, String)> = None;
    let mut pending_latest: Option<GuidanceDecision> = None;
    let mut in_flight: Option<InFlight> = None;

    loop {
        tokio::select! {
            biased;
            _ = stop_notify.notified() => break,
            result = drive(&mut in_flight) => {
                in_flight = None;
                if let Some(barrier) = &commit_barrier {
                    barrier.wait().await;
                }
                let is_guide_success = matches!(result.outcome, GuidanceOutcome::Guide { .. }) && result.status == GuidanceExecutionStatus::Completed && !result.throttled;
                let guide_target_instruction = if let GuidanceOutcome::Guide { ref target, ref instruction } = result.outcome {
                    Some((target.clone(), instruction.clone()))
                } else {
                    None
                };
                let terminal_kind = match result.outcome {
                    GuidanceOutcome::Complete => Some(TerminalKind::GoalComplete),
                    GuidanceOutcome::Fail => Some(TerminalKind::GoalFailed),
                    _ => None,
                };
                let execution = GuidanceExecution {
                    session_id: session_id.clone(),
                    guidance_execution_id: result.guidance_execution_id,
                    guidance_decision_id: result.guidance_decision_id,
                    reasoning_cycle_id: result.reasoning_cycle_id,
                    screen_observation_id: result.screen_observation_id,
                    outcome: result.outcome,
                    status: result.status,
                    throttled: result.throttled,
                    resolution: result.resolution,
                };
                if !owner.try_commit(generation, execution) {
                    break; // superseded — a newer generation is already current
                }
                if is_guide_success {
                    last_presented = guide_target_instruction;
                }
                if let Some(kind) = terminal_kind {
                    match kind {
                        TerminalKind::GoalComplete => { tauri::async_runtime::spawn(on_goal_reached()); }
                        TerminalKind::GoalFailed => { tauri::async_runtime::spawn(on_goal_failed()); }
                    }
                    break; // this generation's work is done; the detached callback will tear this
                            // executor down via complete_session/fail_session -> stop_if_session
                }
                if let Some(next) = pending_latest.take() {
                    if start_execution(&session_id, next, &perform_execution, &perform_terminal, &mut last_accepted, &last_presented, &mut in_flight, &owner.next_guidance_execution_id).is_err() {
                        eprintln!("live_share_guidance_executor guidance_execution_id exhausted session_id={session_id}");
                        tauri::async_runtime::spawn(on_infrastructure_failure());
                        break;
                    }
                }
            }
            changed = decision_rx.changed() => {
                match changed {
                    Ok(()) => {
                        let Some(decision) = decision_rx.borrow_and_update().clone() else { continue };
                        if owner.current_generation.load(Ordering::SeqCst) != generation {
                            break; // superseded — do not even classify a stale generation's input
                        }
                        if classify_decision(&decision, &session_id, baseline, last_accepted) {
                            if in_flight.is_some() {
                                pending_latest = Some(decision); // single-flight coalescing, bounded to one
                            } else if start_execution(&session_id, decision, &perform_execution, &perform_terminal, &mut last_accepted, &last_presented, &mut in_flight, &owner.next_guidance_execution_id).is_err() {
                                eprintln!("live_share_guidance_executor guidance_execution_id exhausted session_id={session_id}");
                                tauri::async_runtime::spawn(on_infrastructure_failure());
                                break;
                            }
                        }
                    }
                    Err(_) => {
                        eprintln!("live_share_guidance_executor decision channel closed unexpectedly session_id={session_id}");
                        tauri::async_runtime::spawn(on_infrastructure_failure());
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64 as StdAtomicU64;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::{oneshot, Barrier};

    fn decision(session_id: &str, guidance_decision_id: u64, reasoning_cycle_id: u64, screen_observation_id: u64, outcome: GuidanceOutcome) -> GuidanceDecision {
        GuidanceDecision { session_id: session_id.to_string(), guidance_decision_id, reasoning_cycle_id, screen_observation_id, outcome: Some(outcome), status: GuidanceDecisionStatus::Completed }
    }

    fn guide(session_id: &str, id: u64, target: &str, instruction: &str) -> GuidanceDecision {
        decision(session_id, id, id, id, GuidanceOutcome::Guide { target: target.to_string(), instruction: instruction.to_string() })
    }

    fn noop_failure() -> impl Future<Output = ()> + Send + 'static {
        async {}
    }

    fn canned_execution(result: Result<ExecutionOutcome, ()>) -> PerformGuidanceExecution {
        Arc::new(move |_req| Box::pin(async move { result }))
    }

    fn counting_execution(counter: Arc<StdAtomicU64>) -> PerformGuidanceExecution {
        Arc::new(move |_req| {
            let counter = counter.clone();
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(ExecutionOutcome::Resolved { overlay_presented: true })
            })
        })
    }

    fn barrier_execution(counter: Arc<StdAtomicU64>, barrier: Arc<Barrier>) -> PerformGuidanceExecution {
        Arc::new(move |_req| {
            let counter = counter.clone();
            let barrier = barrier.clone();
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                barrier.wait().await;
                Ok(ExecutionOutcome::Resolved { overlay_presented: true })
            })
        })
    }

    fn noop_terminal() -> PerformTerminalGuidance {
        Arc::new(|_kind| Box::pin(async {}))
    }

    fn counting_terminal(counter: Arc<StdAtomicU64>) -> PerformTerminalGuidance {
        Arc::new(move |_kind| {
            let counter = counter.clone();
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
            })
        })
    }

    async fn wait_until<F: Fn() -> bool>(cond: F) {
        for _ in 0..300 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition did not become true within the test timeout");
    }

    /// See `guidance_decision_engine::tests::settle`'s own docs — same role, same caveat.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn start(
        executor: &Arc<LiveShareGuidanceExecutor>,
        session_id: &str,
        rx: watch::Receiver<Option<GuidanceDecision>>,
        perform_execution: PerformGuidanceExecution,
        perform_terminal: PerformTerminalGuidance,
    ) {
        executor.start(session_id.to_string(), rx, perform_execution, perform_terminal, noop_failure, noop_failure, noop_failure).await;
    }

    // ==== Core behavior ====

    #[tokio::test]
    async fn first_guide_decision_triggers_exactly_one_execution() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        start(&executor, "s1", rx, counting_execution(counter.clone()), noop_terminal()).await;
        settle().await;

        let mut sub = executor.subscribe();
        tx.send(Some(guide("s1", 1, "Display Settings", "Click Display Settings"))).unwrap();

        wait_until(|| sub.borrow().as_ref().is_some_and(|e| e.status == GuidanceExecutionStatus::Completed)).await;
        sub.changed().await.ok();
        let execution = sub.borrow().clone().unwrap();
        assert_eq!(execution.session_id, "s1");
        assert_eq!(execution.guidance_execution_id, 1);
        assert_eq!(execution.guidance_decision_id, 1);
        assert_eq!(execution.status, GuidanceExecutionStatus::Completed);
        assert!(!execution.throttled);
        assert_eq!(execution.resolution, Some(ExecutionOutcome::Resolved { overlay_presented: true }));
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        executor.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn ignore_and_wait_never_call_the_execution_closure() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        start(&executor, "s1", rx, counting_execution(counter.clone()), noop_terminal()).await;
        settle().await;

        let mut sub = executor.subscribe();
        tx.send(Some(decision("s1", 1, 10, 100, GuidanceOutcome::Ignore))).unwrap();
        wait_until(|| sub.borrow().as_ref().is_some_and(|e| e.status == GuidanceExecutionStatus::Completed)).await;
        sub.changed().await.ok();
        assert_eq!(sub.borrow().as_ref().unwrap().outcome, GuidanceOutcome::Ignore);

        tx.send(Some(decision("s1", 2, 20, 200, GuidanceOutcome::Wait))).unwrap();
        wait_until(|| sub.borrow().as_ref().is_some_and(|e| e.guidance_decision_id == 2)).await;

        assert_eq!(counter.load(Ordering::SeqCst), 0, "Ignore/Wait must never call PerformGuidanceExecution");

        executor.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn retained_baseline_decision_is_not_reprocessed() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(Some(guide("s1", 9, "Old", "Old instruction")));
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        start(&executor, "s1", rx, counting_execution(counter.clone()), noop_terminal()).await;

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 0, "the pre-existing retained decision must not be reprocessed");
        assert!(executor.subscribe().borrow().is_none());

        tx.send(Some(guide("s1", 10, "New", "New instruction"))).unwrap();
        wait_until(|| counter.load(Ordering::SeqCst) == 1).await;

        executor.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn wrong_session_id_decision_is_ignored() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        start(&executor, "s1", rx, counting_execution(counter.clone()), noop_terminal()).await;
        settle().await;

        tx.send(Some(guide("other-session", 1, "X", "Y"))).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        assert!(executor.subscribe().borrow().is_none());

        executor.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn duplicate_guidance_decision_id_is_deduped() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        start(&executor, "s1", rx, counting_execution(counter.clone()), noop_terminal()).await;
        settle().await;

        tx.send(Some(guide("s1", 5, "A", "Instruction A"))).unwrap();
        wait_until(|| counter.load(Ordering::SeqCst) == 1).await;

        tx.send(Some(guide("s1", 5, "A", "Instruction A"))).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 1, "a duplicate guidance_decision_id must not trigger a second execution");

        executor.stop_if_session("s1").await;
    }

    #[test]
    fn guidance_execution_id_overflow_is_handled() {
        let counter = AtomicU64::new(u64::MAX);
        assert_eq!(allocate_id(&counter), None);
    }

    #[test]
    fn classify_decision_covers_every_branch() {
        let d = guide("s1", 5, "X", "Y");
        assert!(!classify_decision(&d, "other", None, None));
        assert!(!classify_decision(&decision("s1", 5, 5, 5, GuidanceOutcome::Guide { target: "X".into(), instruction: "Y".into() }).tap_status(GuidanceDecisionStatus::Deciding), "s1", None, None));
        assert!(!classify_decision(&d, "s1", Some(5), None), "retained baseline");
        assert!(!classify_decision(&d, "s1", None, Some(5)), "duplicate of last accepted");
        assert!(classify_decision(&d, "s1", None, None));
        assert!(classify_decision(&d, "s1", Some(5), Some(1)));
    }

    // ==== 9F: throttling ====

    #[tokio::test]
    async fn identical_repeated_guide_is_throttled_not_reexecuted() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        start(&executor, "s1", rx, counting_execution(counter.clone()), noop_terminal()).await;
        settle().await;
        let mut sub = executor.subscribe();

        tx.send(Some(guide("s1", 1, "General", "Click General"))).unwrap();
        wait_until(|| sub.borrow().as_ref().is_some_and(|e| e.guidance_decision_id == 1)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        // Screen reconfirmed with no progress — the LLM re-issues the identical instruction under
        // a NEW guidance_decision_id.
        tx.send(Some(guide("s1", 2, "General", "Click General"))).unwrap();
        wait_until(|| sub.borrow().as_ref().is_some_and(|e| e.guidance_decision_id == 2)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 1, "an identical repeated instruction must not call PerformGuidanceExecution again");
        assert!(sub.borrow().as_ref().unwrap().throttled);

        // A genuinely new instruction resets the throttle.
        tx.send(Some(guide("s1", 3, "About", "Click About"))).unwrap();
        wait_until(|| sub.borrow().as_ref().is_some_and(|e| e.guidance_decision_id == 3)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        assert!(!sub.borrow().as_ref().unwrap().throttled);

        executor.stop_if_session("s1").await;
    }

    // ==== 9F: terminal decisions close the loop ====

    #[tokio::test]
    async fn complete_decision_calls_terminal_closure_and_detached_goal_reached_exactly_once() {
        let terminal_counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        let (reached_tx, reached_rx) = oneshot::channel::<()>();
        let reached_tx = StdMutex::new(Some(reached_tx));
        executor
            .start(
                "s1".into(),
                rx,
                canned_execution(Ok(ExecutionOutcome::Resolved { overlay_presented: true })),
                counting_terminal(terminal_counter.clone()),
                noop_failure,
                move || {
                    let tx = reached_tx.lock().unwrap().take();
                    async move {
                        if let Some(tx) = tx {
                            let _ = tx.send(());
                        }
                    }
                },
                noop_failure,
            )
            .await;
        settle().await;

        let mut sub = executor.subscribe();
        tx.send(Some(decision("s1", 1, 10, 100, GuidanceOutcome::Complete))).unwrap();

        wait_until(|| sub.borrow().as_ref().is_some_and(|e| e.status == GuidanceExecutionStatus::Completed)).await;
        sub.changed().await.ok();
        assert_eq!(sub.borrow().as_ref().unwrap().outcome, GuidanceOutcome::Complete);
        assert_eq!(terminal_counter.load(Ordering::SeqCst), 1);

        tokio::time::timeout(Duration::from_secs(2), reached_rx).await.expect("on_goal_reached must fire promptly").unwrap();
    }

    #[tokio::test]
    async fn fail_decision_calls_terminal_closure_and_detached_goal_failed_exactly_once() {
        let terminal_counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        let (failed_tx, failed_rx) = oneshot::channel::<()>();
        let failed_tx = StdMutex::new(Some(failed_tx));
        executor
            .start(
                "s1".into(),
                rx,
                canned_execution(Ok(ExecutionOutcome::Resolved { overlay_presented: true })),
                counting_terminal(terminal_counter.clone()),
                noop_failure,
                noop_failure,
                move || {
                    let tx = failed_tx.lock().unwrap().take();
                    async move {
                        if let Some(tx) = tx {
                            let _ = tx.send(());
                        }
                    }
                },
            )
            .await;
        settle().await;

        tx.send(Some(decision("s1", 1, 10, 100, GuidanceOutcome::Fail))).unwrap();

        tokio::time::timeout(Duration::from_secs(2), failed_rx).await.expect("on_goal_failed must fire promptly").unwrap();
        assert_eq!(terminal_counter.load(Ordering::SeqCst), 1);
    }

    // ==== Per-decision failure is non-fatal ====

    #[tokio::test]
    async fn per_decision_resolve_failure_publishes_failed_status_and_does_not_escalate() {
        let (tx, rx) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        let (failure_tx, mut failure_rx) = oneshot::channel::<()>();
        let failure_tx = StdMutex::new(Some(failure_tx));
        executor
            .start("s1".into(), rx, canned_execution(Err(())), noop_terminal(), move || {
                let tx = failure_tx.lock().unwrap().take();
                async move {
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                }
            }, noop_failure, noop_failure)
            .await;
        settle().await;

        let mut sub = executor.subscribe();
        tx.send(Some(guide("s1", 1, "X", "Y"))).unwrap();
        wait_until(|| sub.borrow().as_ref().is_some_and(|e| e.status == GuidanceExecutionStatus::Failed)).await;
        sub.changed().await.ok();
        assert!(sub.borrow().as_ref().unwrap().resolution.is_none());
        assert!(failure_rx.try_recv().is_err(), "a per-decision resolve failure must never escalate the infrastructure-failure callback");

        executor.stop_if_session("s1").await;
    }

    // ==== Single-flight coalescing ====

    #[tokio::test]
    async fn single_flight_coalesces_rapid_churn_to_latest_pending_decision() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let (tx, rx) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        start(&executor, "s1", rx, barrier_execution(counter.clone(), barrier.clone()), noop_terminal()).await;
        settle().await;

        tx.send(Some(guide("s1", 10, "A", "Instruction A"))).unwrap();
        wait_until(|| counter.load(Ordering::SeqCst) == 1).await;

        tx.send(Some(guide("s1", 11, "B", "Instruction B"))).unwrap();
        tx.send(Some(guide("s1", 12, "C", "Instruction C"))).unwrap();
        tx.send(Some(guide("s1", 13, "D", "Instruction D"))).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 1, "no second execution while the first is in flight");

        let sub = executor.subscribe();
        barrier.wait().await;
        wait_until(|| sub.borrow().as_ref().is_some_and(|e| e.guidance_decision_id == 10)).await;

        barrier.wait().await;
        wait_until(|| counter.load(Ordering::SeqCst) == 2).await;
        wait_until(|| sub.borrow().as_ref().is_some_and(|e| e.guidance_decision_id == 13)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 2, "exactly two executions total: 10 and the coalesced 13, never 4");

        executor.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn no_executor_running_means_subscribe_sees_only_none() {
        let executor = LiveShareGuidanceExecutor::new();
        assert!(executor.subscribe().borrow().is_none());
        assert!(!executor.is_running());
    }

    // ==== Cancellation / stop-and-join ====

    #[tokio::test]
    async fn stop_wakes_an_executor_blocked_on_changed_immediately() {
        let (_tx, rx) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        start(&executor, "s1", rx, canned_execution(Ok(ExecutionOutcome::Resolved { overlay_presented: true })), noop_terminal()).await;
        wait_until(|| executor.is_running()).await;

        tokio::time::timeout(Duration::from_secs(2), executor.stop_if_session("s1")).await.expect("stop must not block waiting for another decision");
        assert!(!executor.is_running());
    }

    #[tokio::test]
    async fn stop_if_session_on_a_different_session_id_is_a_harmless_no_op() {
        let (_tx, rx) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        start(&executor, "s1", rx, canned_execution(Ok(ExecutionOutcome::Resolved { overlay_presented: true })), noop_terminal()).await;
        wait_until(|| executor.is_running()).await;

        executor.stop_if_session("unrelated-session").await;
        assert!(executor.is_running());

        executor.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn stop_clears_the_published_execution() {
        let (tx, rx) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        start(&executor, "s1", rx, canned_execution(Ok(ExecutionOutcome::Resolved { overlay_presented: true })), noop_terminal()).await;
        settle().await;

        let mut sub = executor.subscribe();
        tx.send(Some(guide("s1", 1, "X", "Y"))).unwrap();
        wait_until(|| sub.borrow().is_some()).await;
        sub.changed().await.ok();

        executor.stop_if_session("s1").await;
        assert!(executor.subscribe().borrow().is_none());
    }

    // ==== Required Race 1: Session B supersedes A blocked on changed() ====

    #[tokio::test]
    async fn race1_session_b_supersedes_a_blocked_on_changed() {
        let counter_a = Arc::new(StdAtomicU64::new(0));
        let (tx_a, rx_a) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        start(&executor, "session-a", rx_a, counting_execution(counter_a.clone()), noop_terminal()).await;
        wait_until(|| executor.is_running()).await;
        settle().await;

        let sub = executor.subscribe();
        let (_tx_b, rx_b) = watch::channel(None);
        start(&executor, "session-b", rx_b, canned_execution(Ok(ExecutionOutcome::Resolved { overlay_presented: true })), noop_terminal()).await;

        let _ = tx_a.send(Some(guide("session-a", 1, "X", "Y")));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(counter_a.load(Ordering::SeqCst), 0, "a superseded session A must never execute a decision");
        assert!(sub.borrow().is_none());

        executor.stop_if_session("session-b").await;
    }

    // ==== Required Race 2: A's execution completes after B is current ====

    #[tokio::test]
    async fn race2_late_commit_loses_to_already_current_b() {
        let counter_a = Arc::new(StdAtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let (tx_a, rx_a) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        executor
            .start_with_commit_barrier("session-a".into(), rx_a, counting_execution(counter_a.clone()), noop_terminal(), noop_failure, noop_failure, noop_failure, barrier.clone())
            .await;
        wait_until(|| executor.is_running()).await;
        settle().await;

        tx_a.send(Some(guide("session-a", 1, "X", "Y"))).unwrap();
        wait_until(|| counter_a.load(Ordering::SeqCst) == 1).await;

        let (_tx_b, rx_b) = watch::channel(None);
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let executor_b = executor.clone();
        let start_b = tokio::spawn(async move {
            let _ = started_tx.send(());
            executor_b.start("session-b".into(), rx_b, canned_execution(Ok(ExecutionOutcome::Resolved { overlay_presented: true })), noop_terminal(), noop_failure, noop_failure, noop_failure).await;
        });
        started_rx.await.unwrap();
        settle().await;
        barrier.wait().await;
        start_b.await.unwrap();

        let sub = executor.subscribe();
        assert!(sub.borrow().is_none(), "A's late commit must fail its currency check and publish nothing");

        executor.stop_if_session("session-b").await;
    }

    // ==== Required Race 3: covered by stop_wakes_an_executor_blocked_on_changed_immediately ====

    // ==== Required Race 4: same session_id restarted ====

    #[tokio::test]
    async fn race4_same_session_id_restart_old_generation_cannot_publish() {
        let counter_old = Arc::new(StdAtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let (tx_old, rx_old) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        executor
            .start_with_commit_barrier("s1".into(), rx_old, counting_execution(counter_old.clone()), noop_terminal(), noop_failure, noop_failure, noop_failure, barrier.clone())
            .await;
        wait_until(|| executor.is_running()).await;
        settle().await;

        tx_old.send(Some(guide("s1", 1, "X", "Y"))).unwrap();
        wait_until(|| counter_old.load(Ordering::SeqCst) == 1).await;

        let (_tx_new, rx_new) = watch::channel(None);
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let executor2 = executor.clone();
        let start_new = tokio::spawn(async move {
            let _ = started_tx.send(());
            executor2.start("s1".into(), rx_new, canned_execution(Ok(ExecutionOutcome::Resolved { overlay_presented: true })), noop_terminal(), noop_failure, noop_failure, noop_failure).await;
        });
        started_rx.await.unwrap();
        barrier.wait().await;
        start_new.await.unwrap();

        let sub = executor.subscribe();
        assert!(sub.borrow().is_none(), "the old generation of the same session_id must not publish after being superseded");

        executor.stop_if_session("s1").await;
    }

    // ==== Unexpected infrastructure failure ====

    #[tokio::test]
    async fn decision_channel_closing_triggers_the_failure_callback_exactly_once() {
        let (tx, rx) = watch::channel(None);
        let executor = Arc::new(LiveShareGuidanceExecutor::new());
        let (failure_tx, failure_rx) = oneshot::channel::<()>();
        let failure_tx = StdMutex::new(Some(failure_tx));
        executor
            .start(
                "s1".into(),
                rx,
                canned_execution(Ok(ExecutionOutcome::Resolved { overlay_presented: true })),
                noop_terminal(),
                move || {
                    let tx = failure_tx.lock().unwrap().take();
                    async move {
                        if let Some(tx) = tx {
                            let _ = tx.send(());
                        }
                    }
                },
                noop_failure,
                noop_failure,
            )
            .await;
        wait_until(|| executor.is_running()).await;

        drop(tx);

        tokio::time::timeout(Duration::from_secs(2), failure_rx).await.expect("failure callback must fire promptly").unwrap();
    }

    /// Tiny test-only helper so `classify_decision_covers_every_branch` can construct a
    /// non-`Completed`-status decision without a public setter existing on `GuidanceDecision`
    /// (its fields are all `pub`, so a plain struct-update literal works just as well — this
    /// extension trait exists purely to keep that one assertion's call site readable).
    trait TapStatus {
        fn tap_status(self, status: GuidanceDecisionStatus) -> GuidanceDecision;
    }
    impl TapStatus for GuidanceDecision {
        fn tap_status(mut self, status: GuidanceDecisionStatus) -> GuidanceDecision {
            self.status = status;
            self
        }
    }
}
