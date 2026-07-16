//! Phase 9B: the automatic screen-change observation *trigger* layer — watches
//! `screen_state::ScreenStateDetector`'s stable-state stream for a production Live Share session
//! and publishes one [`ScreenObservationReady`] signal per genuinely new stable screen state.
//! Deliberately stops there: no vision, no AX, no target resolution, no coordinate mapping, no
//! overlay, no voice — those remain reachable only through the existing, strictly-on-demand
//! `perform_visual_guidance_request`/`LiveShareSessionController::submit_step` seam. A future
//! Phase 9C planner is the intended consumer of [`LiveShareObservationLoop::subscribe`].
//!
//! **Ownership**: this type lives in `live_share::` (alongside its sibling infra types) because it
//! only needs `screen_state::StableScreenState` — never anything from `commands::` — but it is
//! *constructed and driven* entirely by `commands::live_share_session::LiveShareSessionController`
//! (one instance, for the controller's entire lifetime), never by `AppLiveShareRuntime`. The loop
//! must only run for a *production Live Share session* (a concept the controller alone owns) —
//! not for every plain backend `GuidanceRegistry` voice session (`start_guidance` alone, without
//! going through the controller, must never spawn one).
//!
//! **Currency model** — deliberately lock-free at the point that matters: a running generation's
//! own currency check (`try_commit`) reads a single `AtomicU64` (`current_generation`), never
//! re-acquiring `inner`'s mutex. This is not a stylistic choice: `start()`/`stop_if_session()` both
//! hold `inner`'s lock across a bounded stop-and-join of the *previous* generation's task (mirroring
//! `guidance::GuidanceRegistry::replace`'s exact discipline) — if the running task's own currency
//! check also needed `inner`'s lock, a task paused mid-way through "decided to publish, about to
//! commit" (deliberately held there by a test barrier — see Required Race 2) would deadlock against
//! the very `stop_and_join` call that's waiting for it to finish. Using a separate lock-free atomic
//! for currency (exactly how `guidance::GuidanceSession::stop_flag` is independent of
//! `GuidanceRegistry`'s own replace-mutex) avoids this entirely.
use crate::screen_state::StableScreenState;
use serde::Serialize;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, Mutex as AsyncMutex, Notify};

/// How long `start`/`stop_if_session` will wait for a cancelled loop generation to actually exit
/// before aborting it outright — the same bounded-shutdown pattern `guidance::GuidanceRegistry`
/// and `screen_state::ScreenStateDetector` both use.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// `current_generation`'s sentinel meaning "no generation is currently installed" — `0` is safe
/// because real generations always start at `1` (`next_generation.fetch_add(1, ..) + 1`).
const NO_GENERATION: u64 = 0;

/// Metadata-only signal: "a new stable screen state is available for `session_id` and is ready
/// for a future planner/reasoning consumer." It does **not** mean a target was resolved, vision
/// ran, or the next instruction is known — see the module docs. Deliberately excludes any pixel/
/// AX/vision/semantic content, so it is always safe to log or hold in application state.
///
/// `screen_observation_id` is its own identity layer — distinct from `stable_state_id` (owned by
/// `screen_state::ScreenStateTracker`), `frame_sequence` (owned by `capture::CaptureManager`), and
/// the visual-guidance pipeline's own `observation_request_id`/`vision_request_id` (one call to
/// `LiveShareOrchestrator::observe`, a completely different operation: "did a new stable screen
/// state appear" vs. "did one on-demand visual-guidance request resolve").
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScreenObservationReady {
    pub session_id: String,
    pub screen_observation_id: u64,
    pub stable_state_id: u64,
    pub frame_sequence: u64,
}

/// Monotonic, overflow-checked, never reused — mirrors
/// `commands::live_share_session::allocate_step_id`'s exact discipline.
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

struct ActiveLoop {
    session_id: String,
    generation: u64,
    stop_notify: Arc<Notify>,
    handle: tauri::async_runtime::JoinHandle<()>,
}

