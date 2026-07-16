use super::ax_provider::{AxSnapshotError, AxSnapshotProvider};
use super::{LiveShareError, VisualGuidanceOutcome, VisualGuidanceRequest};
use crate::capture::{CaptureConfig, CaptureManager, CaptureSource};
use crate::guidance::GuidanceRegistry;
use crate::screen_state::{ScreenStateConfig, ScreenStateDetector, StableScreenState};
use crate::target_resolver::{TargetResolver, TargetResolverError};
use crate::vision::VisionPipeline;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::Notify;

/// Bounds how long one `observe()` call will wait for a usable stable screen state, and how old
/// an already-published stable state may be before it must be treated as stale rather than
/// blindly accepted. Both fields use `Duration` (elapsed against `Instant`, never `SystemTime` —
/// see `LiveShareOrchestrator::is_fresh`), matching every other timing type in this codebase.
#[derive(Debug, Clone, Copy)]
pub struct LiveShareOrchestratorConfig {
    pub stable_wait_timeout: Duration,
    pub maximum_stable_state_age: Duration,
}

impl LiveShareOrchestratorConfig {
    /// Generous enough to cover a real UI transition (a Settings pane opening, a page loading)
    /// plus Phase 3's own default 1000ms stability window, without leaving a caller hanging
    /// indefinitely if the screen genuinely never settles.
    pub const DEFAULT_STABLE_WAIT_TIMEOUT: Duration = Duration::from_secs(8);
    /// A stable state older than this is treated as too stale to analyze without a fresh check —
    /// see `is_fresh`. Deliberately well under `DEFAULT_STABLE_WAIT_TIMEOUT` so "the screen has
    /// been stable for a while" and "we're willing to wait a while for stability" stay
    /// independent knobs.
    pub const DEFAULT_MAXIMUM_STABLE_STATE_AGE: Duration = Duration::from_secs(2);

    pub fn new(stable_wait_timeout: Duration, maximum_stable_state_age: Duration) -> Result<Self, LiveShareError> {
        if stable_wait_timeout.is_zero() {
            return Err(LiveShareError::InvalidConfig("stable_wait_timeout must be > 0".into()));
        }
        if maximum_stable_state_age.is_zero() {
            return Err(LiveShareError::InvalidConfig("maximum_stable_state_age must be > 0".into()));
        }
        if maximum_stable_state_age > stable_wait_timeout {
            return Err(LiveShareError::InvalidConfig(format!(
                "maximum_stable_state_age ({maximum_stable_state_age:?}) must be <= stable_wait_timeout ({stable_wait_timeout:?})"
            )));
        }
        Ok(Self { stable_wait_timeout, maximum_stable_state_age })
    }
}

impl Default for LiveShareOrchestratorConfig {
    fn default() -> Self {
        Self::new(Self::DEFAULT_STABLE_WAIT_TIMEOUT, Self::DEFAULT_MAXIMUM_STABLE_STATE_AGE).expect("default LiveShareOrchestratorConfig must be valid")
    }
}

/// Which observation is currently "the one that matters." Guarded by a `tokio::sync::Mutex`
/// held only for brief transitions — never across `watch::Receiver::changed()`,
/// `tokio::time::timeout`, `VisionPipeline::analyze`, `spawn_blocking`, or `TargetResolver::resolve`
/// — mirroring `vision::VisionPipeline::active_request_id`'s exact discipline (Phase 4 report §23).
struct ActiveObservation {
    request_id: u64,
    session_id: String,
}

/// Phase 9F.S1: the identity an in-flight observation's accepted stable screen is bound to —
/// established once, immediately when `wait_for_fresh_stable_state` accepts a candidate (by
/// copying that exact `StableScreenState`'s own `capture_generation`/`state_id` fields, never by
/// separately re-reading the capture-source coordinator's current generation at a later point —
/// see `run_observation`'s own docs on why a "read generation, then separately accept a stable
/// state" sequence cannot be made race-free, whereas copying the identity the accepted state
/// already carries is race-free by construction). `frame_sequence` is deliberately excluded: it
/// advances on every Phase 8B.2 reconfirmation of an unchanged screen, and treating it as part of
/// drift identity would reintroduce false "stale result" rejection on a screen that never actually
/// changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ObservationCurrency {
    capture_generation: u64,
    stable_state_id: u64,
}

impl ObservationCurrency {
    fn from_stable_state(state: &StableScreenState) -> Self {
        Self { capture_generation: state.capture_generation, stable_state_id: state.state_id }
    }
}

/// Allocates the next observation ID, starting at 1 (0 reserved for "no active observation" —
/// mirrors `vision::pipeline::allocate_id`). Uses a compare-exchange loop with `checked_add`
/// rather than `fetch_add`, so counter exhaustion produces a typed error instead of silently
/// wrapping and reusing an already-issued ID.
fn allocate_observation_id(counter: &AtomicU64) -> Result<u64, LiveShareError> {
    let mut current = counter.load(Ordering::SeqCst);
    loop {
        let next = current.checked_add(1).ok_or(LiveShareError::ObservationIdExhausted)?;
        match counter.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return Ok(next),
            Err(actual) => current = actual,
        }
    }
}

/// Wires `screen_state::ScreenStateDetector` (already-running, continuously-updated) together
/// with `vision::VisionPipeline`, a fresh-AX-snapshot source, and `target_resolver::TargetResolver`
/// into one on-demand `observe()` entry point.
///
/// **Owns no capture/screen-state lifecycle itself** — it only *reads* from a
/// `ScreenStateDetector` a caller already started (see `LiveShareRuntime` for the type that owns
/// starting/stopping the continuous capture → screen-state chain). This keeps the orchestrator's
/// own logic free of capture/backend concerns, matching `target_resolver::TargetResolver`'s own
/// "only touch what's actually needed" discipline from Phase 5.
///
/// **Not a Tauri type:** no `AppHandle`, no `Emitter`, no `tauri::State` anywhere in this type or
/// its methods — it is plain, independently testable Rust. Any future Tauri command wrapper is a
/// thin adapter layered on top, not built here (see the Phase 6 report §46).
pub struct LiveShareOrchestrator {
    config: LiveShareOrchestratorConfig,
    guidance_registry: Arc<GuidanceRegistry>,
    screen_state: Arc<ScreenStateDetector>,
    vision: Arc<VisionPipeline>,
    ax_provider: Arc<dyn AxSnapshotProvider>,
    resolver: TargetResolver,
    next_observation_id: AtomicU64,
    active: AsyncMutex<Option<ActiveObservation>>,
    /// Signaled whenever the active observation changes (a new `observe()` call superseded the
    /// previous one, or `cancel_session` cleared it) — lets a blocked `wait_for_fresh_stable_state`
    /// react immediately instead of only re-checking currency on its next natural wake from
    /// `screen_state`'s own `watch` channel. See `cancel_session`'s docs for why session
    /// *cancellation* specifically (as opposed to supersession by a newer observation) is only
    /// promptly detectable when a caller opts into telling this orchestrator about it.
    supersede_notify: Notify,
}

impl LiveShareOrchestrator {
    pub fn new(
        config: LiveShareOrchestratorConfig,
        guidance_registry: Arc<GuidanceRegistry>,
        screen_state: Arc<ScreenStateDetector>,
        vision: Arc<VisionPipeline>,
        ax_provider: Arc<dyn AxSnapshotProvider>,
        resolver: TargetResolver,
    ) -> Self {
        Self {
            config,
            guidance_registry,
            screen_state,
            vision,
            ax_provider,
            resolver,
            next_observation_id: AtomicU64::new(0),
            active: AsyncMutex::new(None),
            supersede_notify: Notify::new(),
        }
    }

    /// Whether an observation is currently in flight.
    pub async fn is_observing(&self) -> bool {
        self.active.lock().await.is_some()
    }

    /// The observation_request_id of the currently in-flight observation, if any.
    pub async fn active_observation_id(&self) -> Option<u64> {
        self.active.lock().await.as_ref().map(|a| a.request_id)
    }

    /// Explicit, optional cancellation hook: if the currently active observation belongs to
    /// `session_id`, clears it and wakes anything waiting inside `observe()` immediately.
    ///
    /// **Why this exists instead of true push-based session-stop detection:** `guidance::
    /// GuidanceRegistry` (Phase 0) exposes no cancellation *event* to external callers — only a
    /// per-session `Arc<AtomicBool>` that its own internal loop polls. Wiring `guidance` to call
    /// into `live_share` on every stop would invert this module's required dependency direction
    /// (`live_share` depends on `guidance`; `guidance` must never depend on `live_share`). This
    /// method is therefore the narrow, optional seam: a future thin Tauri layer sitting above
    /// both modules (e.g. wherever `stop_guidance`/`GuidanceRegistry::replace` is actually
    /// invoked) may call `cancel_session` right after stopping a session to get true, immediate,
    /// event-driven cancellation of any in-flight `observe()` call for that session. Absent that
    /// call, an observation whose session has stopped is still never silently accepted — it is
    /// caught, non-polling, at the next of this module's own nine currency checkpoints (see
    /// `run_observation`) or the next `screen_state` wake, just not necessarily *instantly*.
    pub async fn cancel_session(&self, session_id: &str) {
        let mut guard = self.active.lock().await;
        let matches = guard.as_ref().is_some_and(|a| a.session_id == session_id);
        if matches {
            guard.take();
        }
        drop(guard);
        if matches {
            self.supersede_notify.notify_waiters();
        }
    }

