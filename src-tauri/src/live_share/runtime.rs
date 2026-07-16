//! The single, real, Tauri-managed composition of every Live Share subsystem — constructed
//! exactly once (see `commands::live_share::LiveShareState`). Deliberately still contains no
//! `AppHandle`/`Emitter`/Tauri `State` anywhere in this file; those belong only in
//! `commands::live_share`, the thin adapter layer above this.
use crate::capture::CaptureManager;
use crate::guidance::GuidanceRegistry;
use crate::screen_state::ScreenStateDetector;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

use super::capture_source::{CaptureSourceCoordinator, SourceTrackingStatus};
use super::orchestrator::{LiveShareOrchestrator, LiveShareOrchestratorConfig};

/// How long the lazy capability check (`GET /api/tags`) is allowed to take before giving up —
/// this is metadata-listing, not inference, so it should be fast; bounded anyway so an
/// unresponsive-but-not-refused Ollama can never make `request_visual_guidance` hang
/// indefinitely just to *check* availability.
const CAPABILITY_CHECK_TIMEOUT: Duration = Duration::from_secs(3);

/// Owns whether a real, on-demand visual-guidance orchestrator is available, and — if so — the
/// single shared instance of it.
///
/// Two constructions exist:
/// - [`VisualGuidanceCapability::pre_resolved`] — the orchestrator (or its absence) is already
///   decided; `resolve`/`peek` are free, synchronous-in-effect lookups. This is what every Phase
///   6/7 test already used (as a bare `Option<Arc<LiveShareOrchestrator>>`) and continues to use.
/// - [`VisualGuidanceCapability::lazy_ollama`] — the real production path (Phase 7.5): no
///   orchestrator is built at construction time. The very first successful [`resolve`] call
///   queries local Ollama capability (`ollama::find_vision_capable_model`) and, only if a
///   vision-capable model is genuinely installed, builds **one** [`LiveShareOrchestrator`] and
///   caches it forever after — so "Ollama unavailable at Luna startup, started later" (Phase 7.5
///   report §11/§20) resolves itself on the next explicit visual request, without polling and
///   without ever reconstructing the orchestrator (which would break Phase 6's observation-ID
///   continuity and single-flight vision semantics).
///
/// [`resolve`]: VisualGuidanceCapability::resolve
pub struct VisualGuidanceCapability {
    inner: CapabilityInner,
}

enum CapabilityInner {
    PreResolved(Option<Arc<LiveShareOrchestrator>>),
    /// Phase 8C.6 test-only seam: two independently pre-resolved orchestrators, one returned by
    /// `resolve()` (Local), one by `resolve_enhanced()` (Enhanced, ignoring the `api_key` argument
    /// entirely — fixed-orchestrator tests don't need real key-based caching). `PreResolved`
    /// alone cannot express "Local and Enhanced are two genuinely distinct orchestrators" since it
    /// returns the same single fixed instance for both — which makes it impossible for a test to
    /// prove that switching `VisionRouting` actually reaches a *different* provider (e.g. a
    /// distinct fake vision provider standing in for Ollama vs. one standing in for OpenAI).
    #[cfg(test)]
    DualPreResolved { local: Option<Arc<LiveShareOrchestrator>>, enhanced: Option<Arc<LiveShareOrchestrator>> },
    Lazy(LazyCapability),
}

struct LazyCapability {
    ollama_client: reqwest::Client,
    guidance_registry: Arc<GuidanceRegistry>,
    screen_state: Arc<ScreenStateDetector>,
    /// Serializes concurrent first-time resolutions — held only across the (cheap) capability
    /// check and orchestrator construction, never across a vision inference call (that lock
    /// belongs entirely to `LiveShareOrchestrator`'s own `active` mutex, untouched by this type).
    resolution_lock: AsyncMutex<()>,
    /// Never held across `.await` — read/written only briefly, mirroring
    /// `CaptureSourceCoordinator::current_identity`'s exact discipline.
    cached: StdMutex<Option<Arc<LiveShareOrchestrator>>>,
    /// Phase 8C.2: a second, entirely independent lazy-cache slot for Enhanced (OpenAI-backed)
    /// routing — deliberately never shares `resolution_lock`/`cached` with the Local path, so
    /// switching between Local and Enhanced can never race against or invalidate the other mode's
    /// cache. Keyed by the exact API key string used to build it: a changed key (the user edited
    /// their stored key) naturally misses this cache and rebuilds, rather than silently going on
    /// using a stale/revoked key forever.
    enhanced_resolution_lock: AsyncMutex<()>,
    cached_enhanced: StdMutex<Option<(String, Arc<LiveShareOrchestrator>)>>,
}

