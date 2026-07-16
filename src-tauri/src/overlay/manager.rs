//! Logical highlight lifecycle — generation allocation, latest-highlight-wins supersession,
//! "hide only if still current" race protection (the exact same discipline
//! `vision::VisionPipeline`, `live_share::orchestrator`, and `live_share::CaptureSourceCoordinator`
//! already each independently implement for their own single-flight/generation state), and the
//! one bounded auto-hide lifecycle task per visible highlight. Owns no native AppKit object —
//! everything native lives behind `NativeOverlayBackend`, dispatched to the main thread only
//! inside `overlay::macos`.
use crate::coordinate_mapping::OverlayGeometry;
use crate::overlay::backend::{NativeHighlightRequest, NativeOverlayBackend, NativeOverlayError};
use crate::overlay::geometry::compute_presentation_rect;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

/// Distinguishes the failure classes `OverlayManager` can actually produce. Stale-generation/
/// cancelled/no-longer-current outcomes are **not** errors — they are normal, expected lifecycle
/// results (Phase 8B report §29), never surfaced through this type.
#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum OverlayError {
    #[error("invalid overlay configuration: {0}")]
    InvalidConfig(String),
    #[error("highlight generation counter exhausted")]
    GenerationOverflow,
    #[error("native overlay error: {0}")]
    Native(#[from] NativeOverlayError),
}

/// Minimal, non-semantic visual configuration — geometry/timing only, no color/theme engine
/// (Phase 8B report §17/§40: a single native default visual style is used, not exposed here).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayConfig {
    pub highlight_padding_points: f64,
    pub corner_radius_points: f64,
    pub border_width_points: f64,
    /// How long the highlight remains fully visible (after the pulse, before the fade starts).
    pub visible_duration: Duration,
    /// Duration of one pulse repetition — the *total* pulse phase lasts `pulse_duration * pulse_count`.
    pub pulse_duration: Duration,
    /// Bounded, small (Phase 8B report §19/§50) — never an infinite/looping animation.
    pub pulse_count: u32,
    pub fade_duration: Duration,
}

impl OverlayConfig {
    pub const DEFAULT_PADDING_POINTS: f64 = 6.0;
    pub const DEFAULT_CORNER_RADIUS_POINTS: f64 = 10.0;
    pub const DEFAULT_BORDER_WIDTH_POINTS: f64 = 3.0;
    pub const DEFAULT_VISIBLE_DURATION: Duration = Duration::from_millis(1200);
    pub const DEFAULT_PULSE_DURATION: Duration = Duration::from_millis(450);
    pub const DEFAULT_PULSE_COUNT: u32 = 2;
    pub const DEFAULT_FADE_DURATION: Duration = Duration::from_millis(350);

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        highlight_padding_points: f64,
        corner_radius_points: f64,
        border_width_points: f64,
        visible_duration: Duration,
        pulse_duration: Duration,
        pulse_count: u32,
        fade_duration: Duration,
    ) -> Result<Self, OverlayError> {
        for (name, v) in [
            ("highlight_padding_points", highlight_padding_points),
            ("corner_radius_points", corner_radius_points),
            ("border_width_points", border_width_points),
        ] {
            if !v.is_finite() || v < 0.0 {
                return Err(OverlayError::InvalidConfig(format!("{name} must be finite and >= 0, got {v}")));
            }
        }
        if pulse_count > 0 && pulse_duration.is_zero() {
            return Err(OverlayError::InvalidConfig("pulse_duration must be > 0 when pulse_count > 0".into()));
        }
        if fade_duration.is_zero() {
            return Err(OverlayError::InvalidConfig("fade_duration must be > 0".into()));
        }
        Ok(Self { highlight_padding_points, corner_radius_points, border_width_points, visible_duration, pulse_duration, pulse_count, fade_duration })
    }

    /// The deterministic maximum lifetime of one highlight, from native show to native hide —
    /// `pulse_duration * pulse_count` (pulse phase) + `visible_duration` (static hold) +
    /// `fade_duration` (Phase 8B report §52). Checked arithmetic: a pathological config could in
    /// principle overflow `Duration`; this is rejected rather than silently saturating/panicking.
    pub fn max_lifetime(&self) -> Result<Duration, OverlayError> {
        let pulse_total = self
            .pulse_duration
            .checked_mul(self.pulse_count)
            .ok_or_else(|| OverlayError::InvalidConfig("pulse_duration * pulse_count overflowed".into()))?;
        pulse_total
            .checked_add(self.visible_duration)
            .and_then(|d| d.checked_add(self.fade_duration))
            .ok_or_else(|| OverlayError::InvalidConfig("total highlight lifetime overflowed".into()))
    }
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self::new(
            Self::DEFAULT_PADDING_POINTS,
            Self::DEFAULT_CORNER_RADIUS_POINTS,
            Self::DEFAULT_BORDER_WIDTH_POINTS,
            Self::DEFAULT_VISIBLE_DURATION,
            Self::DEFAULT_PULSE_DURATION,
            Self::DEFAULT_PULSE_COUNT,
            Self::DEFAULT_FADE_DURATION,
        )
        .expect("default OverlayConfig must be valid")
    }
}

