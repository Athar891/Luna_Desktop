//! Phase 9C: the automatic screen-reasoning *planning* layer — consumes
//! `live_share::LiveShareObservationLoop`'s `ScreenObservationReady` signals (Phase 9B) and, for
//! each one it accepts, runs at most one `observe()`-equivalent visual-context operation at a
//! time (single-flight, latest-wins coalescing), publishing a metadata-only [`ReasoningCycle`].
//! Deliberately stops there: no voice, no overlay, no clicking, no `submit_step` — this module
//! proves the automatic reasoning cycle completes, nothing more. A future Phase 9D decides what a
//! completed cycle's visual context actually means for the user.
//!
//! **Ownership**: lives in `live_share::` (never `commands::`) — mirrors `observation_loop.rs`'s
//! dependency discipline exactly. It is *constructed and driven* entirely by
//! `commands::live_share_session::LiveShareSessionController` (one instance, for the controller's
//! entire lifetime), never by `AppLiveShareRuntime`/`GuidanceRegistry`/`VisionPipeline` — the
//! planner must only run for a *production Live Share session*, a concept only the controller owns.
//!
//! **Why this module never names `VisionRouting`/`DbState`/`TargetIntent`/`LiveShareOrchestrator`**:
//! all of those are `commands::`-adjacent or session-specific concerns. The actual "go run
//! `observe()`" work is injected as a caller-supplied async closure ([`PerformVisualContext`]),
//! built once by the command layer per session start — the exact same pattern
//! `on_infrastructure_failure` already uses to cross this boundary (see `observation_loop.rs`).
//! This keeps the planner fully decoupled and its own test suite fully isolated (no vision/AX
//! harness needed), matching `observation_loop.rs::tests`'s own self-contained style.
//!
//! **Currency model** — identical discipline to `LiveShareObservationLoop` (see that module's own
//! docs for the full deadlock rationale): a running generation's own currency check (`try_commit`)
//! reads a single lock-free `AtomicU64` (`current_generation`), never re-acquiring `inner`'s mutex.
//! `start()`/`stop_if_session()` hold `inner`'s lock across a bounded stop-and-join of the
//! *previous* generation's task; if the running task's own currency check also needed `inner`'s
//! lock, a task paused mid-cycle (deliberately held there by a test barrier — see Required Races 2
//! and 4) would deadlock against the very `stop_and_join` call waiting for it to finish.
use super::observation_loop::ScreenObservationReady;
use serde::Serialize;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, Mutex as AsyncMutex, Notify};

/// How long `start`/`stop_if_session` will wait for a cancelled planner generation to actually
/// exit before aborting it outright — the same bounded-shutdown pattern
/// `guidance::GuidanceRegistry`/`screen_state::ScreenStateDetector`/`LiveShareObservationLoop` use.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// `current_generation`'s sentinel meaning "no generation is currently installed" — `0` is safe
/// because real generations always start at `1` (`next_generation.fetch_add(1, ..) + 1`).
const NO_GENERATION: u64 = 0;

/// The injected, caller-supplied per-cycle visual-context operation. Built in the command layer so
/// `VisionRouting`/`current_vision_routing`/`DbState`/`TargetIntent`/`LiveShareOrchestrator::observe`
/// all stay out of `live_share::` (the one-way dependency rule `live_share::mod` documents). Called
/// at most once per accepted cycle; must resolve routing fresh on every invocation (Phase 8C.6's
/// "read fresh from SQLite for every visual request" principle) — never memoized across calls.
///
/// `Ok(())` means the visual-context operation completed (any resolution outcome —
/// Resolved/NoMatch/Ambiguous all count as "observe() succeeded" for this phase's purposes: Phase
/// 9C never acts differently on the specific outcome, it only proves the cycle ran). `Err(..)`
/// means the operation itself failed — see `VisualContextFailure` for the two distinct reasons —
/// either way a non-fatal, per-cycle outcome, never escalated to session failure.
pub type PerformVisualContext = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<(), VisualContextFailure>> + Send>> + Send + Sync>;

/// Phase 9F.S1: why a `PerformVisualContext` call did not complete — kept distinct from a single
/// bare `()` specifically so the reasoning cycle's own terminal status can tell expected, transient
/// currency loss apart from a genuine error (see `ReasoningCycleStatus::Cancelled` vs `::Failed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisualContextFailure {
    /// A genuine error (vision unavailable, AX read failed, no orchestrator available this cycle,
    /// etc.).
    Failed,
    /// The capture-source generation changed while `observe()` was in flight (e.g. the user
    /// switched applications) — the underlying `LiveShareOrchestrator` correctly rejected a
    /// now-obsolete result rather than letting it commit; see
    /// `live_share::LiveShareError::CaptureGenerationChanged`. Expected during normal navigation,
    /// not a real failure — a subsequent, newer `ScreenObservationReady` naturally drives the next
    /// cycle via this planner's own single-flight/latest-wins coalescing.
    Superseded,
}

/// Monotonic, overflow-checked, never reused — identical discipline to
/// `observation_loop::allocate_id`/`commands::live_share_session::allocate_step_id`.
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

/// Accept/reject verdict for one incoming `ScreenObservationReady` — pure and independently
/// testable (see `classify_observation`), separate from the lock-free generation currency guard
/// applied in the task loop itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningDecision {
    /// Wrong session, the pre-existing retained baseline, or a duplicate `screen_observation_id`.
    Ignore,
    /// A cycle is already in flight — stored as the single pending-latest observation, coalescing
    /// any further arrivals until the in-flight cycle finishes.
    Defer,
    /// Accepted: a `reasoning_cycle_id` is allocated and a cycle starts.
    RequestVisualContext,
}