impl VisualGuidanceCapability {
    pub fn pre_resolved(orchestrator: Option<Arc<LiveShareOrchestrator>>) -> Self {
        Self { inner: CapabilityInner::PreResolved(orchestrator) }
    }

    /// Phase 8C.6 test-only seam — see `CapabilityInner::DualPreResolved`'s docs.
    #[cfg(test)]
    pub fn dual_pre_resolved(local: Option<Arc<LiveShareOrchestrator>>, enhanced: Option<Arc<LiveShareOrchestrator>>) -> Self {
        Self { inner: CapabilityInner::DualPreResolved { local, enhanced } }
    }

    /// The real production constructor. `ollama_client` is reused from the app's existing shared
    /// `OllamaClientState` (see `lib.rs`) — no second HTTP client is created for vision.
    /// `guidance_registry`/`screen_state` must be the exact same instances
    /// `AppLiveShareRuntime` itself owns — see `resolve`'s doc comment on why.
    pub fn lazy_ollama(ollama_client: reqwest::Client, guidance_registry: Arc<GuidanceRegistry>, screen_state: Arc<ScreenStateDetector>) -> Self {
        Self {
            inner: CapabilityInner::Lazy(LazyCapability {
                ollama_client,
                guidance_registry,
                screen_state,
                resolution_lock: AsyncMutex::new(()),
                cached: StdMutex::new(None),
                enhanced_resolution_lock: AsyncMutex::new(()),
                cached_enhanced: StdMutex::new(None),
            }),
        }
    }

    /// Resolves the shared orchestrator, checking local vision capability on first call for the
    /// `lazy_ollama` construction (cheap: one `/api/tags` request, never inference). Returns
    /// `None` truthfully if no local vision-capable model is currently available — never
    /// fabricates capability.
    pub async fn resolve(&self) -> Option<Arc<LiveShareOrchestrator>> {
        match &self.inner {
            CapabilityInner::PreResolved(o) => o.clone(),
            #[cfg(test)]
            CapabilityInner::DualPreResolved { local, .. } => local.clone(),
            CapabilityInner::Lazy(lazy) => lazy.resolve().await,
        }
    }

    /// Returns every orchestrator **already resolved** — never triggers a capability check or any
    /// network call. Used by `commands::guidance::stop_guidance`'s `cancel_session` call: if no
    /// observation could possibly be in flight (because capability was never resolved), there is
    /// nothing to cancel, and stopping a guidance session must never itself become an Ollama/
    /// OpenAI round trip.
    ///
    /// Phase 8C.6 fix: previously returned only the Local slot (`Option<Arc<LiveShareOrchestrator>>`),
    /// so a session-stop could never cancel an in-flight *Enhanced* observation — Local and
    /// Enhanced are independently cached orchestrator instances (see `LazyCapability`'s docs), and
    /// a caller peeking for "the" orchestrator to cancel has no way to know in advance which one
    /// (if either) actually has something active. Returns every cached instance that exists (0-2
    /// for the `Lazy` construction, 0-1 for `PreResolved`) so a caller can cancel all of them —
    /// `LiveShareOrchestrator::cancel_session` is already a safe no-op for an orchestrator with no
    /// active observation for that session, so calling it on an unrelated/idle orchestrator too is
    /// harmless.
    pub fn peek(&self) -> Vec<Arc<LiveShareOrchestrator>> {
        match &self.inner {
            CapabilityInner::PreResolved(o) => o.iter().cloned().collect(),
            #[cfg(test)]
            CapabilityInner::DualPreResolved { local, enhanced } => local.iter().chain(enhanced.iter()).cloned().collect(),
            CapabilityInner::Lazy(lazy) => {
                let mut result = Vec::new();
                if let Some(o) = lazy.cached.lock().unwrap().clone() {
                    result.push(o);
                }
                if let Some((_, o)) = lazy.cached_enhanced.lock().unwrap().clone() {
                    result.push(o);
                }
                result
            }
        }
    }