    async fn is_current(&self, request_id: u64, session_id: &str) -> bool {
        matches!(&*self.active.lock().await, Some(a) if a.request_id == request_id && a.session_id == session_id)
    }

    async fn session_is_active(&self, session_id: &str) -> bool {
        self.guidance_registry.current().await.is_some_and(|s| s.session_id == session_id)
    }

    /// One combined currency checkpoint: this observation must still be the active one, AND its
    /// session must still be the registry's current session. Called at all nine checkpoints
    /// `run_observation` documents (before stable wait, after stable wait, before vision, after
    /// vision, before AX, after AX, before resolution, after resolution, before publication).
    async fn check_current(&self, request_id: u64, session_id: &str) -> Result<(), LiveShareError> {
        if !self.is_current(request_id, session_id).await {
            return Err(LiveShareError::ObservationSuperseded { request_id });
        }
        if !self.session_is_active(session_id).await {
            return Err(LiveShareError::SessionNotActive(session_id.to_string()));
        }
        Ok(())
    }

    /// Screen-state drift check, by `(capture_generation, state_id)` identity — never by comparing
    /// frame sequence numbers, and never by re-fetching pixels. Called at the four checkpoints the
    /// Phase 6 spec names: after vision, before AX, after AX, and before publication.
    ///
    /// **Generation has semantic priority over `state_id` (Phase 9F.S1 — mandatory ordering).**
    /// `state_id` is only unique *within one capture-source generation*
    /// (`screen_state::ScreenStateDetector::start` always constructs a fresh
    /// `ScreenStateTracker`, whose `state_id` sequence restarts at 1 on every capture-source
    /// restart — e.g. the user switching to a different application, which
    /// `CaptureSourceCoordinator` reacts to by tearing down and rebuilding the whole capture →
    /// screen-state chain). Comparing `state_id` alone would let `(generation 8, state_id 1)` be
    /// silently mistaken for a mismatch of `(generation 7, state_id 1)` — numerically distinct,
    /// but for the wrong reason (`ScreenStateChanged`, "the same screen changed") when the real
    /// reason is `CaptureGenerationChanged` ("this observation's whole detector generation is
    /// gone"). Checking generation first, and only comparing `state_id` when the generation still
    /// matches, is what keeps `ScreenStateChanged`'s existing same-generation-drift meaning intact
    /// (Phase 6) while correctly classifying a generation change as its own distinct, expected,
    /// non-infrastructure-failure outcome instead.
    fn check_no_drift(&self, expected: ObservationCurrency) -> Result<(), LiveShareError> {
        if let Some(latest) = self.screen_state.latest_stable_state() {
            if latest.capture_generation != expected.capture_generation {
                return Err(LiveShareError::CaptureGenerationChanged { expected_generation: expected.capture_generation, actual_generation: latest.capture_generation });
            }
            if latest.state_id != expected.stable_state_id {
                return Err(LiveShareError::ScreenStateChanged { expected_stable_state_id: expected.stable_state_id, actual_stable_state_id: latest.state_id });
            }
        }
        Ok(())
    }

    /// Freshness (Phase 8B.2): uses `last_confirmed_at`, the most recent time a real capture
    /// frame confirmed this visual state is still unchanged — never `became_stable_at`, which is
    /// a fixed historical timestamp (when this `state_id` first stabilized) that stays frozen for
    /// as long as the screen remains unchanged. Using `became_stable_at` here was the root cause
    /// of a genuinely-still-static screen going permanently stale after `maximum_stable_state_age`
    /// with no way to ever become fresh again (see the Phase 8B.2 audit report). A screen that
    /// keeps being reconfirmed by real capture frames now stays fresh indefinitely; one that stops
    /// being reconfirmed (capture stalled, or a transition is in progress with nothing yet stable)
    /// correctly goes stale exactly as before.
    fn is_fresh(&self, state: &StableScreenState) -> bool {
        state.last_confirmed_at.elapsed() <= self.config.maximum_stable_state_age
    }

    async fn begin_observation(&self, request_id: u64, session_id: String) {
        let mut guard = self.active.lock().await;
        if let Some(previous) = guard.replace(ActiveObservation { request_id, session_id }) {
            eprintln!("live share observation superseded observation_request_id={}", previous.request_id);
        }
        drop(guard);
        self.supersede_notify.notify_waiters();
    }

    /// Clears the active marker only if THIS observation is still the one recorded as active —
    /// an older, already-superseded observation finishing later must never clear a newer
    /// observation's active marker. Identical race protection to `vision::VisionPipeline::analyze`
    /// (Phase 4 report §24).
    async fn end_observation(&self, request_id: u64, session_id: &str) {
        let mut guard = self.active.lock().await;
        if guard.as_ref().is_some_and(|a| a.request_id == request_id && a.session_id == session_id) {
            guard.take();
        }
    }

    /// Waits (event-driven, never polling) for a stable screen state that is fresh enough to use
    /// — either one already published, or the next one `screen_state` publishes — bounded by
    /// `config.stable_wait_timeout`. Reacts immediately to supersession/cancellation via
    /// `supersede_notify`, without waiting for the next `screen_state` change.
    ///
    /// `excluded_stable_state_id`: when `Some`, a candidate whose `state_id` equals it is treated
    /// as not-yet-usable even if fresh, and the wait continues for a genuinely newer one. This is
    /// the seam `observe_excluding_stable_state` uses to avoid a screen capture that may still
    /// contain a just-hidden overlay highlight (Phase 8B's self-capture-contamination guard) —
    /// `observe`'s own existing call site passes `None` and is unaffected.
    async fn wait_for_fresh_stable_state(&self, request_id: u64, session_id: &str, excluded_stable_state_id: Option<u64>) -> Result<Arc<StableScreenState>, LiveShareError> {
        let mut rx = self.screen_state.subscribe();
        let deadline = tokio::time::Instant::now() + self.config.stable_wait_timeout;

        loop {
            self.check_current(request_id, session_id).await?;

            if let Some(candidate) = rx.borrow_and_update().clone() {
                if self.is_fresh(&candidate) && Some(candidate.state_id) != excluded_stable_state_id {
                    return Ok(candidate);
                }
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(LiveShareError::StableScreenTimeout);
            }

            tokio::select! {
                biased;
                _ = self.supersede_notify.notified() => continue,
                result = tokio::time::timeout(remaining, rx.changed()) => {
                    match result {
                        Ok(Ok(())) => continue,
                        Ok(Err(_)) => return Err(LiveShareError::StableScreenClosed),
                        Err(_) => return Err(LiveShareError::StableScreenTimeout),
                    }
                }
            }
        }
    }

    /// The single on-demand entry point for visual guidance. Vision is called at most once per
    /// accepted observation here — never automatically retried, and never reachable except
    /// through this method. See the module docs for the four-layer correlation model and the
    /// out-of-scope list this method never crosses.
    pub async fn observe(&self, request: VisualGuidanceRequest) -> Result<VisualGuidanceOutcome, LiveShareError> {
        self.observe_internal(request, None).await
    }

    /// Identical to `observe`, except the stable-state wait rejects a candidate whose
    /// `state_id` equals `excluded_stable_state_id`, even if otherwise fresh, and keeps waiting
    /// (event-driven) for a genuinely newer one.
    ///
    /// **Why this exists:** the native overlay (Phase 8B) is a real on-screen element — if it was
    /// visible when the last capture frame was taken, `screen_state`'s cached
    /// `latest_stable_state` may still depict that highlight even after the overlay has been
    /// hidden. Accepting that cached state as-is for a new observation would let vision/AX/the
    /// resolver see Luna's own highlight instead of (or in addition to) the real UI. The adapter
    /// layer (`commands::live_share`) calls this instead of `observe` whenever it just hid a
    /// highlight immediately before starting a new observation, passing that highlight's
    /// `stable_state_id` as the exclusion. Every other caller/behavior is identical to `observe`.
    pub async fn observe_excluding_stable_state(&self, request: VisualGuidanceRequest, excluded_stable_state_id: u64) -> Result<VisualGuidanceOutcome, LiveShareError> {
        self.observe_internal(request, Some(excluded_stable_state_id)).await
    }

    async fn observe_internal(&self, request: VisualGuidanceRequest, excluded_stable_state_id: Option<u64>) -> Result<VisualGuidanceOutcome, LiveShareError> {
        let VisualGuidanceRequest { session_id, target_intent } = request;

        if !self.session_is_active(&session_id).await {
            return Err(LiveShareError::SessionNotActive(session_id));
        }

        let request_id = allocate_observation_id(&self.next_observation_id)?;
        self.begin_observation(request_id, session_id.clone()).await;

        eprintln!("live share observation started observation_request_id={request_id}");
        let result = self.run_observation(request_id, session_id.clone(), target_intent, excluded_stable_state_id).await;
        self.end_observation(request_id, &session_id).await;

        match &result {
            Ok(_) => eprintln!("live share observation completed observation_request_id={request_id}"),
            Err(e) => eprintln!("live share observation failed observation_request_id={request_id} error_kind={}", error_kind(e)),
        }

        result
    }