/// Lifecycle status of one reasoning cycle — mirrors `LiveShareSessionStatus`/`LiveShareStepStatus`'s
/// own "status is lifecycle, not outcome" convention. `Completed` covers every non-error visual
/// resolution outcome (Resolved/NoMatch/Ambiguous) — Phase 9C does not yet act differently on which
/// one occurred. `PerformVisualContext` returning `Err(VisualContextFailure::Failed)` (or an
/// infrastructure failure) produces `Failed`; `Err(VisualContextFailure::Superseded)` — a
/// capture-source generation change mid-flight — produces `Cancelled` instead (Phase 9F.S1): both
/// are non-actionable to Phase 9D's classifier the same way, but `Cancelled` records that this was
/// expected, transient currency loss during normal navigation, not a genuine per-cycle error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningCycleStatus {
    Planned,
    Observing,
    Completed,
    Cancelled,
    Failed,
}

/// The published record of one *processed* cycle — never published for Ignored/Deferred
/// observations (see `classify_observation`) or for a superseded/discarded late commit (see
/// `try_commit`). `reasoning_cycle_id` is the planner's own independent identity layer, distinct
/// from `screen_observation_id` (the triggering Phase 9B signal, kept here for correlation only)
/// and from the visual pipeline's own `observation_request_id`/`vision_request_id` (a completely
/// different layer — see `live_share::mod`'s four-layer correlation model docs). Metadata-only —
/// safe to log, safe to hold in application state indefinitely.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReasoningCycle {
    pub session_id: String,
    pub reasoning_cycle_id: u64,
    pub screen_observation_id: u64,
    pub stable_state_id: u64,
    pub frame_sequence: u64,
    /// Always `RequestVisualContext` for a published cycle today — `Ignore`/`Defer` never allocate
    /// an id or publish. Kept as an explicit field (rather than implied) so a future consumer never
    /// has to assume it.
    pub decision: ReasoningDecision,
    pub status: ReasoningCycleStatus,
}

struct ActivePlanner {
    session_id: String,
    generation: u64,
    stop_notify: Arc<Notify>,
    handle: tauri::async_runtime::JoinHandle<()>,
}

/// Owns at most one running reasoning-planner generation and the latest published
/// [`ReasoningCycle`] (or `None`, if nothing has been processed / the last session ended). See the
/// module docs for the currency/locking discipline — identical shape to
/// `live_share::LiveShareObservationLoop`, deliberately not reinvented.
pub struct LiveShareReasoningPlanner {
    inner: AsyncMutex<Option<ActivePlanner>>,
    /// Lock-free currency check — see the module docs. Always kept in sync with `inner`'s own
    /// generation: set to the new generation *before* `inner`'s lock is even acquired in
    /// `start()`, and reset to `NO_GENERATION` while still holding `inner`'s lock in
    /// `stop_if_session()`.
    current_generation: AtomicU64,
    next_generation: AtomicU64,
    next_reasoning_cycle_id: AtomicU64,
    latest_tx: watch::Sender<Option<ReasoningCycle>>,
    latest_rx: watch::Receiver<Option<ReasoningCycle>>,
}

impl LiveShareReasoningPlanner {
    pub fn new() -> Self {
        let (latest_tx, latest_rx) = watch::channel(None);
        Self { inner: AsyncMutex::new(None), current_generation: AtomicU64::new(NO_GENERATION), next_generation: AtomicU64::new(0), next_reasoning_cycle_id: AtomicU64::new(0), latest_tx, latest_rx }
    }

    /// Never a Tauri event — internal Rust-to-Rust orchestration is authoritative (see the module
    /// docs). A fresh subscriber may immediately observe whatever the latest committed cycle
    /// already is (standard `watch` semantics, matching `LiveShareObservationLoop::subscribe`'s own
    /// behavior). A consumer must still compare `session_id` against its own expected session
    /// before acting: a session it has already moved on from may still be the last-published value
    /// until the next session's own commit or teardown clears it.
    pub fn subscribe(&self) -> watch::Receiver<Option<ReasoningCycle>> {
        self.latest_rx.clone()
    }

    /// Starts a fresh planner generation for `session_id`, atomically replacing whatever generation
    /// was previously running — mirrors `LiveShareObservationLoop::start`'s exact discipline (stop-
    /// and-join the old generation fully before installing the new one, under one lock acquisition,
    /// so two generations can never both be considered current). Does not wait for a first cycle —
    /// returns as soon as the new generation's task is spawned.
    ///
    /// `on_infrastructure_failure` fires at most once, from a **detached** task (never the
    /// planner's own task), only for a genuinely unexpected failure (`reasoning_cycle_id`
    /// exhaustion, or the upstream observation channel closing) — never for ordinary cancellation
    /// or a per-cycle `PerformVisualContext` failure. Detaching is what lets the caller
    /// (`LiveShareSessionController`) safely make this callback call all the way back into
    /// `fail_session` — which itself calls `stop_if_session` on *this* planner — without the
    /// planner task ever awaiting its own join.
    pub async fn start<G, GFut>(self: &Arc<Self>, session_id: String, observation_rx: watch::Receiver<Option<ScreenObservationReady>>, perform_visual_context: PerformVisualContext, on_infrastructure_failure: G)
    where
        G: FnOnce() -> GFut + Send + 'static,
        GFut: Future<Output = ()> + Send + 'static,
    {
        self.start_inner(session_id, observation_rx, perform_visual_context, on_infrastructure_failure, None).await;
    }