    /// Phase 8C.2: resolves (building and caching on first use, or whenever `api_key` differs
    /// from whatever was last cached) the Enhanced, OpenAI-backed orchestrator. Unlike `resolve`,
    /// this performs no capability probe — Enhanced routing is an explicit user choice (Phase
    /// 8C.2's "explicit, no automatic fallback" decision), so a bad/revoked key is never silently
    /// treated as "unavailable" here; it surfaces as an ordinary `VisionError::Provider` failure
    /// on the actual request, exactly like any other real provider failure. For the
    /// `PreResolved` test construction, returns the same fixed orchestrator `resolve()` would
    /// (mode is a routing concern the orchestrator itself is oblivious to; tests using
    /// `pre_resolved` don't distinguish Local/Enhanced).
    pub async fn resolve_enhanced(&self, api_key: &str) -> Option<Arc<LiveShareOrchestrator>> {
        match &self.inner {
            CapabilityInner::PreResolved(o) => o.clone(),
            #[cfg(test)]
            CapabilityInner::DualPreResolved { enhanced, .. } => enhanced.clone(),
            CapabilityInner::Lazy(lazy) => Some(lazy.resolve_enhanced(api_key).await),
        }
    }
}

impl LazyCapability {
    async fn resolve(&self) -> Option<Arc<LiveShareOrchestrator>> {
        if let Some(o) = self.cached.lock().unwrap().clone() {
            return Some(o);
        }

        let _guard = self.resolution_lock.lock().await;
        // Re-check: another concurrent caller may have finished resolving while this one
        // waited for the lock.
        if let Some(o) = self.cached.lock().unwrap().clone() {
            return Some(o);
        }

        let model = tokio::time::timeout(CAPABILITY_CHECK_TIMEOUT, crate::ollama::find_vision_capable_model(&self.ollama_client)).await.ok().flatten()?;
        eprintln!("vision capability resolved model_installed=true");

        let transport = Arc::new(crate::vision::ReqwestOllamaVisionTransport::new(self.ollama_client.clone()));
        let provider = Arc::new(crate::vision::OllamaVisionProvider::new(transport, model));
        let vision_pipeline = Arc::new(crate::vision::VisionPipeline::new(provider, crate::vision::VisionImageConfig::default()));
        let ax_provider: Arc<dyn super::AxSnapshotProvider> = Arc::new(super::NativeAxSnapshotProvider::new());

        let orchestrator = Arc::new(LiveShareOrchestrator::new(
            LiveShareOrchestratorConfig::default(),
            self.guidance_registry.clone(),
            // Critical (Phase 7.5 report §26): the exact same `ScreenStateDetector` instance the
            // cheap path drives — never a second one — so the orchestrator observes genuinely
            // live stable-screen evidence, not a detector nothing ever feeds.
            self.screen_state.clone(),
            vision_pipeline,
            ax_provider,
            crate::target_resolver::TargetResolver::new(Default::default()),
        ));

        *self.cached.lock().unwrap() = Some(orchestrator.clone());
        eprintln!("visual guidance orchestrator constructed");
        Some(orchestrator)
    }

