//! Phase 9D: the automatic guidance *decision* layer — consumes
//! `live_share::LiveShareReasoningPlanner`'s completed [`ReasoningCycle`]s (Phase 9C) and, for
//! each one it accepts, runs at most one LLM-backed guidance decision at a time (single-flight,
//! latest-wins coalescing), publishing a metadata-plus-outcome [`GuidanceDecision`]. Deliberately
//! stops there: it never calls `submit_step`, `speak_now`, or shows an overlay — this module
//! proves the automatic decision cycle completes with a real 5-way LLM verdict, nothing more. A
//! future Phase 9E would decide how to *execute* a published decision.
//!
//! **Ownership**: lives in `live_share::` (never `commands::`) — mirrors
//! `reasoning_planner.rs`'s dependency discipline exactly. It is *constructed and driven* entirely
//! by `commands::live_share_session::LiveShareSessionController` (one instance, for the
//! controller's entire lifetime), downstream of both the observation loop and the reasoning
//! planner.
//!
//! **Why this module never names `GuidanceTarget`/`ollama`/`read_target`/`DEFAULT_MODEL`**: all of
//! those are `commands::`-adjacent or session-specific concerns. The actual "ask the LLM what to
//! do" work is injected as a caller-supplied async closure ([`PerformGuidanceDecision`]), built
//! once by the command layer per session start — the exact same boundary-crossing pattern
//! `PerformVisualContext`/`on_infrastructure_failure` already use (see `reasoning_planner.rs`).
//! This keeps the engine fully decoupled and its own test suite fully isolated (no Ollama/AX
//! harness needed), matching `reasoning_planner.rs::tests`'s own self-contained style.
//!
//! **Currency model** — identical discipline to `LiveShareReasoningPlanner` (see that module's own
//! docs for the full deadlock rationale): a running generation's own currency check (`try_commit`)
//! reads a single lock-free `AtomicU64` (`current_generation`), never re-acquiring `inner`'s
//! mutex. `start()`/`stop_if_session()` hold `inner`'s lock across a bounded stop-and-join of the
//! *previous* generation's task; if the running task's own currency check also needed `inner`'s
//! lock, a task paused mid-decision (deliberately held there by a test barrier — see Required
//! Races 2 and 4) would deadlock against the very `stop_and_join` call waiting for it to finish.
//!
//! **Per-cycle LLM failure vs. genuine infrastructure failure**: a malformed/unparseable LLM
//! response, an unreachable Ollama server, or a failed AX read (`PerformGuidanceDecision` ->
//! `Err(())`) is a *per-cycle* failure — silently skipped (no `GuidanceDecision` is published for
//! it), never escalated. Only `guidance_decision_id` exhaustion or the upstream reasoning-cycle
//! channel closing are genuine infrastructure failures, escalated via a **detached**
//! `on_infrastructure_failure` callback exactly like `LiveShareReasoningPlanner`'s own. A silent
//! skip (rather than publishing `GuidanceDecisionStatus::Failed`) is deliberate: it avoids a
//! consumer confusing an infrastructure/parse hiccup with the LLM's own genuine `GuidanceOutcome::
//! Fail` verdict, which is a distinct, meaningful decision, not an error.
use super::reasoning_planner::{ReasoningCycle, ReasoningCycleStatus};
use serde::Serialize;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, Mutex as AsyncMutex, Notify};

/// How long `start`/`stop_if_session` will wait for a cancelled engine generation to actually
/// exit before aborting it outright — the same bounded-shutdown pattern
/// `LiveShareReasoningPlanner`/`LiveShareObservationLoop` use.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// `current_generation`'s sentinel meaning "no generation is currently installed" — `0` is safe
/// because real generations always start at `1` (`next_generation.fetch_add(1, ..) + 1`).
const NO_GENERATION: u64 = 0;

/// The injected, caller-supplied per-decision guidance operation. Built in the command layer so
/// `GuidanceTarget`/`read_target`/`ollama`/`DEFAULT_MODEL` all stay out of `live_share::` (the
/// one-way dependency rule `live_share::mod` documents). Called at most once per accepted cycle,
/// receiving the previous guidance instruction (if any) so the LLM has "previous step" context —
/// the engine itself owns and threads that state across calls, never memoizing it inside the
/// closure. Must read the screen fresh (`read_target`) on every invocation.
///
/// `Ok(outcome)` means the LLM produced a well-formed 5-way decision. `Err(())` means a per-cycle
/// failure (AX read failed, Ollama unreachable, or a malformed/unrecognized JSON response) — a
/// non-fatal, per-cycle failure, never escalated to session failure (see the module docs).
pub type PerformGuidanceDecision =
    Arc<dyn Fn(Option<String>) -> Pin<Box<dyn Future<Output = Result<GuidanceOutcome, ()>> + Send>> + Send + Sync>;

/// Monotonic, overflow-checked, never reused — identical discipline to
/// `reasoning_planner::allocate_id`.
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

/// The LLM's 5-way verdict for one completed reasoning cycle. `target`/`instruction` are LLM-
/// generated natural-language text — the same class of content already carried by the existing
/// `guidance:step` event's `say`/`hint` fields, not a new disclosure category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum GuidanceOutcome {
    Ignore,
    Wait,
    Guide { target: String, instruction: String },
    Complete,
    Fail,
}

/// Lifecycle status of one guidance decision — mirrors `ReasoningCycleStatus`'s own "status is
/// lifecycle, not outcome" convention. `Cancelled`/`Failed` are reserved for future use (not
/// currently produced by this module's own task loop — a per-cycle LLM failure is silently
/// skipped rather than published as `Failed`; see the module docs), matching
/// `ReasoningCycleStatus::Cancelled`'s own currently-unused-but-reserved precedent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GuidanceDecisionStatus {
    Planned,
    Deciding,
    Completed,
    Cancelled,
    Failed,
}