    /// `commit_barrier` is a private, always-present (never `#[cfg(test)]`-gated — attributes on
    /// individual call arguments aren't stable syntax) parameter: `None` in every production call
    /// path (`start`, above), `Some(..)` only from the `#[cfg(test)]`-gated
    /// `start_with_commit_barrier` entry point below.
    async fn start_inner<G, GFut>(
        self: &Arc<Self>,
        session_id: String,
        observation_rx: watch::Receiver<Option<ScreenObservationReady>>,
        perform_visual_context: PerformVisualContext,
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
        // Clears whatever the *previous* generation last published — including a legitimate
        // `Planned`/`Observing` intermediate publish that succeeded before this new generation
        // took over (only a cycle's *final* status is currency-gated by `try_commit`; an
        // intermediate one commits unconditionally, since it can never itself be "late" — it can
        // only become stale *afterward*, exactly like right now). Without this, a superseded
        // generation's last intermediate state would linger in `subscribe()` forever, since the
        // generation whose final commit would have overwritten it never gets to run.
        let _ = self.latest_tx.send(None);

        let mut guard = self.inner.lock().await;
        if let Some(active) = guard.take() {
            stop_and_join(active).await;
        }

        let stop_notify = Arc::new(Notify::new());
        let owner = self.clone();
        let sid = session_id.clone();
        let handle = tauri::async_runtime::spawn(run_reasoning_loop(owner, generation, sid, observation_rx, stop_notify.clone(), perform_visual_context, on_infrastructure_failure, commit_barrier));

        *guard = Some(ActivePlanner { session_id, generation, stop_notify, handle });
    }

    #[cfg(test)]
    async fn start_with_commit_barrier<G, GFut>(
        self: &Arc<Self>,
        session_id: String,
        observation_rx: watch::Receiver<Option<ScreenObservationReady>>,
        perform_visual_context: PerformVisualContext,
        on_infrastructure_failure: G,
        barrier: Arc<tokio::sync::Barrier>,
    ) where
        G: FnOnce() -> GFut + Send + 'static,
        GFut: Future<Output = ()> + Send + 'static,
    {
        self.start_inner(session_id, observation_rx, perform_visual_context, on_infrastructure_failure, Some(barrier)).await;
    }

    /// Stops the planner only if it's still running for `session_id` — a late/stale caller (whose
    /// own session has already been superseded) must never stop a newer session's planner, matching
    /// `commands::live_share_session::LiveShareSessionController::finish_session`'s own
    /// ownership-guard discipline for exactly the same reason. Also clears the published latest
    /// cycle, since it necessarily belonged to the session just stopped.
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
    /// still current at the moment of the check (and, if so, the cycle was published).
    fn try_commit(&self, generation: u64, cycle: ReasoningCycle) -> bool {
        if self.current_generation.load(Ordering::SeqCst) != generation {
            return false;
        }
        let _ = self.latest_tx.send(Some(cycle));
        true
    }

    #[cfg(test)]
    fn is_running(&self) -> bool {
        self.current_generation.load(Ordering::SeqCst) != NO_GENERATION
    }
}

impl Default for LiveShareReasoningPlanner {
    fn default() -> Self {
        Self::new()
    }
}

async fn stop_and_join(active: ActivePlanner) {
    let sid = active.session_id.clone();
    active.stop_notify.notify_one();
    let mut handle = active.handle;
    tokio::select! {
        res = &mut handle => {
            match res {
                Ok(()) => eprintln!("live_share_reasoning planner stopped session_id={sid}"),
                Err(e) => eprintln!("live_share_reasoning planner join error session_id={sid} error={e}"),
            }
        }
        _ = tokio::time::sleep(STOP_TIMEOUT) => {
            handle.abort();
            eprintln!("live_share_reasoning planner stop timed out after {STOP_TIMEOUT:?}, aborted session_id={sid}");
        }
    }
}

/// Pure accept/reject classifier — independently unit-testable. See `ReasoningDecision`'s own docs
/// for each branch's meaning. The retained-baseline rule mirrors
/// `observation_loop::run_observation_loop`'s own initial-state rule exactly: a freshly-subscribed
/// `watch::Receiver`'s first `changed()` always fires immediately with whatever was already
/// published (see that module's docs on why), so the very first delivered observation must be
/// compared against a synchronously-captured baseline before being treated as fresh evidence.
fn classify_observation(obs: &ScreenObservationReady, expected_session_id: &str, baseline_screen_observation_id: Option<u64>, last_accepted_screen_observation_id: Option<u64>, cycle_in_flight: bool) -> ReasoningDecision {
    if obs.session_id != expected_session_id {
        return ReasoningDecision::Ignore;
    }
    if Some(obs.screen_observation_id) == baseline_screen_observation_id && last_accepted_screen_observation_id.is_none() {
        return ReasoningDecision::Ignore;
    }
    if Some(obs.screen_observation_id) == last_accepted_screen_observation_id {
        return ReasoningDecision::Ignore;
    }
    if cycle_in_flight {
        return ReasoningDecision::Defer;
    }
    ReasoningDecision::RequestVisualContext
}

/// The terminal result of one in-flight cycle's `PerformVisualContext` call.
struct CycleOutcome {
    reasoning_cycle_id: u64,
    screen_observation_id: u64,
    stable_state_id: u64,
    frame_sequence: u64,
    status: ReasoningCycleStatus,
}

impl CycleOutcome {
    fn into_cycle(self, session_id: &str) -> ReasoningCycle {
        ReasoningCycle {
            session_id: session_id.to_string(),
            reasoning_cycle_id: self.reasoning_cycle_id,
            screen_observation_id: self.screen_observation_id,
            stable_state_id: self.stable_state_id,
            frame_sequence: self.frame_sequence,
            decision: ReasoningDecision::RequestVisualContext,
            status: self.status,
        }
    }
}

type InFlight = Pin<Box<dyn Future<Output = CycleOutcome> + Send>>;