    /// Phase 8C.2: independent Enhanced-mode resolution — never touches `resolution_lock`/
    /// `cached` (the Local-mode slots), so Local and Enhanced can never race against or evict
    /// each other's cache. Reuses the same underlying `reqwest::Client` (`ollama_client`, a
    /// generic HTTP client despite its name — no separate client is constructed per provider).
    async fn resolve_enhanced(&self, api_key: &str) -> Arc<LiveShareOrchestrator> {
        if let Some((cached_key, o)) = self.cached_enhanced.lock().unwrap().clone() {
            if cached_key == api_key {
                return o;
            }
        }

        let _guard = self.enhanced_resolution_lock.lock().await;
        if let Some((cached_key, o)) = self.cached_enhanced.lock().unwrap().clone() {
            if cached_key == api_key {
                return o;
            }
        }

        let transport = Arc::new(crate::vision::ReqwestOpenAIVisionTransport::new(self.ollama_client.clone()));
        let provider = Arc::new(crate::vision::OpenAIVisionProvider::new(transport, api_key.to_string(), crate::vision::OPENAI_DEFAULT_MODEL.to_string()));
        let vision_pipeline = Arc::new(crate::vision::VisionPipeline::new(provider, crate::vision::VisionImageConfig::default()));
        let ax_provider: Arc<dyn super::AxSnapshotProvider> = Arc::new(super::NativeAxSnapshotProvider::new());

        let orchestrator = Arc::new(LiveShareOrchestrator::new(
            LiveShareOrchestratorConfig::default(),
            self.guidance_registry.clone(),
            self.screen_state.clone(),
            vision_pipeline,
            ax_provider,
            crate::target_resolver::TargetResolver::new(Default::default()),
        ));

        *self.cached_enhanced.lock().unwrap() = Some((api_key.to_string(), orchestrator.clone()));
        eprintln!("enhanced (OpenAI) visual guidance orchestrator constructed");
        orchestrator
    }
}

/// Composes the always-on, cheap observation chain (capture → screen-state, driven by frontmost-
/// app tracking) with the strictly on-demand, expensive visual-guidance path.
pub struct AppLiveShareRuntime {
    capture: Arc<CaptureManager>,
    screen_state: Arc<ScreenStateDetector>,
    source_coordinator: Arc<CaptureSourceCoordinator>,
    guidance_registry: Arc<GuidanceRegistry>,
    visual_guidance: VisualGuidanceCapability,
    /// Phase 8C.6: a provider-agnostic "latest visual-guidance request wins" guard that sits
    /// *above* `VisualGuidanceCapability`'s independently-cached Local/Enhanced orchestrators.
    /// Each `LiveShareOrchestrator` only tracks supersession *within itself* (its own
    /// `next_observation_id`/`active` fields) — two different cached orchestrator instances (one
    /// per provider) have no way to know about each other. Without this, a stale Enhanced
    /// observation that happens to still be in flight when the user switches to Local and fires a
    /// newer request could complete afterwards and be published/shown as if it were current
    /// (Phase 8C.6 audit finding). This is the cross-provider analogue of
    /// `LiveShareOrchestrator::active`/`next_observation_id`, deliberately kept here rather than
    /// inside `LiveShareOrchestrator` itself, which must remain provider-routing-agnostic.
    next_visual_request_generation: AtomicU64,
    active_visual_request: AsyncMutex<Option<u64>>,
}

impl AppLiveShareRuntime {
    pub fn new(
        capture: Arc<CaptureManager>,
        screen_state: Arc<ScreenStateDetector>,
        source_coordinator: Arc<CaptureSourceCoordinator>,
        guidance_registry: Arc<GuidanceRegistry>,
        visual_guidance: VisualGuidanceCapability,
    ) -> Self {
        Self {
            capture,
            screen_state,
            source_coordinator,
            guidance_registry,
            visual_guidance,
            next_visual_request_generation: AtomicU64::new(0),
            active_visual_request: AsyncMutex::new(None),
        }
    }

    /// Phase 8C.6: allocates and installs a new cross-provider request generation, unconditionally
    /// superseding whatever previous visual-guidance request — on *any* orchestrator/provider —
    /// was previously marked current. Must be called once per request, after routing/orchestrator
    /// resolution but before the (possibly slow) `observe()` call, mirroring where
    /// `LiveShareOrchestrator::begin_observation` sits relative to its own slow work.
    pub async fn begin_visual_request(&self) -> u64 {
        let generation = self.next_visual_request_generation.fetch_add(1, Ordering::SeqCst) + 1;
        *self.active_visual_request.lock().await = Some(generation);
        generation
    }