/// The published record of one *processed* guidance decision — never published for rejected
/// (wrong-session/non-`Completed`/duplicate) cycles, coalesced-away cycles, or a superseded/
/// discarded late commit (see `try_commit`). `guidance_decision_id` is this engine's own
/// independent identity layer, distinct from `reasoning_cycle_id` (the triggering Phase 9C cycle,
/// kept here for correlation/provenance only) and `screen_observation_id` (carried through for the
/// same reason). `outcome` is `None` during `Planned`/`Deciding` (the LLM hasn't responded yet)
/// and `Some(..)` once `Completed`. Metadata-plus-LLM-text only — safe to log, safe to hold in
/// application state indefinitely.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GuidanceDecision {
    pub session_id: String,
    pub guidance_decision_id: u64,
    pub reasoning_cycle_id: u64,
    pub screen_observation_id: u64,
    pub outcome: Option<GuidanceOutcome>,
    pub status: GuidanceDecisionStatus,
}

struct ActiveEngine {
    session_id: String,
    generation: u64,
    stop_notify: Arc<Notify>,
    handle: tauri::async_runtime::JoinHandle<()>,
}

/// Owns at most one running guidance-decision-engine generation and the latest published
/// [`GuidanceDecision`] (or `None`, if nothing has been processed / the last session ended). See
/// the module docs for the currency/locking discipline — identical shape to
/// `live_share::LiveShareReasoningPlanner`, deliberately not reinvented.
pub struct LiveShareGuidanceDecisionEngine {
    inner: AsyncMutex<Option<ActiveEngine>>,
    /// Lock-free currency check — see the module docs. Always kept in sync with `inner`'s own
    /// generation: set to the new generation *before* `inner`'s lock is even acquired in
    /// `start()`, and reset to `NO_GENERATION` while still holding `inner`'s lock in
    /// `stop_if_session()`.
    current_generation: AtomicU64,
    next_generation: AtomicU64,
    next_guidance_decision_id: AtomicU64,
    latest_tx: watch::Sender<Option<GuidanceDecision>>,
    latest_rx: watch::Receiver<Option<GuidanceDecision>>,
}

impl LiveShareGuidanceDecisionEngine {
    pub fn new() -> Self {
        let (latest_tx, latest_rx) = watch::channel(None);
        Self { inner: AsyncMutex::new(None), current_generation: AtomicU64::new(NO_GENERATION), next_generation: AtomicU64::new(0), next_guidance_decision_id: AtomicU64::new(0), latest_tx, latest_rx }
    }

    /// Never a Tauri event — internal Rust-to-Rust orchestration is authoritative (see the module
    /// docs). A fresh subscriber may immediately observe whatever the latest committed decision
    /// already is (standard `watch` semantics, matching `LiveShareReasoningPlanner::subscribe`'s
    /// own behavior). A consumer must still compare `session_id` against its own expected session
    /// before acting: a session it has already moved on from may still be the last-published value
    /// until the next session's own commit or teardown clears it.
    pub fn subscribe(&self) -> watch::Receiver<Option<GuidanceDecision>> {
        self.latest_rx.clone()
    }

    /// Starts a fresh engine generation for `session_id`, atomically replacing whatever generation
    /// was previously running — mirrors `LiveShareReasoningPlanner::start`'s exact discipline
    /// (stop-and-join the old generation fully before installing the new one, under one lock
    /// acquisition, so two generations can never both be considered current). Does not wait for a
    /// first decision — returns as soon as the new generation's task is spawned.
    ///
    /// `on_infrastructure_failure` fires at most once, from a **detached** task (never the
    /// engine's own task), only for a genuinely unexpected failure (`guidance_decision_id`
    /// exhaustion, or the upstream reasoning-cycle channel closing) — never for ordinary
    /// cancellation or a per-cycle `PerformGuidanceDecision` failure. Detaching is what lets the
    /// caller (`LiveShareSessionController`) safely make this callback call all the way back into
    /// `fail_session` — which itself calls `stop_if_session` on *this* engine — without the
    /// engine task ever awaiting its own join.
    pub async fn start<G, GFut>(self: &Arc<Self>, session_id: String, reasoning_rx: watch::Receiver<Option<ReasoningCycle>>, perform_guidance_decision: PerformGuidanceDecision, on_infrastructure_failure: G)
    where
        G: FnOnce() -> GFut + Send + 'static,
        GFut: Future<Output = ()> + Send + 'static,
    {
        self.start_inner(session_id, reasoning_rx, perform_guidance_decision, on_infrastructure_failure, None).await;
    }

    /// `commit_barrier` is a private, always-present (never `#[cfg(test)]`-gated — attributes on
    /// individual call arguments aren't stable syntax) parameter: `None` in every production call
    /// path (`start`, above), `Some(..)` only from the `#[cfg(test)]`-gated
    /// `start_with_commit_barrier` entry point below.
    async fn start_inner<G, GFut>(
        self: &Arc<Self>,
        session_id: String,
        reasoning_rx: watch::Receiver<Option<ReasoningCycle>>,
        perform_guidance_decision: PerformGuidanceDecision,
        on_infrastructure_failure: G,
        commit_barrier: Option<Arc<tokio::sync::Barrier>>,
    ) where
        G: FnOnce() -> GFut + Send + 'static,
        GFut: Future<Output = ()> + Send + 'static,
    {
        let generation = self.next_generation.fetch_add(1, Ordering::SeqCst) + 1;
        // Installed before `inner`'s lock is even acquired — see the module docs on why this
        // ordering is what makes a concurrently-running old generation's `try_commit` lock-free
        // and deadlock-safe against this call's own upcoming `stop_and_join`.
        self.current_generation.store(generation, Ordering::SeqCst);
        // Clears whatever the *previous* generation last published — see
        // `reasoning_planner::start_inner`'s own docs for why this is necessary (an intermediate
        // `Planned`/`Deciding` publish would otherwise linger in `subscribe()` forever once its
        // generation is superseded).
        let _ = self.latest_tx.send(None);

        let mut guard = self.inner.lock().await;
        if let Some(active) = guard.take() {
            stop_and_join(active).await;
        }

        let stop_notify = Arc::new(Notify::new());
        let owner = self.clone();
        let sid = session_id.clone();
        let handle = tauri::async_runtime::spawn(run_decision_loop(owner, generation, sid, reasoning_rx, stop_notify.clone(), perform_guidance_decision, on_infrastructure_failure, commit_barrier));

        *guard = Some(ActiveEngine { session_id, generation, stop_notify, handle });
    }