/// Awaits whichever in-flight cycle future is currently stored, or never resolves if none is —
/// the standard zero-dependency idiom for "this `select!` branch is inert when there's nothing to
/// drive" (avoids pulling in `futures::future::OptionFuture` for one call site). Mirrors
/// `stop_and_join`'s own `&mut handle` awaiting pattern — `Pin<Box<dyn Future + Send>>` is `Unpin`
/// (boxing always is), so `&mut InFlight` itself implements `Future` via the stdlib's blanket impl.
async fn drive(in_flight: &mut Option<InFlight>) -> CycleOutcome {
    match in_flight {
        Some(fut) => fut.await,
        None => std::future::pending().await,
    }
}

/// Allocates a `reasoning_cycle_id` (only ever here — never for Ignored/Deferred/coalesced-away
/// observations) and installs the in-flight future for `obs`. Publishes `Planned` then `Observing`
/// before the operation actually starts — intermediate, best-effort publications (their own
/// `try_commit` result is intentionally ignored: if this generation has *just* been superseded, the
/// final terminal-status commit will correctly fail too, so nothing incorrect can ever surface from
/// a stale intermediate publish being silently dropped).
fn start_cycle(owner: &Arc<LiveShareReasoningPlanner>, generation: u64, session_id: &str, obs: ScreenObservationReady, perform_visual_context: &PerformVisualContext, last_accepted: &mut Option<u64>, in_flight: &mut Option<InFlight>) -> Result<(), ()> {
    let reasoning_cycle_id = allocate_id(&owner.next_reasoning_cycle_id).ok_or(())?;
    *last_accepted = Some(obs.screen_observation_id);

    let base = ReasoningCycle { session_id: session_id.to_string(), reasoning_cycle_id, screen_observation_id: obs.screen_observation_id, stable_state_id: obs.stable_state_id, frame_sequence: obs.frame_sequence, decision: ReasoningDecision::RequestVisualContext, status: ReasoningCycleStatus::Planned };
    let _ = owner.try_commit(generation, base.clone());
    let _ = owner.try_commit(generation, ReasoningCycle { status: ReasoningCycleStatus::Observing, ..base });

    let ctx = perform_visual_context.clone();
    let stable_state_id = obs.stable_state_id;
    let frame_sequence = obs.frame_sequence;
    let screen_observation_id = obs.screen_observation_id;
    *in_flight = Some(Box::pin(async move {
        let status = match ctx().await {
            Ok(()) => ReasoningCycleStatus::Completed,
            Err(VisualContextFailure::Superseded) => ReasoningCycleStatus::Cancelled,
            Err(VisualContextFailure::Failed) => ReasoningCycleStatus::Failed,
        };
        CycleOutcome { reasoning_cycle_id, screen_observation_id, stable_state_id, frame_sequence, status }
    }));
    Ok(())
}