    /// Returns whether `generation` was still the current (newest) cross-provider visual-guidance
    /// request at the moment this was called, and clears the marker only if it matches — mirroring
    /// `LiveShareOrchestrator::end_observation`'s "only clear if still current" discipline, so a
    /// late, already-superseded completion can never wipe out a newer request's marker.
    pub async fn end_visual_request(&self, generation: u64) -> bool {
        let mut guard = self.active_visual_request.lock().await;
        if *guard == Some(generation) {
            guard.take();
            true
        } else {
            false
        }
    }

    /// Starts the cheap, continuous frontmost-app tracking → capture-source resolution →
    /// capture → screen-state chain. Never touches vision, AX-for-targets, or resolution — see
    /// the module docs and the Phase 7 report §43 for the accompanying zero-call-count proof.
    pub async fn start(&self) {
        self.source_coordinator.start().await;
        eprintln!("live share runtime started");
    }

    /// Stops the cheap chain. Does not touch `visual_guidance` — session-scoped cancellation
    /// belongs to `commands::guidance`'s `stop_guidance` integration (Phase 7 report §30), not to
    /// a blanket runtime-wide stop.
    pub async fn stop(&self) {
        self.source_coordinator.stop().await;
        eprintln!("live share runtime stopped");
    }

    pub fn status(&self) -> SourceTrackingStatus {
        self.source_coordinator.status()
    }

    pub fn current_generation(&self) -> u64 {
        self.source_coordinator.current_generation()
    }

    /// Event-driven subscription to source-generation changes (Phase 8B) — see
    /// `CaptureSourceCoordinator::subscribe_generation`. The adapter layer uses this to hide a
    /// stale overlay highlight the moment the capture source actually changes, not only at the
    /// next explicit visual-guidance request.
    pub fn subscribe_generation(&self) -> tokio::sync::watch::Receiver<u64> {
        self.source_coordinator.subscribe_generation()
    }

    /// Phase 9F.S3: event-driven subscription to capture-source recovery episodes — see
    /// `CaptureSourceCoordinator::subscribe_recovery_events`. The adapter layer uses this to
    /// invalidate a stale target overlay once when recovery begins, and to surface exactly one
    /// terminal-loss signal to the user if recovery is ultimately exhausted.
    pub fn subscribe_recovery_events(&self) -> tokio::sync::watch::Receiver<Option<super::capture_source::SourceRecoveryEvent>> {
        self.source_coordinator.subscribe_recovery_events()
    }

    /// One on-demand source revalidation — see `CaptureSourceCoordinator::revalidate_now`.
    pub async fn revalidate_source(&self) -> u64 {
        self.source_coordinator.revalidate_now().await
    }

    /// Live Share 2.0: pins the capture chain to a picker-selected source — see
    /// `CaptureSourceCoordinator::pin_source`.
    pub async fn pin_source(&self, resolved: super::ResolvedCaptureSource) -> u64 {
        self.source_coordinator.pin_source(resolved).await
    }

    /// Ends pinned-source mode — see `CaptureSourceCoordinator::release_pin`.
    pub async fn release_pin(&self) {
        self.source_coordinator.release_pin().await
    }

    /// The exact live `ScreenStateDetector` the cheap observation chain feeds — a cloned `Arc`,
    /// never a second detector. The Live Share 2.0 voice session needs the concrete type (not
    /// just a `watch::Receiver`, which `subscribe_stable_state` already offers) so it can also
    /// call `latest_stable_state()` on demand when building screen context for OpenAI. Named
    /// distinctly from the private `#[cfg(test)]` `screen_state(&self)` helper below.
    pub fn screen_state_detector(&self) -> Arc<crate::screen_state::ScreenStateDetector> {
        self.screen_state.clone()
    }

    pub fn guidance_registry(&self) -> Arc<GuidanceRegistry> {
        self.guidance_registry.clone()
    }