/// Owns at most one running observation-loop generation and the latest published
/// [`ScreenObservationReady`] (or `None`, if no session is currently observing / the last one
/// ended). See the module docs for the currency/locking discipline.
pub struct LiveShareObservationLoop {
    inner: AsyncMutex<Option<ActiveLoop>>,
    /// Lock-free currency check — see the module docs. Always kept in sync with `inner`'s own
    /// generation: set to the new generation *before* `inner`'s lock is even acquired in
    /// `start()`, and reset to `NO_GENERATION` while still holding `inner`'s lock in
    /// `stop_if_session()`.
    current_generation: AtomicU64,
    next_generation: AtomicU64,
    next_observation_id: AtomicU64,
    latest_tx: watch::Sender<Option<ScreenObservationReady>>,
    latest_rx: watch::Receiver<Option<ScreenObservationReady>>,
}

impl LiveShareObservationLoop {
    pub fn new() -> Self {
        let (latest_tx, latest_rx) = watch::channel(None);
        Self {
            inner: AsyncMutex::new(None),
            current_generation: AtomicU64::new(NO_GENERATION),
            next_generation: AtomicU64::new(0),
            next_observation_id: AtomicU64::new(0),
            latest_tx,
            latest_rx,
        }
    }

    /// The Phase 9C internal subscription seam — never a Tauri event; internal Rust-to-Rust
    /// orchestration is authoritative (see the module docs). A fresh subscriber may immediately
    /// observe whatever the latest committed observation already is (standard `watch` semantics —
    /// this mirrors `screen_state::ScreenStateDetector::subscribe`'s own "a new subscriber can see
    /// the current value" behavior). A consumer must still compare `session_id` against its own
    /// expected session before acting: a session it has already moved on from may still be the
    /// last-published value until the next session's own commit or teardown clears it.
    pub fn subscribe(&self) -> watch::Receiver<Option<ScreenObservationReady>> {
        self.latest_rx.clone()
    }

    /// Starts a fresh loop generation for `session_id`, atomically replacing whatever generation
    /// was previously running — mirrors `guidance::GuidanceRegistry::replace`'s exact discipline
    /// (stop-and-join the old generation fully before installing the new one, under one lock
    /// acquisition, so two generations can never both be considered current). Does not wait for a
    /// first observation — returns as soon as the new generation's task is spawned.
    ///
    /// `on_infrastructure_failure` fires at most once, from a **detached** task (never the loop's
    /// own task), only for a genuinely unexpected failure (the stable-state channel closing, or
    /// `screen_observation_id` exhaustion) — never for ordinary cancellation. Detaching is what
    /// lets the caller (`LiveShareSessionController`) safely make this callback call all the way
    /// back into `fail_session` — which itself calls `stop_if_session` on *this* loop — without
    /// the loop task ever awaiting its own join.
    pub async fn start<G, GFut>(self: &Arc<Self>, session_id: String, stable_rx: watch::Receiver<Option<Arc<StableScreenState>>>, on_infrastructure_failure: G)
    where
        G: FnOnce() -> GFut + Send + 'static,
        GFut: Future<Output = ()> + Send + 'static,
    {
        self.start_inner(session_id, stable_rx, on_infrastructure_failure, None).await;
    }

    /// `commit_barrier` is a private, always-present (never `#[cfg(test)]`-gated — attributes on
    /// individual call arguments aren't stable syntax) parameter: `None` in every production call
    /// path (`start`, above), `Some(..)` only from the `#[cfg(test)]`-gated
    /// `start_with_commit_barrier` entry point below.
    async fn start_inner<G, GFut>(
        self: &Arc<Self>,
        session_id: String,
        stable_rx: watch::Receiver<Option<Arc<StableScreenState>>>,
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

        let mut guard = self.inner.lock().await;
        if let Some(active) = guard.take() {
            stop_and_join(active).await;
        }

        let stop_notify = Arc::new(Notify::new());
        let owner = self.clone();
        let sid = session_id.clone();
        let handle = tauri::async_runtime::spawn(run_observation_loop(owner, generation, sid, stable_rx, stop_notify.clone(), on_infrastructure_failure, commit_barrier));

        *guard = Some(ActiveLoop { session_id, generation, stop_notify, handle });
    }

    #[cfg(test)]
    async fn start_with_commit_barrier<G, GFut>(
        self: &Arc<Self>,
        session_id: String,
        stable_rx: watch::Receiver<Option<Arc<StableScreenState>>>,
        on_infrastructure_failure: G,
        barrier: Arc<tokio::sync::Barrier>,
    ) where
        G: FnOnce() -> GFut + Send + 'static,
        GFut: Future<Output = ()> + Send + 'static,
    {
        self.start_inner(session_id, stable_rx, on_infrastructure_failure, Some(barrier)).await;
    }