    #[cfg(test)]
    async fn start_with_commit_barrier<G, GFut>(
        self: &Arc<Self>,
        session_id: String,
        reasoning_rx: watch::Receiver<Option<ReasoningCycle>>,
        perform_guidance_decision: PerformGuidanceDecision,
        on_infrastructure_failure: G,
        barrier: Arc<tokio::sync::Barrier>,
    ) where
        G: FnOnce() -> GFut + Send + 'static,
        GFut: Future<Output = ()> + Send + 'static,
    {
        self.start_inner(session_id, reasoning_rx, perform_guidance_decision, on_infrastructure_failure, Some(barrier)).await;
    }

    /// Stops the engine only if it's still running for `session_id` — a late/stale caller (whose
    /// own session has already been superseded) must never stop a newer session's engine, matching
    /// `commands::live_share_session::LiveShareSessionController::finish_session`'s own
    /// ownership-guard discipline for exactly the same reason. Also clears the published latest
    /// decision, since it necessarily belonged to the session just stopped.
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

    /// Lock-free currency check + commit — see the module docs. Returns whether `generation` was
    /// still current at the moment of the check (and, if so, the decision was published).
    fn try_commit(&self, generation: u64, decision: GuidanceDecision) -> bool {
        if self.current_generation.load(Ordering::SeqCst) != generation {
            return false;
        }
        let _ = self.latest_tx.send(Some(decision));
        true
    }

    /// Lock-free currency check without a commit — used for the per-cycle-failure path, where
    /// nothing is published but the loop still needs to know whether to keep processing
    /// `pending_latest` or stop because a newer generation has already taken over.
    fn is_current(&self, generation: u64) -> bool {
        self.current_generation.load(Ordering::SeqCst) == generation
    }

    #[cfg(test)]
    fn is_running(&self) -> bool {
        self.current_generation.load(Ordering::SeqCst) != NO_GENERATION
    }
}

impl Default for LiveShareGuidanceDecisionEngine {
    fn default() -> Self {
        Self::new()
    }
}

async fn stop_and_join(active: ActiveEngine) {
    let sid = active.session_id.clone();
    active.stop_notify.notify_one();
    let mut handle = active.handle;
    tokio::select! {
        res = &mut handle => {
            match res {
                Ok(()) => eprintln!("live_share_guidance engine stopped session_id={sid}"),
                Err(e) => eprintln!("live_share_guidance engine join error session_id={sid} error={e}"),
            }
        }
        _ = tokio::time::sleep(STOP_TIMEOUT) => {
            handle.abort();
            eprintln!("live_share_guidance engine stop timed out after {STOP_TIMEOUT:?}, aborted session_id={sid}");
        }
    }
}

/// Pure accept/reject gate — independently unit-testable. Only a *newly completed* cycle for this
/// session is actionable; the retained-baseline rule mirrors `reasoning_planner::
/// classify_observation`'s own initial-state rule exactly: a freshly-subscribed `watch::Receiver`'s
/// first `changed()` always fires immediately with whatever was already published, so the very
/// first delivered cycle must be compared against a synchronously-captured baseline before being
/// treated as fresh evidence. Unlike `classify_observation`, there is no `Defer` verdict here: an
/// in-flight decision's coalescing is expressed by the caller overwriting `pending_latest`
/// (bounded to one) rather than by a third enum branch — acceptance is a boolean gate, not a
/// 3-way classification (see the module docs).
fn classify_cycle(cycle: &ReasoningCycle, expected_session_id: &str, baseline_reasoning_cycle_id: Option<u64>, last_accepted_reasoning_cycle_id: Option<u64>) -> bool {
    if cycle.session_id != expected_session_id {
        return false;
    }
    if cycle.status != ReasoningCycleStatus::Completed {
        return false;
    }
    if Some(cycle.reasoning_cycle_id) == baseline_reasoning_cycle_id && last_accepted_reasoning_cycle_id.is_none() {
        return false;
    }
    if Some(cycle.reasoning_cycle_id) == last_accepted_reasoning_cycle_id {
        return false;
    }
    true
}

/// The terminal result of one in-flight decision's `PerformGuidanceDecision` call.
struct DecisionOutcome {
    guidance_decision_id: u64,
    reasoning_cycle_id: u64,
    screen_observation_id: u64,
    result: Result<GuidanceOutcome, ()>,
}

type InFlight = Pin<Box<dyn Future<Output = DecisionOutcome> + Send>>;

/// Awaits whichever in-flight decision future is currently stored, or never resolves if none is —
/// the standard zero-dependency idiom mirrored from `reasoning_planner::drive`.
async fn drive(in_flight: &mut Option<InFlight>) -> DecisionOutcome {
    match in_flight {
        Some(fut) => fut.await,
        None => std::future::pending().await,
    }
}