    /// Phase 9B: a cloned subscription to the exact same `ScreenStateDetector` the cheap
    /// observation chain itself feeds — never a second detector, never a polled snapshot. See
    /// `screen_state::ScreenStateDetector::subscribe`'s own docs for what a fresh subscriber
    /// observes.
    pub fn subscribe_stable_state(&self) -> tokio::sync::watch::Receiver<Option<Arc<crate::screen_state::StableScreenState>>> {
        self.screen_state.subscribe()
    }

    /// Resolves (and, for the lazy/production construction, may cheaply check local vision
    /// capability for) the shared visual-guidance orchestrator. The only caller of this in
    /// production is `commands::live_share::request_visual_guidance` — see `VisualGuidanceCapability::resolve`.
    pub async fn resolve_visual_guidance(&self) -> Option<Arc<LiveShareOrchestrator>> {
        self.visual_guidance.resolve().await
    }

    /// Phase 8C.2: the Enhanced-routing counterpart — see `VisualGuidanceCapability::resolve_enhanced`.
    pub async fn resolve_visual_guidance_enhanced(&self, api_key: &str) -> Option<Arc<LiveShareOrchestrator>> {
        self.visual_guidance.resolve_enhanced(api_key).await
    }

    /// Non-triggering lookup — see `VisualGuidanceCapability::peek`. Returns every already-cached
    /// orchestrator (Local and/or Enhanced) so a caller (e.g. `stop_guidance`) can cancel whichever
    /// one, if any, actually has an in-flight observation for the stopping session.
    pub fn peek_visual_guidance(&self) -> Vec<Arc<LiveShareOrchestrator>> {
        self.visual_guidance.peek()
    }

    #[cfg(test)]
    fn capture(&self) -> &Arc<CaptureManager> {
        &self.capture
    }