/// One correlated request to show a highlight — geometry plus exactly the correlation IDs
/// overlay lifecycle decisions need (Phase 8B report §8). Deliberately excludes vision
/// summary/observations, AX label/value, target intent, window title, and application name —
/// none of those are geometry, and none belong in this layer.
#[derive(Debug, Clone)]
pub struct HighlightRequest {
    pub session_id: String,
    pub observation_request_id: u64,
    pub source_generation: u64,
    /// The `stable_state_id` (from the `ResolvedTarget` this highlight visualizes) the screen was
    /// in when this highlight was computed. Reported back by `prepare_for_observation` when this
    /// highlight is later hidden, so the caller can exclude it from the next observation's
    /// stable-wait (self-capture-contamination guard — see `overlay::mod`'s module docs).
    pub stable_state_id: u64,
    pub geometry: OverlayGeometry,
}

/// The manager's own bookkeeping for the currently-visible (or in-flight-showing) highlight.
/// This is the **logical lifecycle authority** — `overlay::macos`'s native state additionally
/// tracks "the last generation physically submitted to AppKit" for its own defense-in-depth
/// guard, but `OverlayManager.active` is what every cancellation/supersession decision is made
/// against (Phase 8B report §24).
struct ActiveHighlight {
    generation: u64,
    session_id: String,
    observation_request_id: u64,
    source_generation: u64,
    stable_state_id: u64,
    lifecycle_task: tauri::async_runtime::JoinHandle<()>,
}

/// Owns highlight lifecycle state and the one native backend used to show/hide it. Deliberately
/// knows nothing about vision, AX, `TargetResolver`, capture, or Ollama (Phase 8B report §6) —
/// only geometry and correlation IDs ever reach this type.
pub struct OverlayManager {
    backend: Arc<dyn NativeOverlayBackend>,
    config: OverlayConfig,
    next_generation: AtomicU64,
    /// `Arc`-wrapped specifically so the bounded auto-hide lifecycle task spawned by `show` can
    /// hold its own `'static` clone of the same mutex, rather than borrowing `&self` (which
    /// cannot outlive the `show` call that spawns the task).
    active: Arc<AsyncMutex<Option<ActiveHighlight>>>,
}

/// Allocates the next highlight generation, starting at 1 (0 reserved for "nothing shown yet") —
/// mirrors `vision::pipeline::allocate_id`/`live_share::orchestrator::allocate_observation_id`.
/// Checked, never silently wraps.
fn allocate_generation(counter: &AtomicU64) -> Result<u64, OverlayError> {
    let mut current = counter.load(Ordering::SeqCst);
    loop {
        let next = current.checked_add(1).ok_or(OverlayError::GenerationOverflow)?;
        match counter.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return Ok(next),
            Err(actual) => current = actual,
        }
    }
}

impl OverlayManager {
    pub fn new(backend: Arc<dyn NativeOverlayBackend>, config: OverlayConfig) -> Self {
        Self { backend, config, next_generation: AtomicU64::new(0), active: Arc::new(AsyncMutex::new(None)) }
    }