/// Allocates a `guidance_decision_id` (only ever here — never for rejected/coalesced-away cycles)
/// and installs the in-flight future for `cycle`. Publishes `Planned` then `Deciding` before the
/// LLM call actually starts — intermediate, best-effort publications (their own `try_commit`
/// result is intentionally ignored: if this generation has *just* been superseded, the final
/// terminal-status commit will correctly fail too, so nothing incorrect can ever surface from a
/// stale intermediate publish being silently dropped).
fn start_decision(
    owner: &Arc<LiveShareGuidanceDecisionEngine>,
    generation: u64,
    session_id: &str,
    cycle: ReasoningCycle,
    perform_guidance_decision: &PerformGuidanceDecision,
    previous_instruction: Option<String>,
    last_accepted: &mut Option<u64>,
    in_flight: &mut Option<InFlight>,
) -> Result<(), ()> {
    let guidance_decision_id = allocate_id(&owner.next_guidance_decision_id).ok_or(())?;
    *last_accepted = Some(cycle.reasoning_cycle_id);

    let base = GuidanceDecision { session_id: session_id.to_string(), guidance_decision_id, reasoning_cycle_id: cycle.reasoning_cycle_id, screen_observation_id: cycle.screen_observation_id, outcome: None, status: GuidanceDecisionStatus::Planned };
    let _ = owner.try_commit(generation, base.clone());
    let _ = owner.try_commit(generation, GuidanceDecision { status: GuidanceDecisionStatus::Deciding, ..base });

    let perform = perform_guidance_decision.clone();
    let reasoning_cycle_id = cycle.reasoning_cycle_id;
    let screen_observation_id = cycle.screen_observation_id;
    *in_flight = Some(Box::pin(async move {
        let result = perform(previous_instruction).await;
        DecisionOutcome { guidance_decision_id, reasoning_cycle_id, screen_observation_id, result }
    }));
    Ok(())
}