    /// Stops the loop only if it's still running for `session_id` — a late/stale caller (whose
    /// own session has already been superseded) must never stop a newer session's loop, matching
    /// `commands::live_share_session::LiveShareSessionController::finish_session`'s own
    /// `guidance_registry`-ownership guard for exactly the same reason. Also clears the published
    /// latest observation, since it necessarily belonged to the session just stopped.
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
    /// still current at the moment of the check (and, if so, the observation was published).
    fn try_commit(&self, generation: u64, observation: ScreenObservationReady) -> bool {
        if self.current_generation.load(Ordering::SeqCst) != generation {
            return false;
        }
        let _ = self.latest_tx.send(Some(observation));
        true
    }

    #[cfg(test)]
    fn is_running(&self) -> bool {
        self.current_generation.load(Ordering::SeqCst) != NO_GENERATION
    }
}

impl Default for LiveShareObservationLoop {
    fn default() -> Self {
        Self::new()
    }
}

async fn stop_and_join(active: ActiveLoop) {
    let sid = active.session_id.clone();
    active.stop_notify.notify_one();
    let mut handle = active.handle;
    tokio::select! {
        res = &mut handle => {
            match res {
                Ok(()) => eprintln!("live_share_observation loop stopped session_id={sid}"),
                Err(e) => eprintln!("live_share_observation loop join error session_id={sid} error={e}"),
            }
        }
        _ = tokio::time::sleep(STOP_TIMEOUT) => {
            handle.abort();
            eprintln!("live_share_observation loop stop timed out after {STOP_TIMEOUT:?}, aborted session_id={sid}");
        }
    }
}