/// Event-driven only: waits on `observation_rx.changed()`, the in-flight cycle future (if any), and
/// `stop_notify.notified()` — no polling, no timer. `biased` ordering checks cancellation first on
/// every wakeup, so a stop that races with an already-ready observation or a just-finished cycle
/// always wins (Required Race 1/3); the `try_commit` currency re-check right before publication is
/// what additionally protects a generation that has *already* decided to publish before it was
/// superseded (Required Race 2/4). Single-flight: while a cycle is in flight, further accepted
/// observations only ever replace `pending_latest` (bounded to one) — never queued, never run
/// concurrently (Required Race 5). Stopping while a cycle is in flight drops (cancels) its future
/// immediately, without waiting for it to finish (Required Race 6).
#[allow(clippy::too_many_arguments)]
async fn run_reasoning_loop<G, GFut>(owner: Arc<LiveShareReasoningPlanner>, generation: u64, session_id: String, mut observation_rx: watch::Receiver<Option<ScreenObservationReady>>, stop_notify: Arc<Notify>, perform_visual_context: PerformVisualContext, on_infrastructure_failure: G, commit_barrier: Option<Arc<tokio::sync::Barrier>>)
where
    G: FnOnce() -> GFut + Send + 'static,
    GFut: Future<Output = ()> + Send + 'static,
{
    let baseline = observation_rx.borrow().as_ref().map(|o| o.screen_observation_id);
    let mut last_accepted: Option<u64> = None;
    let mut pending_latest: Option<ScreenObservationReady> = None;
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
                if !owner.try_commit(generation, outcome.into_cycle(&session_id)) {
                    break; // superseded — a newer generation is already current
                }
                if let Some(next) = pending_latest.take() {
                    if start_cycle(&owner, generation, &session_id, next, &perform_visual_context, &mut last_accepted, &mut in_flight).is_err() {
                        eprintln!("live_share_reasoning reasoning_cycle_id exhausted session_id={session_id}");
                        tauri::async_runtime::spawn(on_infrastructure_failure());
                        break;
                    }
                }
            }
            changed = observation_rx.changed() => {
                match changed {
                    Ok(()) => {
                        let Some(obs) = observation_rx.borrow_and_update().clone() else { continue };
                        if owner.current_generation.load(Ordering::SeqCst) != generation {
                            break; // superseded — do not even classify a stale generation's input
                        }
                        match classify_observation(&obs, &session_id, baseline, last_accepted, in_flight.is_some()) {
                            ReasoningDecision::Ignore => {}
                            ReasoningDecision::Defer => { pending_latest = Some(obs); }
                            ReasoningDecision::RequestVisualContext => {
                                if start_cycle(&owner, generation, &session_id, obs, &perform_visual_context, &mut last_accepted, &mut in_flight).is_err() {
                                    eprintln!("live_share_reasoning reasoning_cycle_id exhausted session_id={session_id}");
                                    tauri::async_runtime::spawn(on_infrastructure_failure());
                                    break;
                                }
                            }
                        }
                    }
                    Err(_) => {
                        // All senders dropped — in production this only happens if the whole
                        // `LiveShareObservationLoop` (a controller-owned singleton) is itself
                        // dropped, i.e. app shutdown. Still surfaced as an unexpected failure via a
                        // detached task, exactly like id exhaustion above.
                        eprintln!("live_share_reasoning observation channel closed unexpectedly session_id={session_id}");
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

    fn obs(session_id: &str, screen_observation_id: u64, stable_state_id: u64, frame_sequence: u64) -> ScreenObservationReady {
        ScreenObservationReady { session_id: session_id.to_string(), screen_observation_id, stable_state_id, frame_sequence }
    }

    fn noop_failure() -> impl Future<Output = ()> + Send + 'static {
        async {}
    }

    /// Returns a fixed result immediately — the isolated analogue of a canned vision response.
    fn canned_context(result: Result<(), VisualContextFailure>) -> PerformVisualContext {
        Arc::new(move || Box::pin(async move { result }))
    }

    /// Increments `counter` on every call, then returns `Ok(())` immediately.
    fn counting_context(counter: Arc<StdAtomicU64>) -> PerformVisualContext {
        Arc::new(move || {
            let counter = counter.clone();
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
    }

    /// Increments `counter`, then blocks on `barrier` before resolving — the isolated analogue of
    /// `FakeVisionProvider::with_barrier`, letting a test deterministically park a cycle mid-flight
    /// without any real vision/AX stack.
    fn barrier_context(counter: Arc<StdAtomicU64>, barrier: Arc<Barrier>) -> PerformVisualContext {
        Arc::new(move || {
            let counter = counter.clone();
            let barrier = barrier.clone();
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                barrier.wait().await;
                Ok(())
            })
        })
    }

    /// Phase 9F.S1: the FIRST call increments `counter`, blocks on `barrier`, then resolves to
    /// `Err(VisualContextFailure::Superseded)` — the isolated analogue of a capture-generation
    /// change being detected mid-`observe()`. Every subsequent call resolves immediately to
    /// `Ok(())` — the isolated analogue of the next (latest) observation's own resolve succeeding
    /// normally against the new generation.
    fn superseded_then_ok_context(counter: Arc<StdAtomicU64>, barrier: Arc<Barrier>) -> PerformVisualContext {
        Arc::new(move || {
            let counter = counter.clone();
            let barrier = barrier.clone();
            Box::pin(async move {
                let call_number = counter.fetch_add(1, Ordering::SeqCst);
                if call_number == 0 {
                    barrier.wait().await;
                    Err(VisualContextFailure::Superseded)
                } else {
                    Ok(())
                }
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

    /// A spawned generation's task needs a genuine chance to actually run (reach its `select!`
    /// loop and capture its own baseline via `observation_rx.borrow()`) before a test's very next
    /// synchronous line sends the "first" observation — `start()`/`start_with_commit_barrier()`
    /// returning does not itself guarantee the spawned task has been scheduled yet (it runs on
    /// `tauri::async_runtime`'s own runtime, independent of this test's). Not a race-proving sleep
    /// (none of the Required Races rely on this — they all use `Notify`/`oneshot`/`Barrier` for
    /// their own ordering-critical steps); this is purely test setup settling, the same role
    /// `commands::live_share_session::tests`' own harness-driven tests give real async subsystems
    /// time to start via `wait_until` polling.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // ==== Core behavior ====

    #[tokio::test]
    async fn first_observation_triggers_exactly_one_cycle() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        planner.start("s1".into(), rx, counting_context(counter.clone()), noop_failure).await;
        settle().await;

        let mut sub = planner.subscribe();
        tx.send(Some(obs("s1", 1, 10, 100))).unwrap();

        wait_until(|| sub.borrow().as_ref().is_some_and(|c| c.status == ReasoningCycleStatus::Completed)).await;
        sub.changed().await.ok();
        let cycle = sub.borrow().clone().unwrap();
        assert_eq!(cycle.session_id, "s1");
        assert_eq!(cycle.reasoning_cycle_id, 1);
        assert_eq!(cycle.screen_observation_id, 1);
        assert_eq!(cycle.stable_state_id, 10);
        assert_eq!(cycle.frame_sequence, 100);
        assert_eq!(cycle.decision, ReasoningDecision::RequestVisualContext);
        assert_eq!(cycle.status, ReasoningCycleStatus::Completed);
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        planner.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn retained_baseline_observation_is_not_reprocessed() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(Some(obs("s1", 9, 90, 500)));
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        planner.start("s1".into(), rx, counting_context(counter.clone()), noop_failure).await;

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 0, "the pre-existing retained observation must not be reprocessed");
        assert!(planner.subscribe().borrow().is_none());

        // A genuinely new observation is accepted normally.
        tx.send(Some(obs("s1", 10, 91, 501))).unwrap();
        wait_until(|| counter.load(Ordering::SeqCst) == 1).await;

        planner.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn wrong_session_id_observation_is_ignored() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        planner.start("s1".into(), rx, counting_context(counter.clone()), noop_failure).await;
        settle().await;

        tx.send(Some(obs("other-session", 1, 10, 100))).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        assert!(planner.subscribe().borrow().is_none());

        planner.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn duplicate_screen_observation_id_is_deduped() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        planner.start("s1".into(), rx, counting_context(counter.clone()), noop_failure).await;
        settle().await;

        tx.send(Some(obs("s1", 5, 50, 100))).unwrap();
        wait_until(|| counter.load(Ordering::SeqCst) == 1).await;

        // Same screen_observation_id republished (a reconfirmation upstream) — must not reprocess.
        tx.send(Some(obs("s1", 5, 50, 101))).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 1, "a duplicate screen_observation_id must not trigger a second cycle");

        planner.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn distinct_new_observations_allocate_monotonic_reasoning_cycle_ids() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let (tx, rx) = watch::channel(None);
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        planner.start("s1".into(), rx, counting_context(counter.clone()), noop_failure).await;
        settle().await;
        let sub = planner.subscribe();

        tx.send(Some(obs("s1", 1, 10, 100))).unwrap();
        wait_until(|| sub.borrow().as_ref().is_some_and(|c| c.status == ReasoningCycleStatus::Completed)).await;
        assert_eq!(sub.borrow().as_ref().unwrap().reasoning_cycle_id, 1);

        tx.send(Some(obs("s1", 2, 20, 200))).unwrap();
        wait_until(|| sub.borrow().as_ref().is_some_and(|c| c.screen_observation_id == 2 && c.status == ReasoningCycleStatus::Completed)).await;
        assert_eq!(sub.borrow().as_ref().unwrap().reasoning_cycle_id, 2, "reasoning_cycle_id must be monotonic and distinct from screen_observation_id");

        planner.stop_if_session("s1").await;
    }

    #[test]
    fn reasoning_cycle_id_overflow_is_handled() {
        let counter = AtomicU64::new(u64::MAX);
        assert_eq!(allocate_id(&counter), None);
    }

    #[test]
    fn classify_observation_covers_every_branch() {
        let o = obs("s1", 5, 50, 100);
        assert_eq!(classify_observation(&o, "other", None, None, false), ReasoningDecision::Ignore);
        assert_eq!(classify_observation(&o, "s1", Some(5), None, false), ReasoningDecision::Ignore, "retained baseline");
        assert_eq!(classify_observation(&o, "s1", None, Some(5), false), ReasoningDecision::Ignore, "duplicate of last accepted");
        assert_eq!(classify_observation(&o, "s1", None, None, true), ReasoningDecision::Defer);
        assert_eq!(classify_observation(&o, "s1", None, None, false), ReasoningDecision::RequestVisualContext);
        // A baseline match no longer suppresses once something else has already been accepted.
        assert_eq!(classify_observation(&o, "s1", Some(5), Some(1), false), ReasoningDecision::RequestVisualContext);
    }

    /// Also serves as Phase 9F.S1 Required Test 6 (repeated churn stays bounded): three rapid
    /// arrivals while a cycle is in flight coalesce to exactly one pending-latest slot — the same
    /// bounded-queue property a burst of capture-generation-driven observations relies on, since
    /// from this planner's own point of view a generation churn is indistinguishable from any
    /// other rapid sequence of new observations.
    #[tokio::test]
    async fn single_flight_coalesces_rapid_churn_to_latest_pending_observation() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let (tx, rx) = watch::channel(None);
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        planner.start("s1".into(), rx, barrier_context(counter.clone(), barrier.clone()), noop_failure).await;
        settle().await;

        tx.send(Some(obs("s1", 10, 100, 1000))).unwrap();
        wait_until(|| counter.load(Ordering::SeqCst) == 1).await; // cycle for obs 10 is now parked on the barrier

        tx.send(Some(obs("s1", 11, 101, 1001))).unwrap();
        tx.send(Some(obs("s1", 12, 102, 1002))).unwrap();
        tx.send(Some(obs("s1", 13, 103, 1003))).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await; // let all three arrive & coalesce
        assert_eq!(counter.load(Ordering::SeqCst), 1, "no second observe call while the first is in flight");

        let sub = planner.subscribe();
        barrier.wait().await; // release cycle 1 (for obs 10)
        wait_until(|| sub.borrow().as_ref().is_some_and(|c| c.screen_observation_id == 10)).await;

        barrier.wait().await; // release the coalesced follow-up cycle
        wait_until(|| counter.load(Ordering::SeqCst) == 2).await;
        wait_until(|| sub.borrow().as_ref().is_some_and(|c| c.screen_observation_id == 13)).await;
        let final_cycle = sub.borrow().clone().unwrap();
        assert_eq!(final_cycle.screen_observation_id, 13, "only the latest coalesced observation (13), not 11 or 12, is processed");
        assert_eq!(counter.load(Ordering::SeqCst), 2, "exactly two observe calls total: 10 and the coalesced 13, never 4");

        planner.stop_if_session("s1").await;
    }

    /// Phase 9F.S1 Required Test 5a — a lone capture-generation supersession (no second cycle to
    /// race against) is published as `Cancelled`, never `Failed`, and never escalates as an
    /// infrastructure failure. This isolates the status-mapping proof from the latest-wins proof
    /// below, since with a genuine second cycle in flight the `Cancelled` publish for the old
    /// cycle and the `Planned`/`Observing`/`Completed` publishes for the new cycle can happen in
    /// the same uninterrupted task poll (the fake's second call resolves without ever yielding),
    /// meaning the single-slot watch channel may never surface the intermediate `Cancelled` value
    /// to an outside observer — that is an artifact of the test's own polling, not a bug in the
    /// planner, so this test proves the mapping directly instead of racing to observe it.
    #[tokio::test]
    async fn superseded_visual_context_is_published_as_cancelled_not_failed() {
        let (failure_tx, mut failure_rx) = oneshot::channel::<()>();
        let failure_tx = StdMutex::new(Some(failure_tx));
        let (tx, rx) = watch::channel(None);
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        planner
            .start("s1".into(), rx, canned_context(Err(VisualContextFailure::Superseded)), move || {
                let tx = failure_tx.lock().unwrap().take();
                async move {
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                }
            })
            .await;
        settle().await;

        let sub = planner.subscribe();
        tx.send(Some(obs("s1", 1, 10, 100))).unwrap();
        wait_until(|| sub.borrow().as_ref().is_some_and(|c| c.screen_observation_id == 1 && c.status == ReasoningCycleStatus::Cancelled)).await;

        assert!(failure_rx.try_recv().is_err(), "a capture-generation supersession must never escalate as an infrastructure failure");

        planner.stop_if_session("s1").await;
        let _ = failure_rx;
    }

    /// Phase 9F.S1 Required Test 5b — while an old cycle is being superseded, the latest pending
    /// observation still wins and reaches `Completed` — exactly one actionable cycle for Phase 9D
    /// to pick up. (The `Cancelled` status mapping itself is proven independently by
    /// `superseded_visual_context_is_published_as_cancelled_not_failed` above — see that test's
    /// doc comment for why this test does not also assert on the transient intermediate state.)
    #[tokio::test]
    async fn generation_supersession_loses_and_latest_pending_observation_still_completes() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let (failure_tx, mut failure_rx) = oneshot::channel::<()>();
        let failure_tx = StdMutex::new(Some(failure_tx));
        let (tx, rx) = watch::channel(None);
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        planner
            .start("s1".into(), rx, superseded_then_ok_context(counter.clone(), barrier.clone()), move || {
                let tx = failure_tx.lock().unwrap().take();
                async move {
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                }
            })
            .await;
        settle().await;

        let sub = planner.subscribe();
        tx.send(Some(obs("s1", 1, 10, 100))).unwrap();
        wait_until(|| counter.load(Ordering::SeqCst) == 1).await; // cycle for obs 1 is now parked on the barrier

        // A newer observation arrives (the "capture generation changed, latest screen observed"
        // signal in the real pipeline) while the old cycle is still blocked — coalesces as
        // pending-latest, matching single-flight discipline.
        tx.send(Some(obs("s1", 2, 20, 200))).unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        barrier.wait().await; // release the superseded cycle; obs 1 -> Cancelled, then obs 2 starts
        // and (per the fake) resolves without yielding, so only the final Completed(2) is
        // guaranteed observable here — see Required Test 5a for the Cancelled mapping proof.
        wait_until(|| sub.borrow().as_ref().is_some_and(|c| c.screen_observation_id == 2 && c.status == ReasoningCycleStatus::Completed)).await;
        let latest = sub.borrow().clone().unwrap();
        assert_eq!(latest.status, ReasoningCycleStatus::Completed, "the newest pending observation must still complete normally after the old one is superseded");
        assert_eq!(counter.load(Ordering::SeqCst), 2, "exactly two cycles: the superseded one and the winning latest one");

        assert!(failure_rx.try_recv().is_err(), "a capture-generation supersession must never escalate as an infrastructure failure");

        planner.stop_if_session("s1").await;
        let _ = failure_rx; // keep alive until here so a spurious late fire would still be observed
    }

    #[tokio::test]
    async fn no_planner_running_means_subscribe_sees_only_none() {
        let planner = LiveShareReasoningPlanner::new();
        assert!(planner.subscribe().borrow().is_none());
        assert!(!planner.is_running());
    }

    // ==== Cancellation / stop-and-join ====

    #[tokio::test]
    async fn stop_wakes_a_planner_blocked_on_changed_immediately() {
        let (_tx, rx) = watch::channel(None);
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        planner.start("s1".into(), rx, canned_context(Ok(())), noop_failure).await;
        wait_until(|| planner.is_running()).await;

        tokio::time::timeout(Duration::from_secs(2), planner.stop_if_session("s1")).await.expect("stop must not block waiting for another observation");
        assert!(!planner.is_running());
    }

    #[tokio::test]
    async fn stop_if_session_on_a_different_session_id_is_a_harmless_no_op() {
        let (_tx, rx) = watch::channel(None);
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        planner.start("s1".into(), rx, canned_context(Ok(())), noop_failure).await;
        wait_until(|| planner.is_running()).await;

        planner.stop_if_session("unrelated-session").await;
        assert!(planner.is_running(), "an unrelated session_id's stop must never affect the real running planner");

        planner.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn stop_clears_the_published_reasoning_cycle() {
        let (tx, rx) = watch::channel(None);
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        planner.start("s1".into(), rx, canned_context(Ok(())), noop_failure).await;
        settle().await;

        let mut sub = planner.subscribe();
        tx.send(Some(obs("s1", 1, 10, 100))).unwrap();
        wait_until(|| sub.borrow().is_some()).await;
        sub.changed().await.ok();

        planner.stop_if_session("s1").await;
        assert!(planner.subscribe().borrow().is_none());
    }

    /// Required Race 6: a cycle is in flight (parked on a barrier), the session is stopped, then
    /// released — the stopped planner must not have already started, and must never start, another
    /// cycle from a pending-latest observation.
    ///
    /// Also serves as Phase 9F.S1 Required Test 7 (stop during generation supersession): this
    /// planner's own currency/stop discipline is identical regardless of *why* the in-flight
    /// cycle's `PerformVisualContext` call would eventually resolve (ordinary success, a genuine
    /// failure, or a capture-generation supersession) — `stop_if_session` invalidates currency
    /// before any of those outcomes can commit, which this test already proves for the barrier-
    /// released case.
    #[tokio::test]
    async fn stop_during_in_flight_cycle_prevents_pending_reasoning_from_starting() {
        let counter = Arc::new(StdAtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let (tx, rx) = watch::channel(None);
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        planner.start("s1".into(), rx, barrier_context(counter.clone(), barrier.clone()), noop_failure).await;
        settle().await;

        tx.send(Some(obs("s1", 1, 10, 100))).unwrap();
        wait_until(|| counter.load(Ordering::SeqCst) == 1).await; // cycle 1 in flight

        tx.send(Some(obs("s1", 2, 20, 200))).unwrap(); // coalesced as pending_latest
        tokio::time::sleep(Duration::from_millis(30)).await;

        tokio::time::timeout(Duration::from_secs(2), planner.stop_if_session("s1")).await.expect("stop must not block indefinitely on an in-flight barrier-parked cycle");

        barrier.wait().await; // release cycle 1's late completion
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 1, "the pending observation must never start a new cycle after stop");
        assert!(planner.subscribe().borrow().is_none(), "the late completion of a stopped cycle must not resurrect a published cycle");
    }

    // ==== Required Race 1: Session B supersedes A blocked on changed() ====

    #[tokio::test]
    async fn race1_session_b_supersedes_a_blocked_on_changed() {
        let counter_a = Arc::new(StdAtomicU64::new(0));
        let (tx_a, rx_a) = watch::channel(None);
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        planner.start("session-a".into(), rx_a, counting_context(counter_a.clone()), noop_failure).await;
        wait_until(|| planner.is_running()).await;
        settle().await;

        let sub = planner.subscribe();
        let (_tx_b, rx_b) = watch::channel(None);
        planner.start("session-b".into(), rx_b, canned_context(Ok(())), noop_failure).await; // stops-and-joins A first

        let _ = tx_a.send(Some(obs("session-a", 1, 10, 100))); // A's task has already exited; may fail with no receivers
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(counter_a.load(Ordering::SeqCst), 0, "a superseded session A must never run a reasoning cycle");
        assert!(sub.borrow().is_none());

        planner.stop_if_session("session-b").await;
    }

    // ==== Required Race 2: A's cycle completes after B is current ====

    #[tokio::test]
    async fn race2_late_commit_loses_to_already_current_b() {
        let counter_a = Arc::new(StdAtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let (tx_a, rx_a) = watch::channel(None);
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        // `counting_context` (not `barrier_context`) here: A's visual-context call itself must
        // complete quickly — it's the planner's own `commit_barrier` (parked right after the
        // in-flight future resolves, before `try_commit`) that holds A back, not the context call.
        planner.start_with_commit_barrier("session-a".into(), rx_a, counting_context(counter_a.clone()), noop_failure, barrier.clone()).await;
        wait_until(|| planner.is_running()).await;
        settle().await;

        tx_a.send(Some(obs("session-a", 1, 10, 100))).unwrap();
        wait_until(|| counter_a.load(Ordering::SeqCst) == 1).await; // A's cycle has resolved and is parked on the commit barrier

        let (_tx_b, rx_b) = watch::channel(None);
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let planner_b = planner.clone();
        let start_b = tokio::spawn(async move {
            let _ = started_tx.send(());
            planner_b.start("session-b".into(), rx_b, canned_context(Ok(())), noop_failure).await;
        });
        started_rx.await.unwrap();
        // `started_rx` only confirms B's spawned task has been polled at least once (its very
        // first statement) — not that it has progressed far enough into `start()` to have already
        // stored `current_generation` and reached its own genuine suspend point inside
        // `stop_and_join`. Give it that chance before releasing A's barrier, or A's commit could
        // race ahead of B's generation store and incorrectly succeed.
        settle().await;
        barrier.wait().await; // release A's commit attempt
        start_b.await.unwrap();

        let sub = planner.subscribe();
        assert!(sub.borrow().is_none(), "A's late commit must fail its currency check and publish nothing");

        planner.stop_if_session("session-b").await;
    }

    // ==== Required Race 3: covered by stop_wakes_a_planner_blocked_on_changed_immediately ====

    // ==== Required Race 4: same session_id restarted ====

    #[tokio::test]
    async fn race4_same_session_id_restart_old_generation_cannot_publish() {
        let counter_old = Arc::new(StdAtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let (tx_old, rx_old) = watch::channel(None);
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        planner.start_with_commit_barrier("s1".into(), rx_old, counting_context(counter_old.clone()), noop_failure, barrier.clone()).await;
        wait_until(|| planner.is_running()).await;
        settle().await;

        tx_old.send(Some(obs("s1", 1, 10, 100))).unwrap();
        wait_until(|| counter_old.load(Ordering::SeqCst) == 1).await;

        let (_tx_new, rx_new) = watch::channel(None);
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let planner2 = planner.clone();
        let start_new = tokio::spawn(async move {
            let _ = started_tx.send(());
            planner2.start("s1".into(), rx_new, canned_context(Ok(())), noop_failure).await; // same session_id, new generation
        });
        started_rx.await.unwrap();
        barrier.wait().await;
        start_new.await.unwrap();

        let sub = planner.subscribe();
        assert!(sub.borrow().is_none(), "the old generation of the same session_id must not publish after being superseded");

        planner.stop_if_session("s1").await;
    }

    // ==== Unexpected infrastructure failure ====

    #[tokio::test]
    async fn observation_channel_closing_triggers_the_failure_callback_exactly_once() {
        let (tx, rx) = watch::channel(None);
        let planner = Arc::new(LiveShareReasoningPlanner::new());
        let (failure_tx, failure_rx) = oneshot::channel::<()>();
        let failure_tx = std::sync::Mutex::new(Some(failure_tx));
        planner
            .start("s1".into(), rx, canned_context(Ok(())), move || {
                let tx = failure_tx.lock().unwrap().take();
                async move {
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                }
            })
            .await;
        wait_until(|| planner.is_running()).await;

        drop(tx);

        tokio::time::timeout(Duration::from_secs(2), failure_rx).await.expect("failure callback must fire promptly").unwrap();
    }
}