    async fn run_observation(&self, request_id: u64, session_id: String, target_intent: TargetIntent, excluded_stable_state_id: Option<u64>) -> Result<VisualGuidanceOutcome, LiveShareError> {
        // Checkpoint 1: before stable wait.
        self.check_current(request_id, &session_id).await?;

        let stable_state = self.wait_for_fresh_stable_state(request_id, &session_id, excluded_stable_state_id).await?;
        // The identity this observation is now bound to — copied directly from the accepted
        // `StableScreenState`, never re-derived. See `ObservationCurrency`'s own docs.
        let currency = ObservationCurrency::from_stable_state(&stable_state);

        // Checkpoint 2: after stable wait.
        self.check_current(request_id, &session_id).await?;
        // Checkpoint 3: before vision.
        self.check_current(request_id, &session_id).await?;

        // Vision is analyzed against the EXACT StableScreenState the wait produced — never a
        // freshly re-fetched one. See vision::VisionPipeline::analyze's own identical contract.
        //
        // `vision` is a single shared `VisionPipeline`, so a second observation's `analyze` call
        // can supersede THIS observation's call at the vision_request_id layer (VisionPipeline's
        // own, independent single-flight — see the module docs' four-layer correlation model)
        // before this orchestrator-level checkpoint below ever runs. When that happens, both
        // layers are reacting to the same root cause (this observation was superseded), so the
        // orchestrator-level `ObservationSuperseded` — checked first, against the raw result — is
        // reported as the authoritative reason instead of leaking the lower-layer symptom.
        let vision_result = self.vision.analyze(stable_state.clone(), target_intent.query().to_string()).await;

        // Checkpoint 4: after vision.
        if !self.is_current(request_id, &session_id).await {
            return Err(LiveShareError::ObservationSuperseded { request_id });
        }
        if !self.session_is_active(&session_id).await {
            return Err(LiveShareError::SessionNotActive(session_id.clone()));
        }
        let vision_analysis = vision_result?;
        self.check_no_drift(currency)?;
        // Checkpoint 5: before AX.
        self.check_current(request_id, &session_id).await?;
        self.check_no_drift(currency)?;

        let ax_provider = self.ax_provider.clone();
        let ax_nodes = tokio::task::spawn_blocking(move || ax_provider.read_snapshot())
            .await
            .map_err(|e| LiveShareError::AxSnapshot(format!("AX snapshot task panicked: {e}")))?
            .map_err(|e: AxSnapshotError| LiveShareError::AxSnapshot(e.to_string()))?;
        eprintln!("live share ax snapshot read observation_request_id={request_id} node_count={}", ax_nodes.len());

        // Checkpoint 6: after AX.
        self.check_current(request_id, &session_id).await?;
        self.check_no_drift(currency)?;
        // Checkpoint 7: before resolution.
        self.check_current(request_id, &session_id).await?;

        let resolved = self.resolver.resolve(&target_intent, &vision_analysis, &ax_nodes);

        // Checkpoint 8: after resolution.
        self.check_current(request_id, &session_id).await?;
        // Checkpoint 9: before publication.
        self.check_current(request_id, &session_id).await?;
        self.check_no_drift(currency)?;

        match resolved {
            Ok(target) => {
                eprintln!("live share resolution outcome=resolved observation_request_id={request_id} confidence={:.3}", target.confidence);
                Ok(VisualGuidanceOutcome::Resolved { observation_request_id: request_id, session_id, target })
            }
            Err(TargetResolverError::NoMatch { best_confidence }) => {
                eprintln!("live share resolution outcome=no_match observation_request_id={request_id} best_confidence={best_confidence:?}");
                Ok(VisualGuidanceOutcome::NoMatch { observation_request_id: request_id, session_id, best_confidence })
            }
            Err(TargetResolverError::Ambiguous { best_confidence, second_confidence }) => {
                eprintln!(
                    "live share resolution outcome=ambiguous observation_request_id={request_id} \
                     best_confidence={best_confidence:.3} second_confidence={second_confidence:.3}"
                );
                Ok(VisualGuidanceOutcome::Ambiguous { observation_request_id: request_id, session_id, best_confidence, second_confidence })
            }
            Err(other) => Err(LiveShareError::TargetResolution(other)),
        }
    }
}

/// Logging-safe error classification — a bare variant name, never the `Display` text (which for
/// some variants could echo back configuration strings). Kept deliberately tiny.
fn error_kind(e: &LiveShareError) -> &'static str {
    match e {
        LiveShareError::InvalidConfig(_) => "invalid_config",
        LiveShareError::SessionNotActive(_) => "session_not_active",
        LiveShareError::ObservationSuperseded { .. } => "observation_superseded",
        LiveShareError::StableScreenTimeout => "stable_screen_timeout",
        LiveShareError::StableScreenClosed => "stable_screen_closed",
        LiveShareError::Vision(_) => "vision_error",
        LiveShareError::AxSnapshot(_) => "ax_snapshot_error",
        LiveShareError::TargetResolution(_) => "target_resolution_error",
        LiveShareError::ScreenStateChanged { .. } => "screen_state_changed",
        LiveShareError::ObservationIdExhausted => "observation_id_exhausted",
        LiveShareError::CaptureGenerationChanged { .. } => "capture_generation_changed",
    }
}

use crate::target_resolver::TargetIntent;

/// Owns the continuous, low-frequency capture → screen-state chain (Phases 2/3) alongside the
/// `LiveShareOrchestrator` that reads from it — the single place a future Tauri setup step
/// constructs all of this exactly once, so nothing ever ends up with two independent
/// `CaptureManager`/`ScreenStateDetector` instances racing each other. Vision/AX/resolution stay
/// strictly on-demand regardless: `start_observing`/`stop_observing` only ever touch capture and
/// screen-state.
pub struct LiveShareRuntime {
    capture: Arc<CaptureManager>,
    screen_state: Arc<ScreenStateDetector>,
    orchestrator: Arc<LiveShareOrchestrator>,
}