/// Event-driven only: waits on `stable_rx.changed()` and `stop_notify.notified()`, nothing else —
/// no polling, no timer, no debounce (stability timing is entirely `ScreenStateTracker`'s job,
/// never reimplemented here). `biased` ordering checks cancellation first on every wakeup, so a
/// stop that races with an already-ready stable-state publication always wins (Required Race 1);
/// the `try_commit` currency re-check right before publication is what additionally protects a
/// generation that has *already* decided to publish before it was superseded (Required Race 2).
async fn run_observation_loop<G, GFut>(
    owner: Arc<LiveShareObservationLoop>,
    generation: u64,
    session_id: String,
    mut stable_rx: watch::Receiver<Option<Arc<StableScreenState>>>,
    stop_notify: Arc<Notify>,
    on_infrastructure_failure: G,
    // Test-only rendezvous point (always `None` in production — see `start_inner`'s docs).
    commit_barrier: Option<Arc<tokio::sync::Barrier>>,
) where
    G: FnOnce() -> GFut + Send + 'static,
    GFut: Future<Output = ()> + Send + 'static,
{
    // Preferred initial-state rule (Phase 9B report §17): whatever is already retained in the
    // watch channel at loop start is captured here, synchronously, via a plain `borrow()` (which
    // does not mark it "seen"). The loop's very first `changed()` call is guaranteed to fire
    // immediately regardless (a freshly-subscribed `watch::Receiver` always starts behind the
    // current version — see `screen_state::ScreenStateDetector::subscribe`'s own docs) — so the
    // first delivered value must be compared against this baseline: if it is the *exact same*
    // (capture_generation, state_id, frame_sequence) triple, nothing new has actually happened
    // since subscription, and this must not be treated as fresh evidence. A later delivery with
    // the same identity but an advanced frame_sequence (a real reconfirmation tick), or a
    // different state_id, or a different capture_generation (a real transition) all count as
    // genuinely fresh.
    //
    // `capture_generation` is included in both keys below (Phase 9F.S1) for the same reason
    // `live_share::orchestrator::ObservationCurrency` includes it: a capture-source restart
    // (app switch) constructs a fresh `ScreenStateTracker` whose `state_id` sequence resets to 1,
    // so comparing `state_id` alone would let a genuinely new post-restart screen collide with a
    // numerically-identical `state_id` already emitted for the *previous* generation and be
    // silently swallowed as "just a reconfirmation" — never triggering a new reasoning cycle for
    // the app the user actually switched to.
    let initial = stable_rx.borrow().clone();
    let initial_key = initial.as_ref().map(|s| (s.capture_generation, s.state_id, s.frame.sequence));
    let mut last_emitted: Option<(u64, u64)> = None; // (capture_generation, state_id)

    loop {
        tokio::select! {
            biased;
            _ = stop_notify.notified() => break,
            changed = stable_rx.changed() => {
                match changed {
                    Ok(()) => {
                        let stable = stable_rx.borrow_and_update().clone();
                        let Some(stable) = stable else { continue };
                        let key = (stable.capture_generation, stable.state_id, stable.frame.sequence);
                        if Some(key) == initial_key {
                            continue; // the pre-existing retained value, not fresh evidence yet
                        }
                        if last_emitted == Some((stable.capture_generation, stable.state_id)) {
                            continue; // same-state reconfirmation of an already-emitted state — not a new observation
                        }

                        if let Some(barrier) = &commit_barrier {
                            barrier.wait().await;
                        }

                        let Some(screen_observation_id) = allocate_id(&owner.next_observation_id) else {
                            eprintln!("live_share_observation screen_observation_id exhausted session_id={session_id}");
                            tauri::async_runtime::spawn(on_infrastructure_failure());
                            break;
                        };
                        let observation = ScreenObservationReady {
                            session_id: session_id.clone(),
                            screen_observation_id,
                            stable_state_id: stable.state_id,
                            frame_sequence: stable.frame.sequence,
                        };
                        if owner.try_commit(generation, observation) {
                            last_emitted = Some((stable.capture_generation, stable.state_id));
                            eprintln!(
                                "live_share_observation session_id={session_id} screen_observation_id={screen_observation_id} stable_state_id={} frame_sequence={}",
                                stable.state_id, stable.frame.sequence
                            );
                        } else {
                            break; // superseded — a newer generation is already current
                        }
                    }
                    Err(_) => {
                        // All senders dropped — in production this only happens if the whole
                        // `ScreenStateDetector` (a `'static` app singleton) is itself dropped, i.e.
                        // app shutdown; `ScreenStateDetector::stop()` never drops the channel, only
                        // halts its own internal task. Still surfaced as an unexpected failure
                        // (never silently swallowed) via a detached task, exactly like id
                        // exhaustion above.
                        eprintln!("live_share_observation stable-state channel closed unexpectedly session_id={session_id}");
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
    use crate::capture::{CapturedFrame, PixelFormat};
    use std::time::Instant;
    use tokio::sync::{oneshot, Barrier};

    fn frame(sequence: u64) -> Arc<CapturedFrame> {
        Arc::new(CapturedFrame { sequence, captured_at: Instant::now(), width: 4, height: 4, bytes_per_row: 16, pixel_format: PixelFormat::Rgba8, data: Arc::new(vec![0u8; 64]), source: crate::capture::CaptureSource::Display { display_id: 1 } })
    }

    fn stable(state_id: u64, sequence: u64) -> Arc<StableScreenState> {
        stable_gen(1, state_id, sequence)
    }

    fn stable_gen(capture_generation: u64, state_id: u64, sequence: u64) -> Arc<StableScreenState> {
        Arc::new(StableScreenState {
            capture_generation,
            state_id,
            frame: frame(sequence),
            signature: Arc::new(crate::screen_state::generate_signature(&frame(sequence), &crate::screen_state::ScreenStateConfig::default()).unwrap()),
            became_stable_at: Instant::now(),
            last_confirmed_at: Instant::now(),
            transition_started_at: None,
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

    fn noop_failure() -> impl Future<Output = ()> + Send + 'static {
        async {}
    }

    // ==== Basic subscription / no-polling / dedup behavior (acceptance 1-14) ====

    #[tokio::test]
    async fn first_fresh_stable_state_after_start_emits_exactly_one_observation() {
        let loop_ = Arc::new(LiveShareObservationLoop::new());
        let (tx, rx) = watch::channel(None);
        loop_.start("s1".into(), rx, noop_failure).await;

        let mut sub = loop_.subscribe();
        tx.send(Some(stable(4, 100))).unwrap();

        sub.changed().await.unwrap();
        let observation = sub.borrow_and_update().clone().unwrap();
        assert_eq!(observation.session_id, "s1");
        assert_eq!(observation.stable_state_id, 4);
        assert_eq!(observation.frame_sequence, 100);
        assert_eq!(observation.screen_observation_id, 1);

        loop_.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn retained_stale_watch_value_is_not_blindly_emitted_on_start() {
        // A value is already published *before* the loop subscribes — mirrors "before session:
        // state_id=9 frame=500" in the Phase 9B brief's own example.
        let (tx, rx) = watch::channel(Some(stable(9, 500)));
        let loop_ = Arc::new(LiveShareObservationLoop::new());
        loop_.start("s1".into(), rx, noop_failure).await;

        let mut sub = loop_.subscribe();
        // Give the loop task a genuine chance to run and (incorrectly, if buggy) publish the
        // retained value — a bounded wait for "nothing published yet" rather than a race-proving
        // sleep; the assertion below is what actually proves correctness.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(sub.borrow().is_none(), "the pre-existing retained value must not be blindly emitted");

        // A genuine reconfirmation of the SAME state_id (advanced frame_sequence) now establishes
        // it as current — "real capture reconfirms: state_id=9 frame=501" from the brief.
        tx.send(Some(stable(9, 501))).unwrap();
        sub.changed().await.unwrap();
        let observation = sub.borrow_and_update().clone().unwrap();
        assert_eq!(observation.stable_state_id, 9);
        assert_eq!(observation.frame_sequence, 501);

        loop_.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn a_new_state_id_at_start_is_accepted_without_needing_reconfirmation() {
        // No retained value at all when the loop starts.
        let (tx, rx) = watch::channel(None);
        let loop_ = Arc::new(LiveShareObservationLoop::new());
        loop_.start("s1".into(), rx, noop_failure).await;
        let mut sub = loop_.subscribe();

        tx.send(Some(stable(1, 10))).unwrap();
        sub.changed().await.unwrap();
        assert_eq!(sub.borrow_and_update().clone().unwrap().stable_state_id, 1);

        loop_.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn same_state_id_reconfirmation_does_not_emit_a_second_observation() {
        let (tx, rx) = watch::channel(None);
        let loop_ = Arc::new(LiveShareObservationLoop::new());
        loop_.start("s1".into(), rx, noop_failure).await;
        let mut sub = loop_.subscribe();

        tx.send(Some(stable(10, 100))).unwrap();
        sub.changed().await.unwrap();
        let first = sub.borrow_and_update().clone().unwrap();
        assert_eq!(first.screen_observation_id, 1);

        // Same state_id=10, many newer frame_sequence values — must still emit exactly once.
        for seq in [101, 102, 150] {
            tx.send(Some(stable(10, seq))).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!sub.has_changed().unwrap(), "reconfirmations of the same state_id must not publish again");

        // Real screen change: state_id=11 emits a second, distinct observation.
        tx.send(Some(stable(11, 151))).unwrap();
        sub.changed().await.unwrap();
        let second = sub.borrow_and_update().clone().unwrap();
        assert_eq!(second.stable_state_id, 11);
        assert_eq!(second.screen_observation_id, 2, "screen_observation_id must be monotonic and distinct per genuinely new state");

        loop_.stop_if_session("s1").await;
    }

    /// Phase 9F.S1: a capture-generation restart (real app switch) constructs a fresh
    /// `ScreenStateTracker` whose `state_id` sequence resets to 1 — so a genuinely new
    /// post-restart screen can numerically reuse a `state_id` already emitted for the *previous*
    /// generation. Comparing `state_id` alone (the pre-9F.S1 behavior) would silently swallow this
    /// as "just a reconfirmation," permanently starving the reasoning pipeline of any observation
    /// for the app the user actually switched to. This is the `observation_loop` analogue of
    /// `live_share::capture_source`'s own
    /// `real_source_switch_prevents_old_stable_state_from_satisfying_new_source`.
    #[tokio::test]
    async fn capture_generation_change_with_reused_state_id_is_still_treated_as_a_new_observation() {
        let (tx, rx) = watch::channel(None);
        let loop_ = Arc::new(LiveShareObservationLoop::new());
        loop_.start("s1".into(), rx, noop_failure).await;
        let mut sub = loop_.subscribe();

        tx.send(Some(stable_gen(1, 1, 100))).unwrap();
        sub.changed().await.unwrap();
        let first = sub.borrow_and_update().clone().unwrap();
        assert_eq!(first.screen_observation_id, 1);
        assert_eq!(first.stable_state_id, 1);

        // A new capture generation's first stable state numerically reuses state_id=1 — the
        // realistic post-restart scenario, since every fresh `ScreenStateTracker` starts counting
        // from 1 again. This must still be emitted as a genuinely new observation.
        tx.send(Some(stable_gen(2, 1, 10))).unwrap();
        sub.changed().await.unwrap();
        let second = sub.borrow_and_update().clone().unwrap();
        assert_eq!(second.stable_state_id, 1);
        assert_eq!(second.screen_observation_id, 2, "a new capture generation's reused state_id must still allocate a fresh screen_observation_id");

        loop_.stop_if_session("s1").await;
    }

    #[tokio::test]
    async fn screen_observation_id_overflow_is_handled() {
        let counter = AtomicU64::new(u64::MAX);
        assert_eq!(allocate_id(&counter), None);
    }

    #[tokio::test]
    async fn screen_observation_id_is_distinct_from_stable_state_id_and_visual_observation_request_id() {
        // Direct proof by construction: `ScreenObservationReady` has its own dedicated field,
        // allocated from the loop's own independent counter — never derived from `stable_state_id`
        // or any visual-pipeline identity.
        let (tx, rx) = watch::channel(None);
        let loop_ = Arc::new(LiveShareObservationLoop::new());
        loop_.start("s1".into(), rx, noop_failure).await;
        let mut sub = loop_.subscribe();

        tx.send(Some(stable(500, 1))).unwrap(); // a deliberately large stable_state_id
        sub.changed().await.unwrap();
        let observation = sub.borrow_and_update().clone().unwrap();
        assert_eq!(observation.screen_observation_id, 1, "screen_observation_id starts at 1 regardless of stable_state_id's own value");
        assert_ne!(observation.screen_observation_id, observation.stable_state_id);

        loop_.stop_if_session("s1").await;
    }

    // ==== Session lifecycle gating (acceptance 15-20 are proven at the controller level; here:
    // no loop = no publication, by construction, and generation/cancellation semantics) ====

    #[tokio::test]
    async fn no_loop_running_means_subscribe_sees_only_none() {
        let loop_ = Arc::new(LiveShareObservationLoop::new());
        assert!(loop_.subscribe().borrow().is_none());
        assert!(!loop_.is_running());
    }

    // ==== Cancellation / stop-and-join (acceptance 21-23, 28-29) ====

    #[tokio::test]
    async fn stop_wakes_a_loop_blocked_on_changed_immediately_without_another_publication() {
        let (_tx, rx) = watch::channel(None);
        let loop_ = Arc::new(LiveShareObservationLoop::new());
        loop_.start("s1".into(), rx, noop_failure).await;
        wait_until(|| loop_.is_running()).await;

        // `stop_if_session` internally awaits the task's join with a bounded timeout — if the
        // loop required another frame/publication to notice cancellation, this would hang for
        // the full STOP_TIMEOUT (5s). A short overall test timeout proves promptness without an
        // arbitrary sleep standing in for the actual proof (the `await` below either returns
        // quickly or the test framework's own default timeout would eventually fail it).
        tokio::time::timeout(Duration::from_secs(2), loop_.stop_if_session("s1")).await.expect("stop must not block waiting for another stable-state publication");
        assert!(!loop_.is_running());
    }

    #[tokio::test]
    async fn stop_if_session_on_a_different_session_id_is_a_harmless_no_op() {
        let (_tx, rx) = watch::channel(None);
        let loop_ = Arc::new(LiveShareObservationLoop::new());
        loop_.start("s1".into(), rx, noop_failure).await;
        wait_until(|| loop_.is_running()).await;

        loop_.stop_if_session("unrelated-session").await;
        assert!(loop_.is_running(), "an unrelated session_id's stop must never affect the real running loop");

        loop_.stop_if_session("s1").await;
    }

    // ==== Required Race 1: A blocked on changed(), B starts, A wakes with a publication — A emits nothing ====

    #[tokio::test]
    async fn race1_session_b_supersedes_a_blocked_on_changed() {
        let (tx_a, rx_a) = watch::channel(None);
        let loop_ = Arc::new(LiveShareObservationLoop::new());
        loop_.start("session-a".into(), rx_a, noop_failure).await;
        wait_until(|| loop_.is_running()).await;

        let mut sub = loop_.subscribe();

        // B starts — this internally stops-and-joins A's generation before returning.
        let (_tx_b, rx_b) = watch::channel(None);
        loop_.start("session-b".into(), rx_b, noop_failure).await;

        // A publication arriving on A's (now-defunct) channel after B is installed must never be
        // observed by anyone — A's task has already exited, and by now has already dropped its
        // `stable_rx`, so this send is expected to fail with no receivers left (proving A's task
        // really did exit) rather than needing to succeed.
        let _ = tx_a.send(Some(stable(1, 1)));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(sub.borrow().is_none(), "a superseded session A must never publish");

        loop_.stop_if_session("session-b").await;
    }

    // ==== Required Race 2: A has data in hand, pauses before publish, B becomes current, release A ====

    #[tokio::test]
    async fn race2_step_a_late_commit_loses_to_already_current_b() {
        let barrier = Arc::new(Barrier::new(2));
        let (tx_a, rx_a) = watch::channel(None);
        let loop_ = Arc::new(LiveShareObservationLoop::new());
        loop_.start_with_commit_barrier("session-a".into(), rx_a, noop_failure, barrier.clone()).await;
        wait_until(|| loop_.is_running()).await;

        tx_a.send(Some(stable(1, 1))).unwrap();
        // A has now decided to publish and is parked on the barrier, one rendezvous short.

        // B becomes current while A is paused.
        let (_tx_b, rx_b) = watch::channel(None);
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let loop_b = loop_.clone();
        let start_b = tokio::spawn(async move {
            let _ = started_tx.send(());
            loop_b.start("session-b".into(), rx_b, noop_failure).await;
        });
        started_rx.await.unwrap();
        // `start()` for B will itself block inside `stop_and_join` waiting for A's task — which
        // in turn is waiting on the barrier. Release A now.
        barrier.wait().await;
        start_b.await.unwrap();

        let sub = loop_.subscribe();
        assert!(sub.borrow().is_none(), "A's late commit must fail its currency check and publish nothing");

        loop_.stop_if_session("session-b").await;
    }

    // ==== Required Race 3: loop blocked on changed(), stop — exits promptly (covered above by
    // `stop_wakes_a_loop_blocked_on_changed_immediately_without_another_publication`) ====

    // ==== Required Race 4: same session_id restarted — old generation pauses, new becomes
    // current, release old — old emits nothing ====

    #[tokio::test]
    async fn race4_same_session_id_restart_old_generation_cannot_publish() {
        let barrier = Arc::new(Barrier::new(2));
        let (tx_old, rx_old) = watch::channel(None);
        let loop_ = Arc::new(LiveShareObservationLoop::new());
        loop_.start_with_commit_barrier("s1".into(), rx_old, noop_failure, barrier.clone()).await;
        wait_until(|| loop_.is_running()).await;

        tx_old.send(Some(stable(1, 1))).unwrap();
        // Old generation is now parked on the barrier, about to commit.

        let (_tx_new, rx_new) = watch::channel(None);
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let loop2 = loop_.clone();
        let start_new = tokio::spawn(async move {
            let _ = started_tx.send(());
            loop2.start("s1".into(), rx_new, noop_failure).await; // same session_id string, new generation
        });
        started_rx.await.unwrap();
        barrier.wait().await;
        start_new.await.unwrap();

        let sub = loop_.subscribe();
        assert!(sub.borrow().is_none(), "the old generation of the same session_id must not publish after being superseded");

        loop_.stop_if_session("s1").await;
    }

    // ==== Unexpected infrastructure failure (acceptance §31 in the report) ====

    #[tokio::test]
    async fn stable_state_channel_closing_triggers_the_failure_callback_exactly_once() {
        let (tx, rx) = watch::channel(None);
        let loop_ = Arc::new(LiveShareObservationLoop::new());
        let (failure_tx, failure_rx) = oneshot::channel::<()>();
        let failure_tx = std::sync::Mutex::new(Some(failure_tx));
        loop_
            .start("s1".into(), rx, move || {
                let tx = failure_tx.lock().unwrap().take();
                async move {
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                }
            })
            .await;
        wait_until(|| loop_.is_running()).await;

        drop(tx); // all senders dropped -> stable_rx.changed() returns Err

        tokio::time::timeout(Duration::from_secs(2), failure_rx).await.expect("failure callback must fire promptly").unwrap();
    }
}