    #[cfg(test)]
    fn screen_state(&self) -> &Arc<ScreenStateDetector> {
        &self.screen_state
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{CaptureBackend, CaptureConfig, CaptureError, CaptureSource, PixelFormat, RawFrame};
    use crate::live_share::capture_source::{
        CaptureSourceIdentity, CaptureSourceResolutionError, CaptureSourceResolver, NativeCaptureWindowLister, ResolvedCaptureSource,
    };
    use crate::live_share::frontmost_app::{FrontmostAppTracker, FrontmostApplication};
    use crate::screen_state::ScreenStateConfig;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Mutex as TestStdMutex;
    use tokio::sync::watch;

    struct FakeTracker {
        tx: watch::Sender<Option<FrontmostApplication>>,
        rx: watch::Receiver<Option<FrontmostApplication>>,
    }
    impl FakeTracker {
        fn new() -> Arc<Self> {
            let (tx, rx) = watch::channel(None);
            Arc::new(Self { tx, rx })
        }
    }
    impl FrontmostAppTracker for FakeTracker {
        fn subscribe(&self) -> watch::Receiver<Option<FrontmostApplication>> {
            self.rx.clone()
        }
        fn start(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async move {})
        }
        fn stop(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async move {})
        }
    }

    struct FakeResolver {
        response: TestStdMutex<Option<ResolvedCaptureSource>>,
    }
    impl CaptureSourceResolver for FakeResolver {
        fn resolve(&self, _app: &FrontmostApplication) -> Result<Option<ResolvedCaptureSource>, CaptureSourceResolutionError> {
            Ok(self.response.lock().unwrap().clone())
        }
    }

    struct FakeCaptureBackend;
    impl CaptureBackend for FakeCaptureBackend {
        fn capture(&self, _source: &CaptureSource) -> Result<RawFrame, CaptureError> {
            Ok(RawFrame { width: 2, height: 2, bytes_per_row: 8, pixel_format: PixelFormat::Rgba8, data: vec![0u8; 16] })
        }
    }

    fn make_runtime() -> (Arc<AppLiveShareRuntime>, Arc<FakeTracker>) {
        let tracker = FakeTracker::new();
        let resolver = Arc::new(FakeResolver {
            response: TestStdMutex::new(Some(ResolvedCaptureSource {
                identity: CaptureSourceIdentity::Window { process_id: 1, window_id: 1 },
                source: CaptureSource::Window { window_id: 1, pid: 1, title: "t".into() },
            })),
        });
        let capture = Arc::new(CaptureManager::new(Arc::new(FakeCaptureBackend)));
        let screen_state = Arc::new(ScreenStateDetector::new());
        let coordinator = Arc::new(CaptureSourceCoordinator::new(
            tracker.clone(),
            resolver,
            capture.clone(),
            screen_state.clone(),
            CaptureConfig::new(Duration::from_millis(100)).unwrap(),
            ScreenStateConfig::new(4, 4, 0.05, 0.02, Duration::from_millis(10)).unwrap(),
            Arc::new(NativeCaptureWindowLister),
        ));
        let registry = Arc::new(GuidanceRegistry::new());
        let runtime = Arc::new(AppLiveShareRuntime::new(capture, screen_state, coordinator, registry, VisualGuidanceCapability::pre_resolved(None)));
        (runtime, tracker)
    }

    #[tokio::test]
    async fn visual_guidance_is_none_when_no_provider_configured() {
        let (runtime, _tracker) = make_runtime();
        assert!(runtime.resolve_visual_guidance().await.is_none());
        assert!(runtime.peek_visual_guidance().is_empty());
    }

    #[tokio::test]
    async fn start_drives_the_real_capture_and_screen_state_chain() {
        let (runtime, tracker) = make_runtime();
        runtime.start().await;
        tracker.tx.send(Some(FrontmostApplication { process_id: 1, bundle_identifier: None, localized_name: None })).unwrap();

        for _ in 0..300 {
            if runtime.status() == SourceTrackingStatus::Observing {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(runtime.status(), SourceTrackingStatus::Observing);
        assert!(runtime.capture().is_active().await);
        assert!(runtime.screen_state().is_active().await);

        runtime.stop().await;
        assert!(!runtime.capture().is_active().await);
        assert!(!runtime.screen_state().is_active().await);
        assert_eq!(runtime.status(), SourceTrackingStatus::WaitingForSource);
    }

    // ---- VisualGuidanceCapability::lazy_ollama, using the real local Ollama instance if any ----

    #[tokio::test]
    async fn peek_never_triggers_resolution_even_when_a_lazy_capability_is_configured() {
        let registry = Arc::new(GuidanceRegistry::new());
        let screen_state = Arc::new(ScreenStateDetector::new());
        let capability = VisualGuidanceCapability::lazy_ollama(reqwest::Client::new(), registry, screen_state);
        // peek() must be instant and must never itself resolve — proven by it returning empty
        // synchronously-in-effect regardless of whether Ollama/a vision model happens to be
        // available in this environment.
        assert!(capability.peek().is_empty());
    }

    /// Phase 8C.6 regression: `peek()` previously only ever inspected the Local cache slot, so a
    /// session-stop cancellation could never reach an in-flight *Enhanced* observation. Proves
    /// `peek()` surfaces both once both have been resolved.
    #[tokio::test]
    async fn peek_returns_both_local_and_enhanced_once_both_have_been_resolved() {
        let registry = Arc::new(GuidanceRegistry::new());
        let screen_state = Arc::new(ScreenStateDetector::new());
        let capability = VisualGuidanceCapability::lazy_ollama(reqwest::Client::new(), registry, screen_state);

        let enhanced = capability.resolve_enhanced("sk-fake-key").await.unwrap();
        let peeked_after_enhanced_only = capability.peek();
        assert_eq!(peeked_after_enhanced_only.len(), 1, "only Enhanced has been resolved so far");
        assert!(Arc::ptr_eq(&peeked_after_enhanced_only[0], &enhanced));

        // Local may or may not resolve depending on whether this environment has a real
        // vision-capable Ollama model installed — this test only asserts on peek()'s own
        // aggregation behavior, not on Local's own success/failure.
        if let Some(local) = capability.resolve().await {
            let peeked_after_both = capability.peek();
            assert_eq!(peeked_after_both.len(), 2, "both Local and Enhanced have now been resolved");
            assert!(peeked_after_both.iter().any(|o| Arc::ptr_eq(o, &local)));
            assert!(peeked_after_both.iter().any(|o| Arc::ptr_eq(o, &enhanced)));
        }
    }

    #[tokio::test]
    async fn lazy_resolve_caches_the_same_orchestrator_instance_across_calls() {
        let registry = Arc::new(GuidanceRegistry::new());
        let screen_state = Arc::new(ScreenStateDetector::new());
        let capability = VisualGuidanceCapability::lazy_ollama(reqwest::Client::new(), registry, screen_state);

        let first = capability.resolve().await;
        let second = capability.resolve().await;
        // Either both None (no local vision model in this environment) or both Some and the
        // exact same Arc — never two different orchestrator instances.
        assert_eq!(first.is_some(), second.is_some(), "resolve() must be stable across calls (capability cannot flap within one test)");
        if let (Some(a), Some(b)) = (first, second) {
            assert!(Arc::ptr_eq(&a, &b), "resolve() must cache and return the same orchestrator instance, never reconstruct");
        }
    }

    // ---- Phase 8C.2: VisualGuidanceCapability::resolve_enhanced ----

    #[tokio::test]
    async fn resolve_enhanced_caches_the_same_orchestrator_for_the_same_key() {
        let registry = Arc::new(GuidanceRegistry::new());
        let screen_state = Arc::new(ScreenStateDetector::new());
        let capability = VisualGuidanceCapability::lazy_ollama(reqwest::Client::new(), registry, screen_state);

        // Unlike resolve() (Local), resolve_enhanced() never performs a capability probe, so it
        // is deterministically Some every time — no network access, no dependency on whether a
        // real OpenAI key is actually valid.
        let first = capability.resolve_enhanced("sk-fake-key").await.unwrap();
        let second = capability.resolve_enhanced("sk-fake-key").await.unwrap();
        assert!(Arc::ptr_eq(&first, &second), "resolve_enhanced() must cache and return the same orchestrator for an unchanged key");
    }

    #[tokio::test]
    async fn resolve_enhanced_rebuilds_when_the_api_key_changes() {
        let registry = Arc::new(GuidanceRegistry::new());
        let screen_state = Arc::new(ScreenStateDetector::new());
        let capability = VisualGuidanceCapability::lazy_ollama(reqwest::Client::new(), registry, screen_state);

        let first = capability.resolve_enhanced("sk-key-one").await.unwrap();
        let second = capability.resolve_enhanced("sk-key-two").await.unwrap();
        assert!(!Arc::ptr_eq(&first, &second), "a changed API key must never keep using the orchestrator built for the old key");

        // Switching back to the first key rebuilds again (the old-key cache slot was overwritten
        // by key-two's resolution) rather than somehow reviving key-one's original instance —
        // this is expected/acceptable: correctness (never using a stale/wrong key) matters more
        // here than caching every previously-seen key indefinitely.
        let third = capability.resolve_enhanced("sk-key-one").await.unwrap();
        assert!(!Arc::ptr_eq(&second, &third));
    }

    #[tokio::test]
    async fn resolve_and_resolve_enhanced_never_share_or_evict_each_others_cache() {
        let registry = Arc::new(GuidanceRegistry::new());
        let screen_state = Arc::new(ScreenStateDetector::new());
        let capability = VisualGuidanceCapability::lazy_ollama(reqwest::Client::new(), registry, screen_state);

        let enhanced = capability.resolve_enhanced("sk-fake-key").await.unwrap();
        // Local resolution is independent — its own (possibly None, depending on whether a real
        // vision-capable Ollama model happens to be installed) result must never be affected by
        // Enhanced having already been resolved, and must never alias the Enhanced instance.
        let local = capability.resolve().await;
        if let Some(local) = local {
            assert!(!Arc::ptr_eq(&local, &enhanced), "Local and Enhanced must never resolve to the same orchestrator instance");
        }
        // Enhanced's own cache must be unaffected by the Local resolution attempt.
        let enhanced_again = capability.resolve_enhanced("sk-fake-key").await.unwrap();
        assert!(Arc::ptr_eq(&enhanced, &enhanced_again));
    }
}