/// Event-driven only: waits on `reasoning_rx.changed()`, the in-flight decision future (if any),
/// and `stop_notify.notified()` — no polling, no timer. `biased` ordering checks cancellation first
/// on every wakeup, so a stop that races with an already-ready cycle or a just-finished decision
/// always wins (Required Race 1/3); the `try_commit`/`is_current` currency re-check right before
/// publication is what additionally protects a generation that has *already* decided to publish
/// before it was superseded (Required Race 2/4). Single-flight: while a decision is in flight,
/// further accepted cycles only ever replace `pending_latest` (bounded to one) — never queued,
/// never run concurrently. Stopping while a decision is in flight drops (cancels) its future
/// immediately, without waiting for it to finish.
#[allow(clippy::too_many_arguments)]
async fn run_decision_loop<G, GFut>(
    owner: Arc<LiveShareGuidanceDecisionEngine>,
    generation: u64,
    session_id: String,
    mut reasoning_rx: watch::Receiver<Option<ReasoningCycle>>,
    stop_notify: Arc<Notify>,
    perform_guidance_decision: PerformGuidanceDecision,
    on_infrastructure_failure: G,
    commit_barrier: Option<Arc<tokio::sync::Barrier>>,
) where
    G: FnOnce() -> GFut + Send + 'static,
    GFut: Future<Output = ()> + Send + 'static,
{
    let baseline = reasoning_rx.borrow().as_ref().map(|c| c.reasoning_cycle_id);
    let mut last_accepted: Option<u64> = None;
    let mut last_instruction: Option<String> = None;
    let mut pending_latest: Option<ReasoningCycle> = None;
    let mut in_flight: Option<InFlight> = None;

    loop {
        tokio::select! {
            biased;
            _ = stop_notify.notified() => break,
            outcome = drive(&mut in_flight) => {
                in_flight = None;
                if let Some(barrier) = &commit_barrier {
                    barrier.wait().await;
                }
                match outcome.result {
                    Ok(guidance_outcome) => {
                        let decision = GuidanceDecision {
                            session_id: session_id.clone(),
                            guidance_decision_id: outcome.guidance_decision_id,
                            reasoning_cycle_id: outcome.reasoning_cycle_id,
                            screen_observation_id: outcome.screen_observation_id,
                            outcome: Some(guidance_outcome.clone()),
                            status: GuidanceDecisionStatus::Completed,
                        };
                        if !owner.try_commit(generation, decision) {
                            break; // superseded — a newer generation is already current
                        }
                        if let GuidanceOutcome::Guide { instruction, .. } = guidance_outcome {
                            last_instruction = Some(instruction);
                        }
                    }
                    Err(()) => {
                        // Per-cycle LLM/AX failure — silently skipped (see the module docs). Still
                        // must check currency: a superseded generation must stop here too, exactly
                        // as the Ok branch does via `try_commit`'s own currency check.
                        if !owner.is_current(generation) {
                            break;
                        }
                    }
                }
                if let Some(next) = pending_latest.take() {
                    if start_decision(&owner, generation, &session_id, next, &perform_guidance_decision, last_instruction.clone(), &mut last_accepted, &mut in_flight).is_err() {
                        eprintln!("live_share_guidance guidance_decision_id exhausted session_id={session_id}");
                        tauri::async_runtime::spawn(on_infrastructure_failure());
                        break;
                    }
                }
            }
            changed = reasoning_rx.changed() => {
                match changed {
                    Ok(()) => {
                        let Some(cycle) = reasoning_rx.borrow_and_update().clone() else { continue };
                        if owner.current_generation.load(Ordering::SeqCst) != generation {
                            break; // superseded — do not even classify a stale generation's input
                        }
                        if classify_cycle(&cycle, &session_id, baseline, last_accepted) {
                            if in_flight.is_some() {
                                pending_latest = Some(cycle); // single-flight coalescing, bounded to one
                            } else if start_decision(&owner, generation, &session_id, cycle, &perform_guidance_decision, last_instruction.clone(), &mut last_accepted, &mut in_flight).is_err() {
                                eprintln!("live_share_guidance guidance_decision_id exhausted session_id={session_id}");
                                tauri::async_runtime::spawn(on_infrastructure_failure());
                                break;
                            }
                        }
                    }
                    Err(_) => {
                        // All senders dropped — in production this only happens if the whole
                        // `LiveShareReasoningPlanner` (a controller-owned singleton) is itself
                        // dropped, i.e. app shutdown. Still surfaced as an unexpected failure via a
                        // detached task, exactly like id exhaustion above.
                        eprintln!("live_share_guidance reasoning channel closed unexpectedly session_id={session_id}");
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

    fn cycle(session_id: &str, reasoning_cycle_id: u64, screen_observation_id: u64, status: ReasoningCycleStatus) -> ReasoningCycle {
        ReasoningCycle {
            session_id: session_id.to_string(),
            reasoning_cycle_id,
            screen_observation_id,
            stable_state_id: screen_observation_id * 10,
            frame_sequence: screen_observation_id * 100,
            decision: super::super::reasoning_planner::ReasoningDecision::RequestVisualContext,
            status,
        }
    }

    fn completed(session_id: &str, reasoning_cycle_id: u64, screen_observation_id: u64) -> ReasoningCycle {
        cycle(session_id, reasoning_cycle_id, screen_observation_id, ReasoningCycleStatus::Completed)
    }

    fn noop_failure() -> impl Future<Output = ()> + Send + 'static {
        async {}
    }

    /// Returns a fixed result immediately — the isolated analogue of a canned LLM response.
    fn canned_decision(result: Result<GuidanceOutcome, ()>) -> PerformGuidanceDecision {
        Arc::new(move |_previous| {
            let result = result.clone();
            Box::pin(async move { result })
        })
    }

    /// Increments `counter` on every call, then returns `outcome` immediately.
    fn counting_decision(counter: Arc<StdAtomicU64>, outcome: GuidanceOutcome) -> PerformGuidanceDecision {
        Arc::new(move |_previous| {
            let counter = counter.clone();
            let outcome = outcome.clone();
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(outcome)
            })
        })
    }

    /// Records the `previous_instruction` argument of every call into `record`, increments
    /// `counter`, then returns `outcome` immediately — used to prove previous-step threading.
    fn recording_decision(counter: Arc<StdAtomicU64>, record: Arc<StdMutex<Vec<Option<String>>>>, outcome: GuidanceOutcome) -> PerformGuidanceDecision {
        Arc::new(move |previous| {
            let counter = counter.clone();
            let record = record.clone();
            let outcome = outcome.clone();
            Box::pin(async move {
                record.lock().unwrap().push(previous);
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(outcome)
            })
        })
    }

    /// Increments `counter`, then blocks on `barrier` before resolving with `outcome` — the
    /// isolated analogue of `reasoning_planner::tests::barrier_context`, letting a test
    /// deterministically park a decision mid-flight without any real Ollama/AX stack.
    fn barrier_decision(counter: Arc<StdAtomicU64>, barrier: Arc<Barrier>, outcome: GuidanceOutcome) -> PerformGuidanceDecision {
        Arc::new(move |_previous| {
            let counter = counter.clone();
            let barrier = barrier.clone();
            let outcome = outcome.clone();
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                barrier.wait().await;
                Ok(outcome)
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

    /// See `reasoning_planner::tests::settle`'s own docs — same role, same caveat (not a
    /// race-proving sleep; the Required Races below all use `Notify`/`oneshot`/`Barrier`).
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // ==== Core behavior ====

    #[tokio::test]
    async fn first_completed_cycle_triggers_exactly_one_decision() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        engine.start("s1".into(), rx, counting_decision(counter.clone(), GuidanceOutcome::Wait), noop_failure).await;
        settle().await;

        let mut sub = engine.subscribe();
        tx.send(Some(completed("s1", 1, 10))).unwrap();

        wait_until(|| sub.borrow().as_ref().is_some_and(|d| d.status == GuidanceDecisionStatus::Completed)).await;
        sub.changed().await.ok();
        let decision = sub.borrow().clone().unwrap();
        assert_eq!(decision.session_id, "s1");
        assert_eq!(decision.guidance_decision_id, 1);
        assert_eq!(decision.reasoning_cycle_id, 1);
        assert_eq!(decision.screen_observation_id, 10);
        assert_eq!(decision.outcome, Some(GuidanceOutcome::Wait));
        assert_eq!(decision.status, GuidanceDecisionStatus::Completed);
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        engine.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn retained_baseline_cycle_is_not_reprocessed() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(Some(completed("s1", 9, 90)));
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        engine.start("s1".into(), rx, counting_decision(counter.clone(), GuidanceOutcome::Wait), noop_failure).await;

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 0, "the pre-existing retained cycle must not be reprocessed");
        assert!(engine.subscribe().borrow().is_none());

        tx.send(Some(completed("s1", 10, 91))).unwrap();
        wait_until(|| counter.load(Ordering::SeqCst) == 1).await;

        engine.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn wrong_session_id_cycle_is_ignored() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        engine.start("s1".into(), rx, counting_decision(counter.clone(), GuidanceOutcome::Wait), noop_failure).await;
        settle().await;

        tx.send(Some(completed("other-session", 1, 10))).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        assert!(engine.subscribe().borrow().is_none());

        engine.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn non_completed_cycle_status_is_ignored() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        engine.start("s1".into(), rx, counting_decision(counter.clone(), GuidanceOutcome::Wait), noop_failure).await;
        settle().await;

        for status in [ReasoningCycleStatus::Planned, ReasoningCycleStatus::Observing, ReasoningCycleStatus::Cancelled, ReasoningCycleStatus::Failed] {
            tx.send(Some(cycle("s1", 1, 10, status))).unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(counter.load(Ordering::SeqCst), 0, "only a Completed reasoning cycle may trigger a guidance decision");

        engine.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn duplicate_reasoning_cycle_id_is_deduped() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        engine.start("s1".into(), rx, counting_decision(counter.clone(), GuidanceOutcome::Wait), noop_failure).await;
        settle().await;

        tx.send(Some(completed("s1", 5, 50))).unwrap();
        wait_until(|| counter.load(Ordering::SeqCst) == 1).await;

        tx.send(Some(completed("s1", 5, 50))).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 1, "a duplicate reasoning_cycle_id must not trigger a second decision");

        engine.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn distinct_new_cycles_allocate_monotonic_guidance_decision_ids() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        engine.start("s1".into(), rx, counting_decision(counter.clone(), GuidanceOutcome::Wait), noop_failure).await;
        settle().await;
        let sub = engine.subscribe();

        tx.send(Some(completed("s1", 1, 10))).unwrap();
        wait_until(|| sub.borrow().as_ref().is_some_and(|d| d.status == GuidanceDecisionStatus::Completed)).await;
        assert_eq!(sub.borrow().as_ref().unwrap().guidance_decision_id, 1);
        assert_eq!(sub.borrow().as_ref().unwrap().reasoning_cycle_id, 1);

        tx.send(Some(completed("s1", 2, 20))).unwrap();
        wait_until(|| sub.borrow().as_ref().is_some_and(|d| d.reasoning_cycle_id == 2 && d.status == GuidanceDecisionStatus::Completed)).await;
        let d = sub.borrow().clone().unwrap();
        assert_eq!(d.guidance_decision_id, 2, "guidance_decision_id must be monotonic and distinct from reasoning_cycle_id/screen_observation_id");
        assert_eq!(d.screen_observation_id, 20);

        engine.stop_if_session("s1").await;
    }

    #[test]
    fn guidance_decision_id_overflow_is_handled() {
        let counter = AtomicU64::new(u64::MAX);
        assert_eq!(allocate_id(&counter), None);
    }

    #[test]
    fn classify_cycle_covers_every_branch() {
        let c = completed("s1", 5, 50);
        assert!(!classify_cycle(&c, "other", None, None));
        assert!(!classify_cycle(&cycle("s1", 5, 50, ReasoningCycleStatus::Planned), "s1", None, None), "non-Completed status");
        assert!(!classify_cycle(&c, "s1", Some(5), None), "retained baseline");
        assert!(!classify_cycle(&c, "s1", None, Some(5)), "duplicate of last accepted");
        assert!(classify_cycle(&c, "s1", None, None));
        // A baseline match no longer suppresses once something else has already been accepted.
        assert!(classify_cycle(&c, "s1", Some(5), Some(1)));
    }

    #[tokio::test]
    async fn previous_instruction_is_threaded_from_the_prior_guide_decision() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let record: Arc<StdMutex<Vec<Option<String>>>> = Arc::new(StdMutex::new(Vec::new()));
        let (tx, rx) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        // First decision: Guide with instruction "A". Second decision: any outcome; its fake
        // records whatever previous_instruction it was called with.
        let outcomes = Arc::new(StdMutex::new(vec![GuidanceOutcome::Guide { target: "Button".into(), instruction: "A".into() }, GuidanceOutcome::Wait]));
        let counter2 = counter.clone();
        let record2 = record.clone();
        let perform: PerformGuidanceDecision = Arc::new(move |previous| {
            let counter = counter2.clone();
            let record = record2.clone();
            let outcome = outcomes.lock().unwrap().remove(0);
            Box::pin(async move {
                record.lock().unwrap().push(previous);
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(outcome)
            })
        });
        engine.start("s1".into(), rx, perform, noop_failure).await;
        settle().await;

        tx.send(Some(completed("s1", 1, 10))).unwrap();
        wait_until(|| counter.load(Ordering::SeqCst) == 1).await;

        tx.send(Some(completed("s1", 2, 20))).unwrap();
        wait_until(|| counter.load(Ordering::SeqCst) == 2).await;

        let calls = record.lock().unwrap().clone();
        assert_eq!(calls[0], None, "the first decision has no previous instruction");
        assert_eq!(calls[1], Some("A".to_string()), "the second decision must receive the first Guide decision's instruction");

        engine.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn single_flight_coalesces_rapid_churn_to_latest_pending_cycle() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let (tx, rx) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        engine.start("s1".into(), rx, barrier_decision(counter.clone(), barrier.clone(), GuidanceOutcome::Wait), noop_failure).await;
        settle().await;

        tx.send(Some(completed("s1", 10, 100))).unwrap();
        wait_until(|| counter.load(Ordering::SeqCst) == 1).await; // decision for cycle 10 is now parked on the barrier

        tx.send(Some(completed("s1", 11, 101))).unwrap();
        tx.send(Some(completed("s1", 12, 102))).unwrap();
        tx.send(Some(completed("s1", 13, 103))).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await; // let all three arrive & coalesce
        assert_eq!(counter.load(Ordering::SeqCst), 1, "no second decision call while the first is in flight");

        let sub = engine.subscribe();
        barrier.wait().await; // release decision 1 (for cycle 10)
        wait_until(|| sub.borrow().as_ref().is_some_and(|d| d.reasoning_cycle_id == 10)).await;

        barrier.wait().await; // release the coalesced follow-up decision
        wait_until(|| counter.load(Ordering::SeqCst) == 2).await;
        wait_until(|| sub.borrow().as_ref().is_some_and(|d| d.reasoning_cycle_id == 13)).await;
        let final_decision = sub.borrow().clone().unwrap();
        assert_eq!(final_decision.reasoning_cycle_id, 13, "only the latest coalesced cycle (13), not 11 or 12, is processed");
        assert_eq!(counter.load(Ordering::SeqCst), 2, "exactly two decision calls total: 10 and the coalesced 13, never 4");

        engine.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn every_guidance_outcome_round_trips_verbatim() {
        for outcome in [
            GuidanceOutcome::Ignore,
            GuidanceOutcome::Wait,
            GuidanceOutcome::Guide { target: "Wi-Fi toggle".into(), instruction: "Click the Wi-Fi toggle".into() },
            GuidanceOutcome::Complete,
            GuidanceOutcome::Fail,
        ] {
            let (tx, rx) = watch::channel(None);
            let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
            engine.start("s1".into(), rx, canned_decision(Ok(outcome.clone())), noop_failure).await;
            settle().await;

            let mut sub = engine.subscribe();
            tx.send(Some(completed("s1", 1, 10))).unwrap();
            wait_until(|| sub.borrow().as_ref().is_some_and(|d| d.status == GuidanceDecisionStatus::Completed)).await;
            sub.changed().await.ok();
            assert_eq!(sub.borrow().as_ref().unwrap().outcome, Some(outcome));

            engine.stop_if_session("s1").await;
        }
    }

    #[tokio::test]
    async fn per_cycle_failure_is_silently_skipped_and_does_not_escalate() {
        let (tx, rx) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        let (failure_tx, mut failure_rx) = oneshot::channel::<()>();
        let failure_tx = StdMutex::new(Some(failure_tx));
        engine
            .start("s1".into(), rx, canned_decision(Err(())), move || {
                let tx = failure_tx.lock().unwrap().take();
                async move {
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                }
            })
            .await;
        settle().await;

        tx.send(Some(completed("s1", 1, 10))).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        // The transient Planned/Deciding intermediate publish (committed before the LLM call
        // resolves — same "best-effort intermediate" precedent as `reasoning_planner::start_cycle`)
        // may still be visible; what must never appear is a *terminal* Completed decision for a
        // cycle whose LLM call actually failed.
        assert_ne!(engine.subscribe().borrow().as_ref().map(|d| d.status), Some(GuidanceDecisionStatus::Completed), "a per-cycle LLM failure must never publish a Completed GuidanceDecision");
        assert!(failure_rx.try_recv().is_err(), "a per-cycle LLM failure must never escalate the infrastructure-failure callback");

        engine.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn a_good_cycle_after_a_per_cycle_failure_still_decides_normally() {
        let (tx, rx) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        let outcomes = Arc::new(StdMutex::new(vec![Err(()), Ok(GuidanceOutcome::Wait)]));
        let perform: PerformGuidanceDecision = Arc::new(move |_previous| {
            let result = outcomes.lock().unwrap().remove(0);
            Box::pin(async move { result })
        });
        engine.start("s1".into(), rx, perform, noop_failure).await;
        settle().await;

        tx.send(Some(completed("s1", 1, 10))).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_ne!(engine.subscribe().borrow().as_ref().map(|d| d.status), Some(GuidanceDecisionStatus::Completed), "the failed first cycle must never publish a Completed decision");

        let mut sub = engine.subscribe();
        tx.send(Some(completed("s1", 2, 20))).unwrap();
        wait_until(|| sub.borrow().as_ref().is_some_and(|d| d.status == GuidanceDecisionStatus::Completed)).await;
        sub.changed().await.ok();
        assert_eq!(sub.borrow().as_ref().unwrap().reasoning_cycle_id, 2);
        assert_eq!(sub.borrow().as_ref().unwrap().outcome, Some(GuidanceOutcome::Wait));

        engine.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn no_engine_running_means_subscribe_sees_only_none() {
        let engine = LiveShareGuidanceDecisionEngine::new();
        assert!(engine.subscribe().borrow().is_none());
        assert!(!engine.is_running());
    }

    // ==== Cancellation / stop-and-join ====

    #[tokio::test]
    async fn stop_wakes_an_engine_blocked_on_changed_immediately() {
        let (_tx, rx) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        engine.start("s1".into(), rx, canned_decision(Ok(GuidanceOutcome::Wait)), noop_failure).await;
        wait_until(|| engine.is_running()).await;

        tokio::time::timeout(Duration::from_secs(2), engine.stop_if_session("s1")).await.expect("stop must not block waiting for another cycle");
        assert!(!engine.is_running());
    }

    #[tokio::test]
    async fn stop_if_session_on_a_different_session_id_is_a_harmless_no_op() {
        let (_tx, rx) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        engine.start("s1".into(), rx, canned_decision(Ok(GuidanceOutcome::Wait)), noop_failure).await;
        wait_until(|| engine.is_running()).await;

        engine.stop_if_session("unrelated-session").await;
        assert!(engine.is_running(), "an unrelated session_id's stop must never affect the real running engine");

        engine.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn stop_clears_the_published_guidance_decision() {
        let (tx, rx) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        engine.start("s1".into(), rx, canned_decision(Ok(GuidanceOutcome::Wait)), noop_failure).await;
        settle().await;

        let mut sub = engine.subscribe();
        tx.send(Some(completed("s1", 1, 10))).unwrap();
        wait_until(|| sub.borrow().is_some()).await;
        sub.changed().await.ok();

        engine.stop_if_session("s1").await;
        assert!(engine.subscribe().borrow().is_none());
    }

    #[tokio::test]
    async fn stop_during_in_flight_decision_prevents_pending_from_starting() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let (tx, rx) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        engine.start("s1".into(), rx, barrier_decision(counter.clone(), barrier.clone(), GuidanceOutcome::Wait), noop_failure).await;
        settle().await;

        tx.send(Some(completed("s1", 1, 10))).unwrap();
        wait_until(|| counter.load(Ordering::SeqCst) == 1).await; // decision 1 in flight

        tx.send(Some(completed("s1", 2, 20))).unwrap(); // coalesced as pending_latest
        tokio::time::sleep(Duration::from_millis(30)).await;

        tokio::time::timeout(Duration::from_secs(2), engine.stop_if_session("s1")).await.expect("stop must not block indefinitely on an in-flight barrier-parked decision");

        barrier.wait().await; // release decision 1's late completion
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 1, "the pending cycle must never start a new decision after stop");
        assert!(engine.subscribe().borrow().is_none(), "the late completion of a stopped decision must not resurrect a published one");
    }

    // ==== Required Race 1: Session B supersedes A blocked on changed() ====

    #[tokio::test]
    async fn race1_session_b_supersedes_a_blocked_on_changed() {
        let counter_a = Arc::new(StdAtomicU64::new(0));
        let (tx_a, rx_a) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        engine.start("session-a".into(), rx_a, counting_decision(counter_a.clone(), GuidanceOutcome::Wait), noop_failure).await;
        wait_until(|| engine.is_running()).await;
        settle().await;

        let sub = engine.subscribe();
        let (_tx_b, rx_b) = watch::channel(None);
        engine.start("session-b".into(), rx_b, canned_decision(Ok(GuidanceOutcome::Wait)), noop_failure).await; // stops-and-joins A first

        let _ = tx_a.send(Some(completed("session-a", 1, 10))); // A's task has already exited; may fail with no receivers
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(counter_a.load(Ordering::SeqCst), 0, "a superseded session A must never run a guidance decision");
        assert!(sub.borrow().is_none());

        engine.stop_if_session("session-b").await;
    }

    // ==== Required Race 2: A's decision completes after B is current ====

    #[tokio::test]
    async fn race2_late_commit_loses_to_already_current_b() {
        let counter_a = Arc::new(StdAtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let (tx_a, rx_a) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        // `counting_decision` (not `barrier_decision`) here: A's LLM call itself must complete
        // quickly — it's the engine's own `commit_barrier` (parked right after the in-flight
        // future resolves, before `try_commit`) that holds A back, not the LLM call.
        engine.start_with_commit_barrier("session-a".into(), rx_a, counting_decision(counter_a.clone(), GuidanceOutcome::Wait), noop_failure, barrier.clone()).await;
        wait_until(|| engine.is_running()).await;
        settle().await;

        tx_a.send(Some(completed("session-a", 1, 10))).unwrap();
        wait_until(|| counter_a.load(Ordering::SeqCst) == 1).await; // A's decision has resolved and is parked on the commit barrier

        let (_tx_b, rx_b) = watch::channel(None);
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let engine_b = engine.clone();
        let start_b = tokio::spawn(async move {
            let _ = started_tx.send(());
            engine_b.start("session-b".into(), rx_b, canned_decision(Ok(GuidanceOutcome::Wait)), noop_failure).await;
        });
        started_rx.await.unwrap();
        // See `reasoning_planner::tests::race2_late_commit_loses_to_already_current_b`'s own docs
        // on why this extra settle is required before releasing A's barrier.
        settle().await;
        barrier.wait().await; // release A's commit attempt
        start_b.await.unwrap();

        let sub = engine.subscribe();
        assert!(sub.borrow().is_none(), "A's late commit must fail its currency check and publish nothing");

        engine.stop_if_session("session-b").await;
    }

    // ==== Required Race 3: covered by stop_wakes_an_engine_blocked_on_changed_immediately ====

    // ==== Required Race 4: same session_id restarted ====

    #[tokio::test]
    async fn race4_same_session_id_restart_old_generation_cannot_publish() {
        let counter_old = Arc::new(StdAtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let (tx_old, rx_old) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        engine.start_with_commit_barrier("s1".into(), rx_old, counting_decision(counter_old.clone(), GuidanceOutcome::Wait), noop_failure, barrier.clone()).await;
        wait_until(|| engine.is_running()).await;
        settle().await;

        tx_old.send(Some(completed("s1", 1, 10))).unwrap();
        wait_until(|| counter_old.load(Ordering::SeqCst) == 1).await;

        let (_tx_new, rx_new) = watch::channel(None);
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let engine2 = engine.clone();
        let start_new = tokio::spawn(async move {
            let _ = started_tx.send(());
            engine2.start("s1".into(), rx_new, canned_decision(Ok(GuidanceOutcome::Wait)), noop_failure).await; // same session_id, new generation
        });
        started_rx.await.unwrap();
        barrier.wait().await;
        start_new.await.unwrap();

        let sub = engine.subscribe();
        assert!(sub.borrow().is_none(), "the old generation of the same session_id must not publish after being superseded");

        engine.stop_if_session("s1").await;
    }

    // ==== Unexpected infrastructure failure ====

    #[tokio::test]
    async fn reasoning_channel_closing_triggers_the_failure_callback_exactly_once() {
        let (tx, rx) = watch::channel(None);
        let engine = Arc::new(LiveShareGuidanceDecisionEngine::new());
        let (failure_tx, failure_rx) = oneshot::channel::<()>();
        let failure_tx = StdMutex::new(Some(failure_tx));
        engine
            .start("s1".into(), rx, canned_decision(Ok(GuidanceOutcome::Wait)), move || {
                let tx = failure_tx.lock().unwrap().take();
                async move {
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                }
            })
            .await;
        wait_until(|| engine.is_running()).await;

        drop(tx);

        tokio::time::timeout(Duration::from_secs(2), failure_rx).await.expect("failure callback must fire promptly").unwrap();
    }
}