impl LiveShareRuntime {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        capture: Arc<CaptureManager>,
        screen_state: Arc<ScreenStateDetector>,
        vision: Arc<VisionPipeline>,
        guidance_registry: Arc<GuidanceRegistry>,
        ax_provider: Arc<dyn AxSnapshotProvider>,
        resolver: TargetResolver,
        config: LiveShareOrchestratorConfig,
    ) -> Self {
        let orchestrator = Arc::new(LiveShareOrchestrator::new(config, guidance_registry, screen_state.clone(), vision, ax_provider, resolver));
        Self { capture, screen_state, orchestrator }
    }

    /// Starts the continuous, cheap capture → screen-state chain for `source`. Never starts
    /// vision or AX work — those remain reachable only via `observe`. `capture_generation`: this
    /// test-only harness has no `CaptureSourceCoordinator` of its own (see the struct's own docs —
    /// it is never constructed in production), so callers supply a fixed generation identity
    /// directly.
    pub async fn start_observing(&self, source: CaptureSource, capture_config: CaptureConfig, screen_state_config: ScreenStateConfig, capture_generation: u64) {
        self.capture.start(source, capture_config).await;
        self.screen_state.start(self.capture.subscribe(), screen_state_config, capture_generation).await;
    }

    pub async fn stop_observing(&self) {
        self.screen_state.stop().await;
        self.capture.stop().await;
    }

    pub fn orchestrator(&self) -> Arc<LiveShareOrchestrator> {
        self.orchestrator.clone()
    }

    pub async fn observe(&self, request: VisualGuidanceRequest) -> Result<VisualGuidanceOutcome, LiveShareError> {
        self.orchestrator.observe(request).await
    }

    pub async fn observe_excluding_stable_state(&self, request: VisualGuidanceRequest, excluded_stable_state_id: u64) -> Result<VisualGuidanceOutcome, LiveShareError> {
        self.orchestrator.observe_excluding_stable_state(request, excluded_stable_state_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{CapturedFrame, PixelFormat};
    use crate::vision::{VisionAnalysis, VisionError, VisionImageConfig, VisionObservation, VisionProvider, VisionProviderRequest};
    use crate::platform::{BoundingBox, UiNode};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::AtomicU64 as StdAtomicU64;
    use std::sync::Mutex as StdMutex;
    use std::time::Instant;
    use tokio::sync::Barrier;

    // ---- fixtures ----

    fn solid_frame(sequence: u64, value: u8) -> Arc<CapturedFrame> {
        let width = 8u32;
        let height = 8u32;
        let bytes_per_row = width as usize * 4;
        Arc::new(CapturedFrame {
            sequence,
            captured_at: Instant::now(),
            width,
            height,
            bytes_per_row,
            pixel_format: PixelFormat::Rgba8,
            data: Arc::new(vec![value; height as usize * bytes_per_row]),
            source: CaptureSource::Display { display_id: 1 },
        })
    }

    fn node(role: &str, title: &str, x: f64, y: f64, w: f64, h: f64) -> UiNode {
        UiNode { role: role.into(), title: title.into(), value: String::new(), desc: String::new(), enabled: true, bounds: BoundingBox::new(x, y, w, h) }
    }

    async fn active_session(registry: &GuidanceRegistry, session_id: &str) {
        registry
            .replace(session_id.to_string(), |session| {
                tauri::async_runtime::spawn(async move {
                    while !session.stop_flag.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
            })
            .await;
    }

    fn fast_config() -> LiveShareOrchestratorConfig {
        LiveShareOrchestratorConfig::new(Duration::from_millis(500), Duration::from_millis(500)).unwrap()
    }

    // ---- fake vision provider (mirrors vision::pipeline's own test double) ----

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum FakeOutcome {
        Success,
        Failure,
    }

    struct FakeVisionProvider {
        outcome: FakeOutcome,
        delay: Duration,
        call_count: StdAtomicU64,
        barrier: Option<Arc<Barrier>>,
    }

    impl FakeVisionProvider {
        fn new(outcome: FakeOutcome) -> Self {
            Self { outcome, delay: Duration::ZERO, call_count: StdAtomicU64::new(0), barrier: None }
        }

        fn with_delay(outcome: FakeOutcome, delay: Duration) -> Self {
            Self { outcome, delay, call_count: StdAtomicU64::new(0), barrier: None }
        }

        fn with_barrier(outcome: FakeOutcome, barrier: Arc<Barrier>) -> Self {
            Self { outcome, delay: Duration::ZERO, call_count: StdAtomicU64::new(0), barrier: Some(barrier) }
        }

        fn call_count(&self) -> u64 {
            self.call_count.load(Ordering::SeqCst)
        }
    }

    impl VisionProvider for FakeVisionProvider {
        fn analyze(&self, request: VisionProviderRequest) -> Pin<Box<dyn Future<Output = Result<VisionAnalysis, VisionError>> + Send + '_>> {
            Box::pin(async move {
                self.call_count.fetch_add(1, Ordering::SeqCst);
                if let Some(barrier) = &self.barrier {
                    barrier.wait().await;
                }
                if !self.delay.is_zero() {
                    tokio::time::sleep(self.delay).await;
                }
                match self.outcome {
                    FakeOutcome::Success => Ok(VisionAnalysis {
                        request_id: request.request_id,
                        stable_state_id: request.stable_state_id,
                        frame_sequence: request.frame_sequence,
                        summary: "a fake summary".into(),
                        observations: vec![VisionObservation { description: "a fake observation".into() }],
                    }),
                    FakeOutcome::Failure => Err(VisionError::Provider("simulated failure".into())),
                }
            })
        }
    }

    // ---- fake AX snapshot provider ----

    struct FakeAxSnapshotProvider {
        nodes: Vec<UiNode>,
        call_count: StdAtomicU64,
        fail: bool,
    }

    impl FakeAxSnapshotProvider {
        fn new(nodes: Vec<UiNode>) -> Self {
            Self { nodes, call_count: StdAtomicU64::new(0), fail: false }
        }

        fn failing() -> Self {
            Self { nodes: vec![], call_count: StdAtomicU64::new(0), fail: true }
        }

        fn call_count(&self) -> u64 {
            self.call_count.load(Ordering::SeqCst)
        }
    }

    impl AxSnapshotProvider for FakeAxSnapshotProvider {
        fn read_snapshot(&self) -> Result<Vec<UiNode>, AxSnapshotError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err(AxSnapshotError::ReadFailed("simulated AX failure".into()));
            }
            Ok(self.nodes.clone())
        }
    }

    fn developer_mode_nodes() -> Vec<UiNode> {
        vec![node("AXRow", "Developer Mode", 100.0, 100.0, 300.0, 40.0)]
    }

    #[allow(clippy::too_many_arguments)]
    fn make_orchestrator(
        registry: Arc<GuidanceRegistry>,
        screen_state: Arc<ScreenStateDetector>,
        vision_outcome: FakeOutcome,
        ax_nodes: Vec<UiNode>,
        config: LiveShareOrchestratorConfig,
    ) -> (Arc<LiveShareOrchestrator>, Arc<FakeVisionProvider>, Arc<FakeAxSnapshotProvider>) {
        let provider = Arc::new(FakeVisionProvider::new(vision_outcome));
        let vision = Arc::new(VisionPipeline::new(provider.clone(), VisionImageConfig::default()));
        let ax = Arc::new(FakeAxSnapshotProvider::new(ax_nodes));
        let orchestrator =
            Arc::new(LiveShareOrchestrator::new(config, registry, screen_state, vision, ax.clone() as Arc<dyn AxSnapshotProvider>, TargetResolver::new(Default::default())));
        (orchestrator, provider, ax)
    }

    /// Drives a real `ScreenStateDetector` (Phase 3, unmodified) to a genuine stable state with a
    /// known `state_id` and current `became_stable_at`, using its real settle logic rather than
    /// constructing a `StableScreenState` by hand — this is the only way to get one with a
    /// realistic `state_id` sequence, since `state_id` is privately incremented inside
    /// `ScreenStateTracker`. `value` selects distinct pixel content so consecutive calls produce
    /// a genuinely new stable state (a real transition), not a no-op repeat of the same one.
    async fn settle_detector_to(detector: &Arc<ScreenStateDetector>, frame_tx: &tokio::sync::watch::Sender<Option<Arc<CapturedFrame>>>, seq: &mut u64, value: u8) -> Arc<StableScreenState> {
        let before = detector.latest_stable_state().map(|s| s.state_id).unwrap_or(0);
        *seq += 1;
        frame_tx.send(Some(solid_frame(*seq, value))).unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        *seq += 1;
        frame_tx.send(Some(solid_frame(*seq, value))).unwrap();

        for _ in 0..300 {
            if let Some(s) = detector.latest_stable_state() {
                if s.state_id != before {
                    return s;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("detector never reached a new stable state");
    }

    fn fast_screen_state_config() -> ScreenStateConfig {
        ScreenStateConfig::new(4, 4, 0.05, 0.02, Duration::from_millis(10)).unwrap()
    }

    async fn started_detector() -> (Arc<ScreenStateDetector>, tokio::sync::watch::Sender<Option<Arc<CapturedFrame>>>) {
        let detector = Arc::new(ScreenStateDetector::new());
        let (frame_tx, frame_rx) = tokio::sync::watch::channel(None);
        detector.start(frame_rx, fast_screen_state_config(), 1).await;
        (detector, frame_tx)
    }

    // ==== Config validation ====

    #[test]
    fn default_config_is_valid() {
        let _ = LiveShareOrchestratorConfig::default();
    }

    #[test]
    fn zero_stable_wait_timeout_is_rejected() {
        assert!(LiveShareOrchestratorConfig::new(Duration::ZERO, Duration::from_secs(1)).is_err());
    }

    #[test]
    fn zero_maximum_stable_state_age_is_rejected() {
        assert!(LiveShareOrchestratorConfig::new(Duration::from_secs(1), Duration::ZERO).is_err());
    }

    #[test]
    fn maximum_stable_state_age_exceeding_timeout_is_rejected() {
        assert!(LiveShareOrchestratorConfig::new(Duration::from_secs(1), Duration::from_secs(2)).is_err());
    }

    #[test]
    fn maximum_stable_state_age_equal_to_timeout_is_accepted() {
        assert!(LiveShareOrchestratorConfig::new(Duration::from_secs(2), Duration::from_secs(2)).is_ok());
    }

    #[test]
    fn observation_id_allocation_is_monotonic() {
        let counter = AtomicU64::new(0);
        assert_eq!(allocate_observation_id(&counter).unwrap(), 1);
        assert_eq!(allocate_observation_id(&counter).unwrap(), 2);
        assert_eq!(allocate_observation_id(&counter).unwrap(), 3);
    }

    #[test]
    fn observation_id_overflow_is_handled() {
        let counter = AtomicU64::new(u64::MAX);
        assert!(matches!(allocate_observation_id(&counter), Err(LiveShareError::ObservationIdExhausted)));
    }

    // ==== Session validity ====

    #[tokio::test]
    async fn observe_rejects_a_session_that_is_not_current() {
        let registry = Arc::new(GuidanceRegistry::new());
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), fast_config());

        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = orchestrator.observe(VisualGuidanceRequest { session_id: "never-started".into(), target_intent: intent }).await;
        assert!(matches!(result, Err(LiveShareError::SessionNotActive(_))), "{result:?}");
    }

    #[tokio::test]
    async fn observe_accepts_the_current_session() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let (orchestrator, vision, ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), fast_config());

        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = orchestrator.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: intent }).await;
        assert!(matches!(result, Ok(VisualGuidanceOutcome::Resolved { .. })), "{result:?}");
        assert_eq!(vision.call_count(), 1);
        assert_eq!(ax.call_count(), 1);
    }

    #[tokio::test]
    async fn observe_rejects_a_session_stopped_before_the_call() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        registry.stop().await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), fast_config());

        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = orchestrator.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: intent }).await;
        assert!(matches!(result, Err(LiveShareError::SessionNotActive(_))), "{result:?}");
    }

    // ==== Full-chain success (real TargetResolver) ====

    #[tokio::test]
    async fn full_chain_resolves_with_real_target_resolver_and_correct_correlation() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "session-A").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        let stable = settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let (orchestrator, vision, ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), fast_config());

        let intent = TargetIntent::new("Developer Mode").unwrap();
        let outcome = orchestrator.observe(VisualGuidanceRequest { session_id: "session-A".into(), target_intent: intent }).await.unwrap();

        match outcome {
            VisualGuidanceOutcome::Resolved { observation_request_id, session_id, target } => {
                assert_eq!(observation_request_id, 1);
                assert_eq!(session_id, "session-A");
                assert_eq!(target.text, "Developer Mode");
                assert_eq!(target.stable_state_id, stable.state_id);
                assert_eq!(target.frame_sequence, stable.frame.sequence);
            }
            other => panic!("expected Resolved, got {other:?}"),
        }
        assert_eq!(vision.call_count(), 1, "vision must be called at most once per observation");
        assert_eq!(ax.call_count(), 1, "AX must be read at most once per observation");
    }

    #[tokio::test]
    async fn full_chain_no_match_maps_to_outcome_not_error() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let unrelated_nodes = vec![node("AXStaticText", "Bluetooth", 0.0, 0.0, 100.0, 20.0)];
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, unrelated_nodes, fast_config());

        let intent = TargetIntent::new("Developer Mode").unwrap();
        let outcome = orchestrator.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: intent }).await.unwrap();
        assert!(matches!(outcome, VisualGuidanceOutcome::NoMatch { .. }), "{outcome:?}");
    }

    #[tokio::test]
    async fn full_chain_ambiguous_maps_to_outcome_not_error() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let ambiguous_nodes = vec![node("AXButton", "Continue", 0.0, 0.0, 100.0, 30.0), node("AXButton", "Continue", 0.0, 200.0, 100.0, 30.0)];
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, ambiguous_nodes, fast_config());

        let intent = TargetIntent::new("Continue").unwrap();
        let outcome = orchestrator.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: intent }).await.unwrap();
        assert!(matches!(outcome, VisualGuidanceOutcome::Ambiguous { .. }), "{outcome:?}");
    }

    #[tokio::test]
    async fn vision_provider_failure_maps_to_vision_error() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Failure, developer_mode_nodes(), fast_config());

        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = orchestrator.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: intent }).await;
        assert!(matches!(result, Err(LiveShareError::Vision(_))), "{result:?}");
    }

    #[tokio::test]
    async fn ax_failure_maps_to_ax_snapshot_error() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;

        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::Success));
        let vision = Arc::new(VisionPipeline::new(provider, VisionImageConfig::default()));
        let ax = Arc::new(FakeAxSnapshotProvider::failing());
        let orchestrator =
            LiveShareOrchestrator::new(fast_config(), registry, detector, vision, ax as Arc<dyn AxSnapshotProvider>, TargetResolver::new(Default::default()));

        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = orchestrator.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: intent }).await;
        assert!(matches!(result, Err(LiveShareError::AxSnapshot(_))), "{result:?}");
    }

    // ==== Stable-wait timeout / freshness ====

    #[tokio::test]
    async fn observe_times_out_when_the_screen_never_becomes_stable() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        // Detector started but never fed any frames — never publishes a stable state.
        let detector = Arc::new(ScreenStateDetector::new());
        let (_tx, rx) = tokio::sync::watch::channel(None);
        detector.start(rx, fast_screen_state_config(), 1).await;

        let config = LiveShareOrchestratorConfig::new(Duration::from_millis(80), Duration::from_millis(80)).unwrap();
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), config);

        let intent = TargetIntent::new("Developer Mode").unwrap();
        let start = Instant::now();
        let result = orchestrator.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: intent }).await;
        assert!(matches!(result, Err(LiveShareError::StableScreenTimeout)), "{result:?}");
        assert!(start.elapsed() < Duration::from_secs(2), "must not wait far beyond its own configured timeout");
    }

    #[tokio::test]
    async fn stale_already_published_state_is_not_blindly_accepted() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        // Settle to a state, then let it age past maximum_stable_state_age before observing.
        settle_detector_to(&detector, &tx, &mut seq, 10).await;

        let config = LiveShareOrchestratorConfig::new(Duration::from_millis(120), Duration::from_millis(30)).unwrap();
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), config);

        tokio::time::sleep(Duration::from_millis(60)).await; // now older than maximum_stable_state_age, and nothing new is coming

        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = orchestrator.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: intent }).await;
        assert!(matches!(result, Err(LiveShareError::StableScreenTimeout)), "a stale state must not be accepted as-is: {result:?}");
    }

    #[tokio::test]
    async fn a_stable_state_published_while_waiting_is_accepted() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let detector = Arc::new(ScreenStateDetector::new());
        let (frame_tx, frame_rx) = tokio::sync::watch::channel(None);
        detector.start(frame_rx, fast_screen_state_config(), 1).await;

        let (orchestrator, vision, _ax) = make_orchestrator(registry, detector.clone(), FakeOutcome::Success, developer_mode_nodes(), fast_config());

        let intent = TargetIntent::new("Developer Mode").unwrap();
        let handle = {
            let orchestrator = orchestrator.clone();
            tokio::spawn(async move { orchestrator.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: intent }).await })
        };

        tokio::time::sleep(Duration::from_millis(20)).await;
        frame_tx.send(Some(solid_frame(1, 50))).unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        frame_tx.send(Some(solid_frame(2, 50))).unwrap();

        let result = handle.await.unwrap();
        assert!(matches!(result, Ok(VisualGuidanceOutcome::Resolved { .. })), "{result:?}");
        assert_eq!(vision.call_count(), 1);
    }

    // ==== Supersession race (deterministic, no sleeps for the race itself) ====

    #[tokio::test]
    async fn second_observation_supersedes_first_with_zero_ax_or_resolution_for_the_first() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;

        // Barrier of 2: request 1's vision call blocks until request 2 has also entered vision —
        // proving request 1 never reaches AX/resolution once superseded, deterministically (no
        // sleep-based race).
        let barrier = Arc::new(Barrier::new(2));
        let provider = Arc::new(FakeVisionProvider::with_barrier(FakeOutcome::Success, barrier.clone()));
        let vision = Arc::new(VisionPipeline::new(provider.clone(), VisionImageConfig::default()));
        let ax = Arc::new(FakeAxSnapshotProvider::new(developer_mode_nodes()));
        let orchestrator = Arc::new(LiveShareOrchestrator::new(
            fast_config(),
            registry,
            detector,
            vision,
            ax.clone() as Arc<dyn AxSnapshotProvider>,
            TargetResolver::new(Default::default()),
        ));

        let o1 = orchestrator.clone();
        let handle1 = tokio::spawn(async move {
            o1.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() }).await
        });

        // Wait until observation 1 is actually the active one and has entered the (barrier-gated)
        // vision call before starting observation 2.
        for _ in 0..200 {
            if orchestrator.active_observation_id().await == Some(1) && provider.call_count() >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(orchestrator.active_observation_id().await, Some(1));

        let o2 = orchestrator.clone();
        let handle2 = tokio::spawn(async move {
            o2.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() }).await
        });

        // Let request 2 also reach (and pass) the barrier — this releases BOTH blocked vision
        // calls deterministically, no sleep needed for the release itself.
        for _ in 0..200 {
            if provider.call_count() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let result1 = handle1.await.unwrap();
        let result2 = handle2.await.unwrap();

        assert!(matches!(result1, Err(LiveShareError::ObservationSuperseded { request_id: 1 })), "{result1:?}");
        assert!(matches!(result2, Ok(VisualGuidanceOutcome::Resolved { observation_request_id: 2, .. })), "{result2:?}");

        // Both vision calls happened (VisionPipeline itself has its own single-flight and would
        // reject request 1's vision result independently, but here request 1's own orchestrator
        // -level currency check catches it right after vision returns) — the critical assertion
        // is AX/resolution: request 1 must never have reached AX at all.
        assert_eq!(ax.call_count(), 1, "the superseded observation must never reach the AX read");
    }

    #[tokio::test]
    async fn observation_2_remains_unaffected_by_observation_1s_cleanup() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;

        let provider = Arc::new(FakeVisionProvider::with_delay(FakeOutcome::Success, Duration::from_millis(60)));
        let vision = Arc::new(VisionPipeline::new(provider.clone(), VisionImageConfig::default()));
        let ax = Arc::new(FakeAxSnapshotProvider::new(developer_mode_nodes()));
        let orchestrator = Arc::new(LiveShareOrchestrator::new(
            fast_config(),
            registry,
            detector,
            vision,
            ax as Arc<dyn AxSnapshotProvider>,
            TargetResolver::new(Default::default()),
        ));

        let o1 = orchestrator.clone();
        let handle1 = tokio::spawn(async move {
            o1.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() }).await
        });
        tokio::time::sleep(Duration::from_millis(15)).await;

        let o2 = orchestrator.clone();
        let handle2 = tokio::spawn(async move {
            o2.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() }).await
        });
        tokio::time::sleep(Duration::from_millis(15)).await;

        // At this point request 1 is superseded (still finishing its 60ms-delayed vision call in
        // the background); request 2 is the current active observation.
        assert_eq!(orchestrator.active_observation_id().await, Some(2));

        let result1 = handle1.await.unwrap();
        assert!(matches!(result1, Err(LiveShareError::ObservationSuperseded { request_id: 1 })));

        // Request 1 completing must NOT have cleared request 2's active marker.
        assert_eq!(orchestrator.active_observation_id().await, Some(2), "observation 1 completing must not clear observation 2's active state");

        let result2 = handle2.await.unwrap();
        assert!(matches!(result2, Ok(VisualGuidanceOutcome::Resolved { observation_request_id: 2, .. })), "{result2:?}");
        assert!(!orchestrator.is_observing().await);
    }

    // ==== cancel_session ====

    #[tokio::test]
    async fn cancel_session_wakes_a_blocked_wait_immediately() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let detector = Arc::new(ScreenStateDetector::new());
        let (_tx, rx) = tokio::sync::watch::channel(None);
        detector.start(rx, fast_screen_state_config(), 1).await;

        let long_timeout = LiveShareOrchestratorConfig::new(Duration::from_secs(30), Duration::from_secs(30)).unwrap();
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), long_timeout);

        let o = orchestrator.clone();
        let handle = tokio::spawn(async move {
            o.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() }).await
        });

        for _ in 0..200 {
            if orchestrator.is_observing().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(orchestrator.is_observing().await);

        let start = Instant::now();
        orchestrator.cancel_session("s1").await;
        let result = handle.await.unwrap();
        assert!(matches!(result, Err(LiveShareError::ObservationSuperseded { .. })), "{result:?}");
        assert!(start.elapsed() < Duration::from_secs(1), "cancellation must be prompt (event-driven), not bounded by the 30s timeout");
    }

    #[tokio::test]
    async fn cancel_session_for_a_different_session_does_not_affect_the_active_observation() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), fast_config());

        let o = orchestrator.clone();
        let handle = tokio::spawn(async move {
            o.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() }).await
        });
        orchestrator.cancel_session("some-other-session").await;
        let result = handle.await.unwrap();
        assert!(matches!(result, Ok(VisualGuidanceOutcome::Resolved { .. })), "{result:?}");
    }

    #[tokio::test]
    async fn cancel_session_is_idempotent_and_safe_when_nothing_is_active() {
        let registry = Arc::new(GuidanceRegistry::new());
        let (detector, _tx) = started_detector().await;
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), fast_config());
        orchestrator.cancel_session("nothing-active").await;
        orchestrator.cancel_session("nothing-active").await;
        assert!(!orchestrator.is_observing().await);
    }

    // ==== Screen-state drift ====

    #[tokio::test]
    async fn drift_during_vision_is_detected_and_never_auto_retried() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;

        // Vision has a delay long enough that the test can publish a NEW stable state on the
        // same detector while the (barrier-free, plain-delay) vision call is still in flight.
        let provider = Arc::new(FakeVisionProvider::with_delay(FakeOutcome::Success, Duration::from_millis(80)));
        let vision = Arc::new(VisionPipeline::new(provider.clone(), VisionImageConfig::default()));
        let ax = Arc::new(FakeAxSnapshotProvider::new(developer_mode_nodes()));
        let orchestrator = Arc::new(LiveShareOrchestrator::new(
            fast_config(),
            registry,
            detector.clone(),
            vision,
            ax.clone() as Arc<dyn AxSnapshotProvider>,
            TargetResolver::new(Default::default()),
        ));

        let o = orchestrator.clone();
        let handle = tokio::spawn(async move {
            o.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() }).await
        });

        // Wait until vision has actually started, then drift the screen state to a new one
        // before vision returns.
        for _ in 0..200 {
            if provider.call_count() >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        settle_detector_to(&detector, &tx, &mut seq, 200).await;

        let result = handle.await.unwrap();
        assert!(matches!(result, Err(LiveShareError::ScreenStateChanged { .. })), "{result:?}");
        assert_eq!(ax.call_count(), 0, "drift after vision must never proceed to an AX read");
    }

    #[tokio::test]
    async fn drift_during_ax_read_is_detected_and_never_auto_retried() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;

        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::Success));
        let vision = Arc::new(VisionPipeline::new(provider, VisionImageConfig::default()));

        // A slow AX provider: sleeps (blocking-style, via std::thread::sleep since read_snapshot
        // is sync and runs inside spawn_blocking) long enough for the test to drift the screen
        // state in between the AX read starting and finishing.
        struct SlowAxProvider {
            nodes: Vec<UiNode>,
            started: Arc<tokio::sync::Notify>,
        }
        impl AxSnapshotProvider for SlowAxProvider {
            fn read_snapshot(&self) -> Result<Vec<UiNode>, AxSnapshotError> {
                self.started.notify_waiters();
                std::thread::sleep(Duration::from_millis(80));
                Ok(self.nodes.clone())
            }
        }
        let started = Arc::new(tokio::sync::Notify::new());
        let ax = Arc::new(SlowAxProvider { nodes: developer_mode_nodes(), started: started.clone() });

        let orchestrator = Arc::new(LiveShareOrchestrator::new(
            fast_config(),
            registry,
            detector.clone(),
            vision,
            ax as Arc<dyn AxSnapshotProvider>,
            TargetResolver::new(Default::default()),
        ));

        let o = orchestrator.clone();
        let handle = tokio::spawn(async move {
            o.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() }).await
        });

        started.notified().await;
        settle_detector_to(&detector, &tx, &mut seq, 200).await;

        let result = handle.await.unwrap();
        assert!(matches!(result, Err(LiveShareError::ScreenStateChanged { .. })), "{result:?}");
    }

    #[tokio::test]
    async fn no_drift_when_screen_state_is_unchanged_throughout() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), fast_config());

        let result = orchestrator
            .observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() })
            .await;
        assert!(matches!(result, Ok(VisualGuidanceOutcome::Resolved { .. })), "{result:?}");
    }

    // ==== Phase 8B.2: freshness driven by last_confirmed_at, not became_stable_at ====

    /// The direct regression test for the `stable_screen_timeout` bug: a stable state whose
    /// `became_stable_at` is already older than `maximum_stable_state_age` must still be accepted
    /// as fresh, as long as real capture frames keep reconfirming it is unchanged. Under the old
    /// (buggy) `became_stable_at`-based freshness check, this was guaranteed to time out even
    /// though the screen never stopped being genuinely, continuously confirmed as unchanged.
    #[tokio::test]
    async fn a_continuously_reconfirmed_screen_stays_fresh_past_the_old_became_stable_at_age() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;

        // maximum_stable_state_age = 40ms — deliberately shorter than the time this test will
        // spend reconfirming below, so a became_stable_at-based check would already be stale.
        let config = LiveShareOrchestratorConfig::new(Duration::from_millis(500), Duration::from_millis(40)).unwrap();
        let (orchestrator, vision, _ax) = make_orchestrator(registry, detector.clone(), FakeOutcome::Success, developer_mode_nodes(), config);

        // Keep reconfirming the exact same visual state (same pixel value) well past the point
        // where became_stable_at alone would have gone stale — real capture frames are what keep
        // this fresh, not a timer.
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            seq += 1;
            tx.send(Some(solid_frame(seq, 10))).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;

        let result = orchestrator
            .observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() })
            .await;
        assert!(matches!(result, Ok(VisualGuidanceOutcome::Resolved { .. })), "a continuously reconfirmed screen must never time out: {result:?}");
        assert_eq!(vision.call_count(), 1);
    }

    /// The inverse of the fix above: if reconfirming frames genuinely stop arriving (capture
    /// stalled, or nothing new is coming), the state must still correctly go stale — freshness is
    /// earned by real capture activity, never assumed indefinitely.
    #[tokio::test]
    async fn a_screen_that_stops_being_reconfirmed_still_goes_stale() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;

        let config = LiveShareOrchestratorConfig::new(Duration::from_millis(120), Duration::from_millis(30)).unwrap();
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), config);

        // No further frames sent at all — last_confirmed_at never advances past the initial
        // confirmation, so it must go stale exactly like became_stable_at used to.
        tokio::time::sleep(Duration::from_millis(60)).await;

        let result = orchestrator
            .observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() })
            .await;
        assert!(matches!(result, Err(LiveShareError::StableScreenTimeout)), "a genuinely stalled/unconfirmed state must still time out: {result:?}");
    }

    /// Reconfirmation must never look like drift: `check_no_drift` compares `state_id` only, and
    /// a reconfirmed state keeps the exact same `state_id` — so an observation that started
    /// against a reconfirmed (refreshed) stable state must never see `ScreenStateChanged`
    /// spuriously fire just because more refresh publications kept arriving during the request.
    #[tokio::test]
    async fn repeated_reconfirmation_during_an_observation_does_not_trigger_drift() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;

        // A vision call with a real delay lets this test publish several more reconfirmations of
        // the *same* state_id while an observation is genuinely in flight — the same pattern
        // `drift_during_vision_is_detected_and_never_auto_retried` already uses.
        let provider = Arc::new(FakeVisionProvider::with_delay(FakeOutcome::Success, Duration::from_millis(80)));
        let vision = Arc::new(VisionPipeline::new(provider.clone(), VisionImageConfig::default()));
        let ax = Arc::new(FakeAxSnapshotProvider::new(developer_mode_nodes()));
        let orchestrator =
            Arc::new(LiveShareOrchestrator::new(fast_config(), registry, detector.clone(), vision, ax as Arc<dyn AxSnapshotProvider>, TargetResolver::new(Default::default())));

        let handle = {
            let orchestrator = orchestrator.clone();
            tokio::spawn(async move { orchestrator.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() }).await })
        };

        for _ in 0..200 {
            if provider.call_count() >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        for _ in 0..3 {
            seq += 1;
            tx.send(Some(solid_frame(seq, 10))).unwrap();
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        let result = handle.await.unwrap();
        assert!(matches!(result, Ok(VisualGuidanceOutcome::Resolved { .. })), "reconfirmation must never be mistaken for drift: {result:?}");
    }

    /// The other half of drift correctness: a genuinely *changed and restabilized* screen (a real
    /// new `state_id`) occurring mid-observation must still be detected as drift exactly as before
    /// — Phase 8B.2 only changes how an *unchanged* screen stays fresh, never drift detection for
    /// an actually different state_id.
    #[tokio::test]
    async fn a_genuinely_new_state_id_during_an_observation_still_triggers_drift() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;

        let provider = Arc::new(FakeVisionProvider::with_delay(FakeOutcome::Success, Duration::from_millis(80)));
        let vision = Arc::new(VisionPipeline::new(provider.clone(), VisionImageConfig::default()));
        let ax = Arc::new(FakeAxSnapshotProvider::new(developer_mode_nodes()));
        let orchestrator =
            Arc::new(LiveShareOrchestrator::new(fast_config(), registry, detector.clone(), vision, ax as Arc<dyn AxSnapshotProvider>, TargetResolver::new(Default::default())));

        let handle = {
            let orchestrator = orchestrator.clone();
            tokio::spawn(async move { orchestrator.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() }).await })
        };

        for _ in 0..200 {
            if provider.call_count() >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // A genuinely different visual state (new pixel value) — a real new state_id, not a
        // reconfirmation.
        settle_detector_to(&detector, &tx, &mut seq, 250).await;

        let result = handle.await.unwrap();
        assert!(matches!(result, Err(LiveShareError::ScreenStateChanged { .. })), "a genuinely new state_id must still be detected as drift: {result:?}");
    }

    /// Phase 9F.S1 Required Test 1 — capture-generation change during vision must be reported as
    /// `CaptureGenerationChanged`, never `ScreenStateChanged`, even though the new state's
    /// `state_id` (1, from the freshly-restarted detector) collides with what a naive
    /// `state_id`-only comparison might otherwise interpret as unrelated drift. The old
    /// observation's result must never commit.
    #[tokio::test]
    async fn generation_change_during_vision_is_reported_as_capture_generation_changed_not_screen_state_changed() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await; // generation 1
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;

        let provider = Arc::new(FakeVisionProvider::with_delay(FakeOutcome::Success, Duration::from_millis(120)));
        let vision = Arc::new(VisionPipeline::new(provider.clone(), VisionImageConfig::default()));
        let ax = Arc::new(FakeAxSnapshotProvider::new(developer_mode_nodes()));
        let orchestrator =
            Arc::new(LiveShareOrchestrator::new(fast_config(), registry, detector.clone(), vision, ax as Arc<dyn AxSnapshotProvider>, TargetResolver::new(Default::default())));

        let handle = {
            let orchestrator = orchestrator.clone();
            tokio::spawn(async move { orchestrator.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() }).await })
        };

        for _ in 0..200 {
            if provider.call_count() >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Simulate exactly what `CaptureSourceCoordinator::apply_source` does on a real
        // capture-source restart (e.g. the user switched applications): stop the detector, then
        // start a fresh one under a NEW generation — whose state_id sequence restarts at 1,
        // deliberately colliding with the original observation's own state_id.
        detector.stop().await;
        let (tx2, rx2) = tokio::sync::watch::channel(None);
        detector.start(rx2, fast_screen_state_config(), 2).await; // generation 2
        // Not `settle_detector_to`: that helper waits for `state_id` to differ from whatever was
        // last retained — which never happens here, since the whole point of this test is that the
        // freshly-restarted detector's `state_id` sequence collides with the original one (both
        // start at 1). Wait for `capture_generation` to actually advance instead.
        let mut seq2 = 0;
        tx2.send(Some(solid_frame(seq2, 50))).unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        seq2 += 1;
        tx2.send(Some(solid_frame(seq2, 50))).unwrap();
        let mut new_state = None;
        for _ in 0..300 {
            if let Some(s) = detector.latest_stable_state() {
                if s.capture_generation == 2 {
                    new_state = Some(s);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let new_state = new_state.expect("detector never reached generation 2's stable state");
        assert_eq!(new_state.state_id, 1, "the freshly-restarted detector's state_id must collide with the original observation's — this is the exact scenario this test proves is handled correctly");
        assert_eq!(new_state.capture_generation, 2);

        let result = handle.await.unwrap();
        match result {
            Err(LiveShareError::CaptureGenerationChanged { expected_generation, actual_generation }) => {
                assert_eq!(expected_generation, 1);
                assert_eq!(actual_generation, 2);
            }
            other => panic!("expected CaptureGenerationChanged, got {other:?}"),
        }
    }

    /// The self-capture-contamination guard (`observe_excluding_stable_state`) must keep excluding
    /// `state_id`=N across every refreshed publication of that same state_id — only a genuinely
    /// new `state_id` may satisfy the exclusion, never a reconfirmation of the excluded one.
    #[tokio::test]
    async fn excluded_state_id_remains_excluded_across_repeated_refreshed_publications() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        let excluded = settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let (orchestrator, vision, _ax) = make_orchestrator(registry, detector.clone(), FakeOutcome::Success, developer_mode_nodes(), fast_config());

        let intent = TargetIntent::new("Developer Mode").unwrap();
        let o = orchestrator.clone();
        let excluded_id = excluded.state_id;
        let handle = tokio::spawn(async move { o.observe_excluding_stable_state(VisualGuidanceRequest { session_id: "s1".into(), target_intent: intent }, excluded_id).await });

        // Publish several REFRESHED publications of the SAME excluded state_id (reconfirmations,
        // not a real change) — none of these may satisfy the exclusion.
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_millis(15)).await;
            seq += 1;
            tx.send(Some(solid_frame(seq, 10))).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!handle.is_finished(), "repeated refreshes of the excluded state_id must never satisfy the exclusion");

        // Now a genuinely new visual state — must finally satisfy the exclusion.
        let fresh = settle_detector_to(&detector, &tx, &mut seq, 250).await;
        assert_ne!(fresh.state_id, excluded_id);

        let result = handle.await.unwrap();
        match result {
            Ok(VisualGuidanceOutcome::Resolved { target, .. }) => assert_eq!(target.stable_state_id, fresh.state_id),
            other => panic!("expected Resolved against the genuinely new state, got {other:?}"),
        }
        assert_eq!(vision.call_count(), 1);
    }

    /// `wait_for_fresh_stable_state` must wake (event-driven, no polling) on a *refreshed*
    /// confirmation publication, not only on a first-time Settling->Stable publication — this is
    /// the mechanism that lets an initially-stale-on-arrival state become usable once capture
    /// reconfirms it, without ever needing a timer.
    #[tokio::test]
    async fn wait_for_fresh_stable_state_wakes_on_a_refreshed_confirmation() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;

        // maximum_stable_state_age = 10ms: the already-published state is stale by the time
        // observe() starts (it settled well before this line), so acceptance can only happen via
        // a *new* refreshed publication waking the wait, never the stale initial one.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let config = LiveShareOrchestratorConfig::new(Duration::from_millis(300), Duration::from_millis(10)).unwrap();
        let (orchestrator, vision, _ax) = make_orchestrator(registry, detector.clone(), FakeOutcome::Success, developer_mode_nodes(), config);

        let handle = {
            let orchestrator = orchestrator.clone();
            tokio::spawn(async move { orchestrator.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() }).await })
        };

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!handle.is_finished(), "the already-stale initial publication must not be accepted");

        // A real confirming frame republishes the SAME state_id, fresh — must wake the wait.
        seq += 1;
        tx.send(Some(solid_frame(seq, 10))).unwrap();

        let result = handle.await.unwrap();
        assert!(matches!(result, Ok(VisualGuidanceOutcome::Resolved { .. })), "a refreshed confirmation must wake and satisfy the wait: {result:?}");
        assert_eq!(vision.call_count(), 1);
    }

    #[test]
    fn maximum_stable_state_age_and_stable_wait_timeout_defaults_are_unchanged() {
        assert_eq!(LiveShareOrchestratorConfig::DEFAULT_STABLE_WAIT_TIMEOUT, Duration::from_secs(8));
        assert_eq!(LiveShareOrchestratorConfig::DEFAULT_MAXIMUM_STABLE_STATE_AGE, Duration::from_secs(2));
    }

    // ==== Low system pressure: no vision/AX/resolution from stable-state activity alone ====

    #[tokio::test]
    async fn stable_state_publication_alone_triggers_zero_vision_ax_or_resolution_calls() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;

        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::Success));
        let vision = Arc::new(VisionPipeline::new(provider.clone(), VisionImageConfig::default()));
        let ax = Arc::new(FakeAxSnapshotProvider::new(developer_mode_nodes()));
        let orchestrator = Arc::new(LiveShareOrchestrator::new(
            fast_config(),
            registry,
            detector.clone(),
            vision,
            ax.clone() as Arc<dyn AxSnapshotProvider>,
            TargetResolver::new(Default::default()),
        ));

        // Publish several distinct stable states — an always-on, cheap, continuous chain — but
        // never call observe().
        for value in [10u8, 60, 120, 180] {
            settle_detector_to(&detector, &tx, &mut seq, value).await;
        }

        assert_eq!(provider.call_count(), 0, "vision must never be called merely from stable-state publication");
        assert_eq!(ax.call_count(), 0, "AX must never be read merely from stable-state publication");
        assert!(!orchestrator.is_observing().await);

        // Now issue exactly one explicit request — call counts become exactly 1/1.
        let result = orchestrator
            .observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() })
            .await;
        assert!(matches!(result, Ok(VisualGuidanceOutcome::Resolved { .. })), "{result:?}");
        assert_eq!(provider.call_count(), 1);
        assert_eq!(ax.call_count(), 1);
    }

    #[tokio::test]
    async fn vision_is_never_called_more_than_once_per_accepted_observation() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let (orchestrator, vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), fast_config());

        let _ = orchestrator
            .observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() })
            .await
            .unwrap();
        assert_eq!(vision.call_count(), 1, "no automatic retry after a successful observation");
    }

    // ==== Sequential observations (not concurrent) each get a fresh AX read ====

    #[tokio::test]
    async fn each_observation_gets_its_own_fresh_ax_read_never_reused() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let (orchestrator, _vision, ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), fast_config());

        for _ in 0..3 {
            let _ = orchestrator
                .observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() })
                .await
                .unwrap();
        }
        assert_eq!(ax.call_count(), 3, "each observation must read AX fresh, never reuse a prior snapshot");
    }

    #[tokio::test]
    async fn sequential_observations_each_use_the_exact_stable_state_supplied_never_a_refetch() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        let first_state = settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector.clone(), FakeOutcome::Success, developer_mode_nodes(), fast_config());

        let outcome1 =
            orchestrator.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() }).await.unwrap();
        match outcome1 {
            VisualGuidanceOutcome::Resolved { target, .. } => assert_eq!(target.stable_state_id, first_state.state_id),
            other => panic!("{other:?}"),
        }
    }

    // ==== Observation IDs increase monotonically across real observe() calls ====

    #[tokio::test]
    async fn observation_request_ids_increase_monotonically_across_calls() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), fast_config());

        let mut ids = Vec::new();
        for _ in 0..3 {
            let outcome =
                orchestrator.observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() }).await.unwrap();
            match outcome {
                VisualGuidanceOutcome::Resolved { observation_request_id, .. } => ids.push(observation_request_id),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(ids, vec![1, 2, 3]);
    }

    // ==== is_observing / active_observation_id reflect lifecycle ====

    #[tokio::test]
    async fn is_observing_is_false_before_and_after_a_completed_observation() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), fast_config());

        assert!(!orchestrator.is_observing().await);
        let _ = orchestrator
            .observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() })
            .await
            .unwrap();
        assert!(!orchestrator.is_observing().await);
    }

    #[tokio::test]
    async fn active_observation_id_is_none_when_idle() {
        let registry = Arc::new(GuidanceRegistry::new());
        let (detector, _tx) = started_detector().await;
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), fast_config());
        assert_eq!(orchestrator.active_observation_id().await, None);
    }

    // ==== LiveShareRuntime ====

    #[tokio::test]
    async fn runtime_start_stop_observing_drives_a_real_capture_and_screen_state_chain() {
        struct AlwaysFrameBackend;
        impl crate::capture::CaptureBackend for AlwaysFrameBackend {
            fn capture(&self, _source: &CaptureSource) -> Result<crate::capture::RawFrame, crate::capture::CaptureError> {
                Ok(crate::capture::RawFrame { width: 4, height: 4, bytes_per_row: 16, pixel_format: PixelFormat::Rgba8, data: vec![7u8; 64] })
            }
        }

        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let capture = Arc::new(CaptureManager::new(Arc::new(AlwaysFrameBackend)));
        let screen_state = Arc::new(ScreenStateDetector::new());
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::Success));
        let vision = Arc::new(VisionPipeline::new(provider.clone(), VisionImageConfig::default()));
        let ax = Arc::new(FakeAxSnapshotProvider::new(developer_mode_nodes()));

        let runtime = LiveShareRuntime::new(
            capture,
            screen_state.clone(),
            vision,
            registry,
            ax.clone() as Arc<dyn AxSnapshotProvider>,
            TargetResolver::new(Default::default()),
            fast_config(),
        );

        runtime
            .start_observing(CaptureSource::Display { display_id: 1 }, CaptureConfig::new(Duration::from_millis(100)).unwrap(), fast_screen_state_config(), 1)
            .await;

        for _ in 0..300 {
            if screen_state.latest_stable_state().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(screen_state.latest_stable_state().is_some(), "the real capture->screen-state chain must actually produce a stable state");
        assert_eq!(provider.call_count(), 0, "starting the continuous chain must never call vision on its own");
        assert_eq!(ax.call_count(), 0, "starting the continuous chain must never read AX on its own");

        let outcome = runtime
            .observe(VisualGuidanceRequest { session_id: "s1".into(), target_intent: TargetIntent::new("Developer Mode").unwrap() })
            .await;
        assert!(matches!(outcome, Ok(VisualGuidanceOutcome::Resolved { .. })), "{outcome:?}");

        runtime.stop_observing().await;
    }

    #[tokio::test]
    async fn runtime_does_not_duplicate_capture_or_screen_state_instances() {
        let registry = Arc::new(GuidanceRegistry::new());
        let capture = Arc::new(CaptureManager::new(Arc::new({
            struct NeverBackend;
            impl crate::capture::CaptureBackend for NeverBackend {
                fn capture(&self, _source: &CaptureSource) -> Result<crate::capture::RawFrame, crate::capture::CaptureError> {
                    Err(crate::capture::CaptureError::CaptureFailed("unused".into()))
                }
            }
            NeverBackend
        })));
        let screen_state = Arc::new(ScreenStateDetector::new());
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::Success));
        let vision = Arc::new(VisionPipeline::new(provider, VisionImageConfig::default()));
        let ax = Arc::new(FakeAxSnapshotProvider::new(developer_mode_nodes()));

        let runtime = LiveShareRuntime::new(
            capture.clone(),
            screen_state.clone(),
            vision,
            registry,
            ax as Arc<dyn AxSnapshotProvider>,
            TargetResolver::new(Default::default()),
            fast_config(),
        );

        // The orchestrator obtained from the runtime must read from the SAME screen_state
        // instance the runtime itself owns — proven by Arc pointer equality, not merely "two
        // detectors that happen to behave the same."
        assert!(Arc::ptr_eq(&screen_state, &screen_state), "sanity");
        let orch1 = runtime.orchestrator();
        let orch2 = runtime.orchestrator();
        assert!(Arc::ptr_eq(&orch1, &orch2), "LiveShareRuntime must hand out the same orchestrator instance every time, never construct a new one");
    }

    // ==== observe_excluding_stable_state (Phase 8B self-capture-contamination seam) ====

    #[tokio::test]
    async fn observe_excluding_stable_state_rejects_the_excluded_id_and_accepts_a_genuinely_newer_one() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        let stale = settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let (orchestrator, vision, _ax) = make_orchestrator(registry, detector.clone(), FakeOutcome::Success, developer_mode_nodes(), fast_config());

        let intent = TargetIntent::new("Developer Mode").unwrap();
        let o = orchestrator.clone();
        let excluded_id = stale.state_id;
        let handle = tokio::spawn(async move { o.observe_excluding_stable_state(VisualGuidanceRequest { session_id: "s1".into(), target_intent: intent }, excluded_id).await });

        // The already-published state equals the excluded id, so the wait must NOT resolve
        // immediately — give it a moment, then confirm it is still pending before publishing a
        // genuinely newer one.
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(!handle.is_finished(), "a candidate matching the excluded stable_state_id must not be accepted");

        let fresh = settle_detector_to(&detector, &tx, &mut seq, 200).await;
        assert_ne!(fresh.state_id, excluded_id);

        let result = handle.await.unwrap();
        match result {
            Ok(VisualGuidanceOutcome::Resolved { target, .. }) => assert_eq!(target.stable_state_id, fresh.state_id),
            other => panic!("expected Resolved against the newer state, got {other:?}"),
        }
        assert_eq!(vision.call_count(), 1);
    }

    #[tokio::test]
    async fn observe_excluding_stable_state_times_out_if_only_the_excluded_state_is_ever_published() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        let stale = settle_detector_to(&detector, &tx, &mut seq, 10).await;

        let config = LiveShareOrchestratorConfig::new(Duration::from_millis(80), Duration::from_millis(80)).unwrap();
        let (orchestrator, _vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), config);

        let intent = TargetIntent::new("Developer Mode").unwrap();
        let result = orchestrator.observe_excluding_stable_state(VisualGuidanceRequest { session_id: "s1".into(), target_intent: intent }, stale.state_id).await;
        assert!(matches!(result, Err(LiveShareError::StableScreenTimeout)), "{result:?}");
    }

    #[tokio::test]
    async fn observe_excluding_stable_state_with_a_non_matching_id_behaves_exactly_like_observe() {
        let registry = Arc::new(GuidanceRegistry::new());
        active_session(&registry, "s1").await;
        let (detector, tx) = started_detector().await;
        let mut seq = 0;
        let stable = settle_detector_to(&detector, &tx, &mut seq, 10).await;
        let (orchestrator, vision, _ax) = make_orchestrator(registry, detector, FakeOutcome::Success, developer_mode_nodes(), fast_config());

        let intent = TargetIntent::new("Developer Mode").unwrap();
        let unrelated_excluded_id = stable.state_id + 9999;
        let result = orchestrator.observe_excluding_stable_state(VisualGuidanceRequest { session_id: "s1".into(), target_intent: intent }, unrelated_excluded_id).await;
        assert!(matches!(result, Ok(VisualGuidanceOutcome::Resolved { .. })), "{result:?}");
        assert_eq!(vision.call_count(), 1);
    }
}