    /// Shows one new highlight, superseding whatever was previously active. Returns the newly
    /// allocated `highlight_generation` on success.
    ///
    /// Supersession order: allocate the new generation, install it as active (aborting the
    /// previous lifecycle task — its own generation check would have prevented it from hiding
    /// this new highlight anyway, but aborting also stops it from doing a redundant no-op native
    /// hide call later), *then* call the native backend. This mirrors
    /// `live_share::CaptureSourceCoordinator`'s exact "install intent, then do the slow native
    /// work" ordering, and guarantees the manager's own `active` state is never left pointing at
    /// a generation the backend was never even asked to show.
    pub async fn show(&self, request: HighlightRequest) -> Result<u64, OverlayError> {
        let generation = allocate_generation(&self.next_generation)?;

        let presentation_rect = compute_presentation_rect(
            &request.geometry.target_local_bounds,
            self.config.highlight_padding_points,
            request.geometry.display_global_bounds.width,
            request.geometry.display_global_bounds.height,
        )
        .map_err(|e| OverlayError::InvalidConfig(e.to_string()))?;

        {
            let mut guard = self.active.lock().await;
            if let Some(previous) = guard.take() {
                previous.lifecycle_task.abort();
                eprintln!(
                    "overlay highlight superseded highlight_generation={} observation_request_id={}",
                    previous.generation, previous.observation_request_id
                );
            }
            // Installed *before* the native call — a concurrent `hide_all`/`cancel_session` that
            // runs between here and the native call below will correctly see this generation as
            // current and hide it, rather than racing against an uninitialized `active`.
            let lifecycle_task = tauri::async_runtime::spawn(async move {});
            *guard = Some(ActiveHighlight {
                generation,
                session_id: request.session_id.clone(),
                observation_request_id: request.observation_request_id,
                source_generation: request.source_generation,
                stable_state_id: request.stable_state_id,
                lifecycle_task,
            });
        }

        let native_request = NativeHighlightRequest {
            highlight_generation: generation,
            display_id: request.geometry.display_id,
            display_global_bounds: request.geometry.display_global_bounds,
            presentation_rect,
            config: self.config,
        };

        if let Err(e) = self.backend.show_highlight(native_request).await {
            // Native show failed — invalidate the attempted generation (only if it's still the
            // one we just installed; a newer `show` could have already superseded it while this
            // native call was in flight) and never retry (Phase 8B report §47).
            let mut guard = self.active.lock().await;
            if guard.as_ref().is_some_and(|a| a.generation == generation) {
                guard.take();
            }
            return Err(OverlayError::Native(e));
        }

        // Replace the placeholder lifecycle task with the real bounded auto-hide task, but only
        // if this generation is still current (it may already have been superseded while the
        // native call above was in flight). The task holds its own `Arc` clone of `active` —
        // never a borrow of `self` — so it is safely `'static` regardless of how long `self`
        // itself lives.
        let max_lifetime = self.config.max_lifetime()?;
        let backend = self.backend.clone();
        let active_arc = self.active.clone();
        let mut guard = self.active.lock().await;
        if let Some(active) = guard.as_mut() {
            if active.generation == generation {
                active.lifecycle_task.abort(); // replace the no-op placeholder
                active.lifecycle_task = tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(max_lifetime).await;
                    let mut guard = active_arc.lock().await;
                    if guard.as_ref().is_some_and(|a| a.generation == generation) {
                        guard.take();
                        drop(guard);
                        if let Err(e) = backend.hide(generation).await {
                            eprintln!("overlay auto-hide failed highlight_generation={generation} error_kind={e:?}");
                        } else {
                            eprintln!("overlay highlight auto-hidden highlight_generation={generation}");
                        }
                    }
                });
            }
        }

        Ok(generation)
    }

    /// Hides the current highlight (if any) unconditionally and returns whether one was actually
    /// visible/showing — used by `prepare_for_observation` (Phase 8B report §44) to decide
    /// whether a fresh stable state must be awaited before the next observation begins.
    pub async fn hide_all(&self) -> bool {
        let mut guard = self.active.lock().await;
        let Some(active) = guard.take() else {
            return false;
        };
        active.lifecycle_task.abort();
        drop(guard);
        if let Err(e) = self.backend.hide(active.generation).await {
            eprintln!("overlay hide_all native hide failed highlight_generation={} error_kind={e:?}", active.generation);
        }
        true
    }

    /// Hides the current highlight (if any) and reports the `stable_state_id` it was tied to —
    /// the self-capture-contamination seam: `commands::live_share` calls this immediately before
    /// starting a new observation, and if it returns `Some`, passes that id to
    /// `LiveShareOrchestrator::observe_excluding_stable_state` so a `screen_state` reading still
    /// depicting the highlight just hidden can never be blindly accepted as fresh. Returns `None`
    /// when nothing was showing — no exclusion is needed.
    pub async fn prepare_for_observation(&self) -> Option<u64> {
        let mut guard = self.active.lock().await;
        let active = guard.take()?;
        active.lifecycle_task.abort();
        drop(guard);
        if let Err(e) = self.backend.hide(active.generation).await {
            eprintln!("overlay prepare_for_observation native hide failed highlight_generation={} error_kind={e:?}", active.generation);
        }
        Some(active.stable_state_id)
    }

    /// Hides the current highlight only if it belongs to `session_id` — a late cancellation for
    /// an old session must never hide a newer session's highlight (Phase 8B report §23/§60).
    pub async fn cancel_session(&self, session_id: &str) {
        let owned = { self.active.lock().await.as_ref().is_some_and(|a| a.session_id == session_id) };
        if owned {
            self.hide_all().await;
        }
    }

    /// Hides the current highlight only if its `source_generation` no longer matches
    /// `current_source_generation` — called from the request-time revalidation seam
    /// (`prepare_for_observation`/pre-show checks) and, where wired, from a background
    /// source-generation watcher (Phase 8B report §25/§62).
    pub async fn cancel_stale_source_generation(&self, current_source_generation: u64) {
        let stale = { self.active.lock().await.as_ref().is_some_and(|a| a.source_generation != current_source_generation) };
        if stale {
            self.hide_all().await;
        }
    }

    pub async fn is_showing(&self) -> bool {
        self.active.lock().await.is_some()
    }

    pub async fn current_generation(&self) -> Option<u64> {
        self.active.lock().await.as_ref().map(|a| a.generation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinate_mapping::{AxGlobalRect, DisplayGlobalRect, OverlayLocalRect};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::AtomicU64 as StdAtomicU64;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::Barrier;

    fn fast_config() -> OverlayConfig {
        OverlayConfig::new(6.0, 10.0, 3.0, Duration::from_millis(20), Duration::from_millis(10), 1, Duration::from_millis(10)).unwrap()
    }

    fn geometry(display_id: u32) -> OverlayGeometry {
        OverlayGeometry {
            display_id,
            display_global_bounds: DisplayGlobalRect::new(0.0, 0.0, 1920.0, 1080.0).unwrap(),
            target_global_bounds: AxGlobalRect::new(100.0, 100.0, 200.0, 50.0).unwrap(),
            target_local_bounds: OverlayLocalRect::new(100.0, 100.0, 200.0, 50.0).unwrap(),
            scale_factor: 2.0,
        }
    }

    fn request(session_id: &str, observation_request_id: u64, source_generation: u64) -> HighlightRequest {
        request_with_stable_state(session_id, observation_request_id, source_generation, 42)
    }

    fn request_with_stable_state(session_id: &str, observation_request_id: u64, source_generation: u64, stable_state_id: u64) -> HighlightRequest {
        HighlightRequest { session_id: session_id.into(), observation_request_id, source_generation, stable_state_id, geometry: geometry(1) }
    }

    // ---- fake backend ----

    #[derive(Debug, Clone, PartialEq)]
    enum Op {
        Show(u64),
        Hide(u64),
    }

    struct FakeBackend {
        show_count: StdAtomicU64,
        hide_count: StdAtomicU64,
        ops: StdMutex<Vec<Op>>,
        fail_next_show: StdMutex<bool>,
        show_barrier: StdMutex<Option<Arc<Barrier>>>,
    }

    impl FakeBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self { show_count: StdAtomicU64::new(0), hide_count: StdAtomicU64::new(0), ops: StdMutex::new(Vec::new()), fail_next_show: StdMutex::new(false), show_barrier: StdMutex::new(None) })
        }
        fn show_count(&self) -> u64 {
            self.show_count.load(Ordering::SeqCst)
        }
        fn hide_count(&self) -> u64 {
            self.hide_count.load(Ordering::SeqCst)
        }
        fn ops(&self) -> Vec<Op> {
            self.ops.lock().unwrap().clone()
        }
        fn fail_next_show(&self) {
            *self.fail_next_show.lock().unwrap() = true;
        }
        fn block_next_show(&self, barrier: Arc<Barrier>) {
            *self.show_barrier.lock().unwrap() = Some(barrier);
        }
    }

    impl NativeOverlayBackend for FakeBackend {
        fn show_highlight(&self, request: NativeHighlightRequest) -> Pin<Box<dyn Future<Output = Result<(), NativeOverlayError>> + Send + '_>> {
            Box::pin(async move {
                self.show_count.fetch_add(1, Ordering::SeqCst);
                self.ops.lock().unwrap().push(Op::Show(request.highlight_generation));
                let barrier = self.show_barrier.lock().unwrap().take();
                if let Some(barrier) = barrier {
                    barrier.wait().await;
                }
                if std::mem::take(&mut *self.fail_next_show.lock().unwrap()) {
                    return Err(NativeOverlayError::WindowCreationFailed);
                }
                Ok(())
            })
        }
        fn hide(&self, generation: u64) -> Pin<Box<dyn Future<Output = Result<(), NativeOverlayError>> + Send + '_>> {
            Box::pin(async move {
                self.hide_count.fetch_add(1, Ordering::SeqCst);
                self.ops.lock().unwrap().push(Op::Hide(generation));
                Ok(())
            })
        }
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

    // ---- config validation ----

    #[test]
    fn default_config_is_valid() {
        let _ = OverlayConfig::default();
    }

    #[test]
    fn negative_padding_rejected() {
        assert!(OverlayConfig::new(-1.0, 10.0, 3.0, Duration::from_millis(1), Duration::from_millis(1), 1, Duration::from_millis(1)).is_err());
    }

    #[test]
    fn nan_padding_rejected() {
        assert!(OverlayConfig::new(f64::NAN, 10.0, 3.0, Duration::from_millis(1), Duration::from_millis(1), 1, Duration::from_millis(1)).is_err());
    }

    #[test]
    fn negative_corner_radius_rejected() {
        assert!(OverlayConfig::new(0.0, -1.0, 3.0, Duration::from_millis(1), Duration::from_millis(1), 1, Duration::from_millis(1)).is_err());
    }

    #[test]
    fn nan_border_width_rejected() {
        assert!(OverlayConfig::new(0.0, 10.0, f64::NAN, Duration::from_millis(1), Duration::from_millis(1), 1, Duration::from_millis(1)).is_err());
    }

    #[test]
    fn zero_pulse_duration_with_nonzero_pulse_count_rejected() {
        assert!(OverlayConfig::new(0.0, 10.0, 3.0, Duration::from_millis(1), Duration::ZERO, 2, Duration::from_millis(1)).is_err());
    }

    #[test]
    fn zero_pulse_count_with_zero_pulse_duration_is_allowed() {
        assert!(OverlayConfig::new(0.0, 10.0, 3.0, Duration::from_millis(1), Duration::ZERO, 0, Duration::from_millis(1)).is_ok());
    }

    #[test]
    fn zero_fade_duration_rejected() {
        assert!(OverlayConfig::new(0.0, 10.0, 3.0, Duration::from_millis(1), Duration::from_millis(1), 1, Duration::ZERO).is_err());
    }

    #[test]
    fn max_lifetime_is_deterministic_and_bounded() {
        let config = OverlayConfig::new(0.0, 10.0, 3.0, Duration::from_millis(100), Duration::from_millis(50), 2, Duration::from_millis(30)).unwrap();
        assert_eq!(config.max_lifetime().unwrap(), Duration::from_millis(100 + 50 * 2 + 30));
    }

    // ---- generation allocation ----

    #[test]
    fn generation_allocation_is_monotonic() {
        let counter = AtomicU64::new(0);
        assert_eq!(allocate_generation(&counter).unwrap(), 1);
        assert_eq!(allocate_generation(&counter).unwrap(), 2);
        assert_eq!(allocate_generation(&counter).unwrap(), 3);
    }

    #[test]
    fn generation_overflow_is_handled() {
        let counter = AtomicU64::new(u64::MAX);
        assert!(matches!(allocate_generation(&counter), Err(OverlayError::GenerationOverflow)));
    }

    // ---- basic show/hide ----

    #[tokio::test]
    async fn first_show_calls_native_backend_exactly_once() {
        let backend = FakeBackend::new();
        let manager = OverlayManager::new(backend.clone(), fast_config());
        let generation = manager.show(request("s1", 1, 1)).await.unwrap();
        assert_eq!(generation, 1);
        assert_eq!(backend.show_count(), 1);
        assert!(manager.is_showing().await);
    }

    #[tokio::test]
    async fn hide_all_hides_and_clears_state() {
        let backend = FakeBackend::new();
        let manager = OverlayManager::new(backend.clone(), fast_config());
        manager.show(request("s1", 1, 1)).await.unwrap();
        let hidden_something = manager.hide_all().await;
        assert!(hidden_something);
        assert_eq!(backend.hide_count(), 1);
        assert!(!manager.is_showing().await);
    }

    #[tokio::test]
    async fn hide_all_is_a_safe_no_op_when_nothing_is_showing() {
        let backend = FakeBackend::new();
        let manager = OverlayManager::new(backend.clone(), fast_config());
        assert!(!manager.hide_all().await);
        assert_eq!(backend.hide_count(), 0);
    }

    #[tokio::test]
    async fn prepare_for_observation_hides_and_reports_the_stable_state_id() {
        let backend = FakeBackend::new();
        let manager = OverlayManager::new(backend.clone(), fast_config());
        manager.show(request_with_stable_state("s1", 1, 1, 777)).await.unwrap();
        let excluded = manager.prepare_for_observation().await;
        assert_eq!(excluded, Some(777));
        assert_eq!(backend.hide_count(), 1);
        assert!(!manager.is_showing().await);
    }

    #[tokio::test]
    async fn prepare_for_observation_is_a_safe_no_op_when_nothing_is_showing() {
        let backend = FakeBackend::new();
        let manager = OverlayManager::new(backend.clone(), fast_config());
        assert_eq!(manager.prepare_for_observation().await, None);
        assert_eq!(backend.hide_count(), 0);
    }

    #[tokio::test]
    async fn same_target_repeated_request_creates_a_new_lifecycle() {
        let backend = FakeBackend::new();
        let manager = OverlayManager::new(backend.clone(), fast_config());
        let g1 = manager.show(request("s1", 1, 1)).await.unwrap();
        let g2 = manager.show(request("s1", 2, 1)).await.unwrap(); // identical geometry, new observation
        assert_ne!(g1, g2, "a repeated explicit request must always get a new highlight generation");
        assert_eq!(backend.show_count(), 2);
    }

    #[tokio::test]
    async fn auto_hide_fires_after_max_lifetime() {
        let backend = FakeBackend::new();
        let manager = OverlayManager::new(backend.clone(), fast_config());
        manager.show(request("s1", 1, 1)).await.unwrap();
        wait_until(|| backend.hide_count() == 1).await;
        assert!(!manager.is_showing().await);
    }

    // ---- latest-highlight-wins / stale-timer race ----

    #[tokio::test]
    async fn newer_highlight_supersedes_older_and_old_timer_cannot_hide_it() {
        let backend = FakeBackend::new();
        let manager = Arc::new(OverlayManager::new(backend.clone(), fast_config()));
        let g1 = manager.show(request("s1", 1, 1)).await.unwrap();
        // Immediately show a second highlight before A's own auto-hide would fire.
        let g2 = manager.show(request("s1", 2, 1)).await.unwrap();
        assert_ne!(g1, g2);
        assert_eq!(manager.current_generation().await, Some(g2));

        // Wait past A's original lifetime — if A's stale timer could hide B, is_showing() would
        // now be false.
        tokio::time::sleep(fast_config().max_lifetime().unwrap() + Duration::from_millis(20)).await;
        // B's own timer should have fired by now too (same config) — but only ONE hide call ever
        // happened, for B, never a spurious extra hide for the already-superseded A.
        assert_eq!(backend.hide_count(), 1, "A's aborted lifecycle task must never issue its own hide call");
        assert_eq!(backend.ops(), vec![Op::Show(g1), Op::Show(g2), Op::Hide(g2)]);
    }

    // ---- session cancellation ----

    #[tokio::test]
    async fn cancel_session_hides_only_the_owning_session() {
        let backend = FakeBackend::new();
        let manager = OverlayManager::new(backend.clone(), fast_config());
        manager.show(request("session-A", 1, 1)).await.unwrap();
        manager.cancel_session("session-B").await;
        assert!(manager.is_showing().await, "cancelling an unrelated session must not touch A's highlight");
        manager.cancel_session("session-A").await;
        assert!(!manager.is_showing().await);
    }

    #[tokio::test]
    async fn late_cancel_of_old_session_cannot_hide_a_newer_sessions_highlight() {
        let backend = FakeBackend::new();
        let manager = OverlayManager::new(backend.clone(), fast_config());
        manager.show(request("session-A", 1, 1)).await.unwrap();
        // Session B's highlight supersedes A's (a new explicit request).
        manager.show(request("session-B", 2, 1)).await.unwrap();
        // A late cancellation for A (e.g. a delayed stop_guidance) must not hide B.
        manager.cancel_session("session-A").await;
        assert!(manager.is_showing().await, "session-B's highlight must remain visible");
        assert_eq!(backend.hide_count(), 0);
    }

    // ---- source-generation cancellation ----

    #[tokio::test]
    async fn stale_source_generation_is_hidden() {
        let backend = FakeBackend::new();
        let manager = OverlayManager::new(backend.clone(), fast_config());
        manager.show(request("s1", 1, 7)).await.unwrap();
        manager.cancel_stale_source_generation(8).await; // current generation moved to 8, highlight was for 7
        assert!(!manager.is_showing().await);
    }

    #[tokio::test]
    async fn matching_source_generation_is_not_hidden() {
        let backend = FakeBackend::new();
        let manager = OverlayManager::new(backend.clone(), fast_config());
        manager.show(request("s1", 1, 7)).await.unwrap();
        manager.cancel_stale_source_generation(7).await;
        assert!(manager.is_showing().await);
    }

    // ---- native show failure ----

    #[tokio::test]
    async fn native_show_failure_is_not_retried_and_leaves_no_active_state() {
        let backend = FakeBackend::new();
        backend.fail_next_show();
        let manager = OverlayManager::new(backend.clone(), fast_config());
        let result = manager.show(request("s1", 1, 1)).await;
        assert!(matches!(result, Err(OverlayError::Native(NativeOverlayError::WindowCreationFailed))));
        assert_eq!(backend.show_count(), 1, "no retry on native show failure");
        assert!(!manager.is_showing().await);
    }

    // ---- new highlight arriving while an old native show is still blocked ----

    #[tokio::test]
    async fn new_highlight_during_old_blocked_show_wins_deterministically() {
        let backend = FakeBackend::new();
        let manager = Arc::new(OverlayManager::new(backend.clone(), fast_config()));

        let barrier = Arc::new(Barrier::new(2));
        backend.block_next_show(barrier.clone());

        let m1 = manager.clone();
        let handle_a = tokio::spawn(async move { m1.show(request("s1", 1, 1)).await });

        // Wait until A's native show has genuinely started (and is blocked in the barrier).
        wait_until(|| backend.show_count() >= 1).await;

        // B starts and completes fully before A is released.
        let g_b = manager.show(request("s1", 2, 1)).await.unwrap();
        assert_eq!(manager.current_generation().await, Some(g_b));

        // Release A now.
        barrier.wait().await;
        let result_a = handle_a.await.unwrap();
        // A's own native show still "succeeds" from the backend's point of view (the fake always
        // returns Ok once released), but the manager's post-show generation check must have
        // already found A superseded and must not have let A become/stay current.
        assert!(result_a.is_ok(), "the native call itself is not expected to fail here");
        assert_eq!(manager.current_generation().await, Some(g_b), "A must never become current again after being superseded");
    }
}
