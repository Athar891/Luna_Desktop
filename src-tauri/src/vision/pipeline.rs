use super::image::{prepare_image, VisionImageConfig};
use super::provider::{VisionAnalysis, VisionProvider, VisionProviderRequest};
use super::VisionError;
use crate::screen_state::StableScreenState;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;

/// The high-level, pipeline-owned request context for one analysis — distinct from
/// `VisionProviderRequest` (provider.rs), which is the smaller, provider-facing subset built
/// from this after image preparation. Not constructed by callers: `VisionPipeline::analyze`
/// builds one internally so the whole request (including the full `StableScreenState`, not just
/// its `state_id`) is available in one place for the duration of the analysis, for logging and
/// for building the provider request without re-threading the same three values separately.
struct VisionRequest {
    request_id: u64,
    stable_state: Arc<StableScreenState>,
    instruction: String,
}

/// Allocates the next request ID from `counter`, starting at 1 (0 is reserved to mean "no
/// active request" — see `VisionPipeline::active_request_id`). Uses a compare-exchange loop
/// with `checked_add` rather than a bare `fetch_add`, so an (astronomically unlikely, but not
/// dismissed) counter exhaustion produces a typed error instead of silently wrapping back to a
/// low value and reusing an already-issued request ID.
fn allocate_id(counter: &AtomicU64) -> Result<u64, VisionError> {
    let mut current = counter.load(Ordering::SeqCst);
    loop {
        let next = current.checked_add(1).ok_or_else(|| VisionError::InvalidRequest("vision request ID counter overflowed".into()))?;
        match counter.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return Ok(next),
            Err(actual) => current = actual,
        }
    }
}

/// Lifecycle-owned, single-flight vision analysis service.
///
/// **On-demand only:** `VisionPipeline` holds no reference to `capture::CaptureManager` or
/// `screen_state::ScreenStateDetector` anywhere in its fields or methods, and subscribes to
/// neither. The only way pixels are ever prepared or a provider ever called is a caller
/// explicitly invoking `analyze(stable_state, instruction)` with a `StableScreenState` it
/// already has in hand.
pub struct VisionPipeline {
    provider: Arc<dyn VisionProvider>,
    image_config: VisionImageConfig,
    next_request_id: AtomicU64,
    /// `None` means no request is currently active. Holding this lock is scoped tightly (see
    /// `analyze` below) — it is never held across image preparation or the provider call.
    active_request_id: AsyncMutex<Option<u64>>,
}

impl VisionPipeline {
    pub fn new(provider: Arc<dyn VisionProvider>, image_config: VisionImageConfig) -> Self {
        Self { provider, image_config, next_request_id: AtomicU64::new(0), active_request_id: AsyncMutex::new(None) }
    }

    pub async fn is_analyzing(&self) -> bool {
        self.active_request_id.lock().await.is_some()
    }

    /// Invalidates whatever request is currently active (if any). Does not — and cannot,
    /// generically — abort an in-flight provider call at the transport level (see the report
    /// §23); it guarantees only that request's eventual result can never be accepted as current.
    /// Idempotent: calling this when nothing is active is a safe no-op.
    pub async fn cancel(&self) {
        let mut guard = self.active_request_id.lock().await;
        if let Some(id) = guard.take() {
            eprintln!("vision analysis cancelled request_id={id}");
        }
    }

    /// Analyzes the exact frame retained by `stable_state` — never `CaptureManager::latest_frame()`,
    /// never `ScreenStateDetector::latest_stable_state()`. `stable_state` is the caller's
    /// responsibility to supply; this method never fetches one on its own.
    pub async fn analyze(&self, stable_state: Arc<StableScreenState>, instruction: String) -> Result<VisionAnalysis, VisionError> {
        if instruction.trim().is_empty() {
            return Err(VisionError::InvalidRequest("instruction must not be empty or whitespace-only".into()));
        }

        let request_id = allocate_id(&self.next_request_id)?;

        // Mark this request active, superseding whatever was active before — lock held only
        // for this single assignment, never across the work below.
        {
            let mut guard = self.active_request_id.lock().await;
            if let Some(previous_id) = guard.replace(request_id) {
                eprintln!("vision analysis superseded request_id={previous_id}");
            }
        }

        eprintln!("vision analysis started request_id={request_id} stable_state_id={} sequence={}", stable_state.state_id, stable_state.frame.sequence);

        let request = VisionRequest { request_id, stable_state, instruction };
        let result = self.run_analysis(request).await;

        // Clear the active marker only if THIS request is still the one recorded as active — an
        // older, already-superseded request finishing later must never clear a newer request's
        // active marker. See the Phase 4 report §24 for the exact race this prevents.
        {
            let mut guard = self.active_request_id.lock().await;
            if *guard == Some(request_id) {
                guard.take();
            }
        }

        match &result {
            Ok(_) => eprintln!("vision analysis completed request_id={request_id}"),
            Err(VisionError::Superseded { .. }) => {} // already logged at supersede time above
            Err(_) => eprintln!("vision analysis failed request_id={request_id}"),
        }

        result
    }

    async fn run_analysis(&self, request: VisionRequest) -> Result<VisionAnalysis, VisionError> {
        let VisionRequest { request_id, stable_state, instruction } = request;

        // The exact frame the caller supplied, cloned once (a cheap Arc bump) — never a fresh
        // fetch from CaptureManager. See the Phase 4 report §27.
        let frame = stable_state.frame.clone();
        let config = self.image_config;

        // CPU-bound work (full-frame RGB conversion, resize, JPEG encode) — moved off the async
        // runtime's worker threads via spawn_blocking so it doesn't stall anything else sharing
        // this Tokio runtime (the guidance loop's Ollama calls, capture's own native calls,
        // etc.) for however long preparation takes. See the Phase 4 report §29.
        let image = tokio::task::spawn_blocking(move || prepare_image(&frame, &config))
            .await
            .map_err(|e| VisionError::ImagePreparation(format!("image preparation task panicked: {e}")))??;

        // If a newer request superseded this one while preparation was running, don't even call
        // the provider — nothing useful this result could still become.
        if !self.is_current(request_id).await {
            return Err(VisionError::Superseded { request_id });
        }

        let provider_request =
            VisionProviderRequest { request_id, stable_state_id: stable_state.state_id, frame_sequence: stable_state.frame.sequence, instruction, image };

        let analysis = self.provider.analyze(provider_request).await?;

        if !self.is_current(request_id).await {
            return Err(VisionError::Superseded { request_id });
        }

        if analysis.request_id != request_id {
            return Err(VisionError::InvalidProviderResponse(format!("provider returned request_id {} for request {request_id}", analysis.request_id)));
        }
        if analysis.stable_state_id != stable_state.state_id {
            return Err(VisionError::InvalidProviderResponse(format!(
                "provider returned stable_state_id {} for stable_state_id {}",
                analysis.stable_state_id, stable_state.state_id
            )));
        }
        if analysis.frame_sequence != stable_state.frame.sequence {
            return Err(VisionError::InvalidProviderResponse(format!(
                "provider returned frame_sequence {} for frame_sequence {}",
                analysis.frame_sequence, stable_state.frame.sequence
            )));
        }
        if analysis.summary.trim().is_empty() {
            return Err(VisionError::InvalidProviderResponse("provider returned an empty summary".into()));
        }

        Ok(analysis)
    }

    async fn is_current(&self, request_id: u64) -> bool {
        *self.active_request_id.lock().await == Some(request_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::provider::VisionObservation;
    use crate::capture::{CapturedFrame, CaptureSource, PixelFormat};
    use std::collections::VecDeque;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Mutex as StdMutex;
    use std::time::{Duration, Instant};

    // ---- test fixtures ----

    fn solid_frame(sequence: u64, r: u8, g: u8, b: u8) -> Arc<CapturedFrame> {
        let width = 8u32;
        let height = 8u32;
        let bytes_per_row = width as usize * 4;
        let mut data = vec![0u8; height as usize * bytes_per_row];
        for px in data.chunks_exact_mut(4) {
            px.copy_from_slice(&[r, g, b, 255]);
        }
        Arc::new(CapturedFrame {
            sequence,
            captured_at: Instant::now(),
            width,
            height,
            bytes_per_row,
            pixel_format: PixelFormat::Rgba8,
            data: Arc::new(data),
            source: CaptureSource::Display { display_id: 1 },
        })
    }

    fn stable_state(state_id: u64, frame: Arc<CapturedFrame>) -> Arc<StableScreenState> {
        let signature = Arc::new(crate::screen_state::generate_signature(&frame, &Default::default()).expect("test frame must be valid"));
        let now = Instant::now();
        Arc::new(StableScreenState { capture_generation: 1, state_id, frame, signature, became_stable_at: now, last_confirmed_at: now, transition_started_at: None })
    }

    // ---- fake provider ----

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum FakeOutcome {
        Success,
        Failure,
        MismatchedRequestId,
        MismatchedStableStateId,
        MismatchedFrameSequence,
        EmptySummary,
    }

    struct FakeVisionProvider {
        outcome: FakeOutcome,
        delay: Duration,
        received: AsyncMutex<Vec<VisionProviderRequest>>,
        call_count: StdMutex<u64>,
    }

    impl FakeVisionProvider {
        fn new(outcome: FakeOutcome) -> Self {
            Self { outcome, delay: Duration::ZERO, received: AsyncMutex::new(Vec::new()), call_count: StdMutex::new(0) }
        }

        fn with_delay(outcome: FakeOutcome, delay: Duration) -> Self {
            Self { outcome, delay, received: AsyncMutex::new(Vec::new()), call_count: StdMutex::new(0) }
        }

        async fn received_requests(&self) -> Vec<VisionProviderRequest> {
            self.received.lock().await.clone()
        }

        fn call_count(&self) -> u64 {
            *self.call_count.lock().unwrap()
        }
    }

    impl VisionProvider for FakeVisionProvider {
        fn analyze(&self, request: VisionProviderRequest) -> Pin<Box<dyn Future<Output = Result<VisionAnalysis, VisionError>> + Send + '_>> {
            Box::pin(async move {
                *self.call_count.lock().unwrap() += 1;
                self.received.lock().await.push(request.clone());
                if !self.delay.is_zero() {
                    tokio::time::sleep(self.delay).await;
                }
                match self.outcome {
                    FakeOutcome::Success => Ok(VisionAnalysis {
                        request_id: request.request_id,
                        stable_state_id: request.stable_state_id,
                        frame_sequence: request.frame_sequence,
                        summary: "a fake summary describing the screen".into(),
                        observations: vec![VisionObservation { description: "a fake observation".into() }],
                    }),
                    FakeOutcome::Failure => Err(VisionError::Provider("simulated provider failure".into())),
                    FakeOutcome::MismatchedRequestId => Ok(VisionAnalysis {
                        request_id: request.request_id + 1000,
                        stable_state_id: request.stable_state_id,
                        frame_sequence: request.frame_sequence,
                        summary: "x".into(),
                        observations: vec![],
                    }),
                    FakeOutcome::MismatchedStableStateId => Ok(VisionAnalysis {
                        request_id: request.request_id,
                        stable_state_id: request.stable_state_id + 1000,
                        frame_sequence: request.frame_sequence,
                        summary: "x".into(),
                        observations: vec![],
                    }),
                    FakeOutcome::MismatchedFrameSequence => Ok(VisionAnalysis {
                        request_id: request.request_id,
                        stable_state_id: request.stable_state_id,
                        frame_sequence: request.frame_sequence + 1000,
                        summary: "x".into(),
                        observations: vec![],
                    }),
                    FakeOutcome::EmptySummary => Ok(VisionAnalysis {
                        request_id: request.request_id,
                        stable_state_id: request.stable_state_id,
                        frame_sequence: request.frame_sequence,
                        summary: "   ".into(),
                        observations: vec![],
                    }),
                }
            })
        }
    }

    // ---- Test 16: instruction validation ----

    #[tokio::test]
    async fn empty_instruction_is_rejected() {
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::Success));
        let pipeline = VisionPipeline::new(provider, VisionImageConfig::default());
        let state = stable_state(1, solid_frame(1, 200, 0, 0));

        assert!(matches!(pipeline.analyze(state.clone(), "".into()).await, Err(VisionError::InvalidRequest(_))));
        assert!(matches!(pipeline.analyze(state, "   \n\t ".into()).await, Err(VisionError::InvalidRequest(_))));
    }

    // ---- Test 17: monotonic request IDs ----

    #[test]
    fn request_ids_are_monotonic() {
        let counter = AtomicU64::new(0);
        assert_eq!(allocate_id(&counter).unwrap(), 1);
        assert_eq!(allocate_id(&counter).unwrap(), 2);
        assert_eq!(allocate_id(&counter).unwrap(), 3);
    }

    // ---- Test 38: request ID overflow ----

    #[test]
    fn request_id_overflow_is_handled() {
        let counter = AtomicU64::new(u64::MAX);
        assert!(matches!(allocate_id(&counter), Err(VisionError::InvalidRequest(_))));
    }

    // ---- Tests 18-22: successful analysis + correlation fields received by the provider ----

    #[tokio::test]
    async fn successful_provider_analysis_returns_structured_result() {
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::Success));
        let pipeline = VisionPipeline::new(provider, VisionImageConfig::default());
        let state = stable_state(7, solid_frame(42, 10, 20, 30));

        let analysis = pipeline.analyze(state, "Describe the visible interface.".into()).await.unwrap();
        assert_eq!(analysis.request_id, 1);
        assert_eq!(analysis.stable_state_id, 7);
        assert_eq!(analysis.frame_sequence, 42);
        assert!(!analysis.summary.trim().is_empty());
        assert_eq!(analysis.observations.len(), 1);
    }

    #[tokio::test]
    async fn provider_receives_correct_correlation_and_instruction() {
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::Success));
        let pipeline = VisionPipeline::new(provider.clone(), VisionImageConfig::default());
        let state = stable_state(99, solid_frame(555, 1, 2, 3));

        pipeline.analyze(state, "Identify controls related to developer mode.".into()).await.unwrap();

        let received = provider.received_requests().await;
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].stable_state_id, 99, "Test 19");
        assert_eq!(received[0].frame_sequence, 555, "Test 20");
        assert_eq!(received[0].instruction, "Identify controls related to developer mode.", "Test 21");
        // Test 22: JPEG bytes, not Base64.
        assert_eq!(received[0].image.bytes[0..2], [0xFF, 0xD8], "provider must receive raw JPEG bytes, not Base64 text");
    }

    // ---- Test 23: exact stable frame is prepared, not a newer independent frame ----

    #[tokio::test]
    async fn exact_stable_frame_is_prepared_not_a_newer_independent_frame() {
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::Success));
        let pipeline = VisionPipeline::new(provider.clone(), VisionImageConfig::default());

        let red_stable_frame = solid_frame(1, 220, 20, 20);
        let state = stable_state(1, red_stable_frame);

        // An independent, "newer" frame exists elsewhere but is never passed to the pipeline —
        // proving analyze() only ever touches the frame the caller actually supplied.
        let _independent_newer_blue_frame = solid_frame(2, 20, 20, 220);

        pipeline.analyze(state, "What color is the screen?".into()).await.unwrap();

        let received = provider.received_requests().await;
        let decoded = image::load_from_memory(&received[0].image.bytes).unwrap().to_rgb8();
        let px = decoded.get_pixel(4, 4);
        assert!(px[0] as i32 - px[2] as i32 > 100, "expected a red-ish pixel (R >> B), got {px:?} — got the wrong frame's content");
    }

    // ---- Tests 24-27: provider response validation ----

    #[tokio::test]
    async fn mismatched_request_id_is_rejected() {
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::MismatchedRequestId));
        let pipeline = VisionPipeline::new(provider, VisionImageConfig::default());
        let state = stable_state(1, solid_frame(1, 1, 1, 1));
        assert!(matches!(pipeline.analyze(state, "go".into()).await, Err(VisionError::InvalidProviderResponse(_))));
    }

    #[tokio::test]
    async fn mismatched_stable_state_id_is_rejected() {
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::MismatchedStableStateId));
        let pipeline = VisionPipeline::new(provider, VisionImageConfig::default());
        let state = stable_state(1, solid_frame(1, 1, 1, 1));
        assert!(matches!(pipeline.analyze(state, "go".into()).await, Err(VisionError::InvalidProviderResponse(_))));
    }

    #[tokio::test]
    async fn mismatched_frame_sequence_is_rejected() {
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::MismatchedFrameSequence));
        let pipeline = VisionPipeline::new(provider, VisionImageConfig::default());
        let state = stable_state(1, solid_frame(1, 1, 1, 1));
        assert!(matches!(pipeline.analyze(state, "go".into()).await, Err(VisionError::InvalidProviderResponse(_))));
    }

    #[tokio::test]
    async fn empty_provider_summary_is_rejected() {
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::EmptySummary));
        let pipeline = VisionPipeline::new(provider, VisionImageConfig::default());
        let state = stable_state(1, solid_frame(1, 1, 1, 1));
        assert!(matches!(pipeline.analyze(state, "go".into()).await, Err(VisionError::InvalidProviderResponse(_))));
    }

    // ---- Test 28: provider error propagated ----

    #[tokio::test]
    async fn provider_error_is_propagated() {
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::Failure));
        let pipeline = VisionPipeline::new(provider, VisionImageConfig::default());
        let state = stable_state(1, solid_frame(1, 1, 1, 1));
        assert!(matches!(pipeline.analyze(state, "go".into()).await, Err(VisionError::Provider(_))));
    }

    // ---- Tests 29-30, 33-37: single-flight / active-state races ----

    #[tokio::test]
    async fn second_analysis_supersedes_first() {
        let provider = Arc::new(FakeVisionProvider::with_delay(FakeOutcome::Success, Duration::from_millis(150)));
        let pipeline = Arc::new(VisionPipeline::new(provider, VisionImageConfig::default()));

        let state1 = stable_state(1, solid_frame(1, 1, 1, 1));
        let state2 = stable_state(2, solid_frame(2, 2, 2, 2));

        let p1 = pipeline.clone();
        let handle1 = tokio::spawn(async move { p1.analyze(state1, "first".into()).await });
        tokio::time::sleep(Duration::from_millis(30)).await; // ensure request 1 actually starts first
        let handle2 = tokio::spawn(async move { pipeline.analyze(state2, "second".into()).await });

        let result1 = handle1.await.unwrap();
        let result2 = handle2.await.unwrap();

        assert!(matches!(result1, Err(VisionError::Superseded { request_id: 1 })), "request 1 must be superseded, got {result1:?}");
        let analysis2 = result2.expect("request 2 must succeed");
        assert_eq!(analysis2.request_id, 2);
    }

    #[tokio::test]
    async fn no_analysis_queue_grows_latest_wins() {
        let provider = Arc::new(FakeVisionProvider::with_delay(FakeOutcome::Success, Duration::from_millis(20)));
        let pipeline = Arc::new(VisionPipeline::new(provider.clone(), VisionImageConfig::default()));

        let mut handles = Vec::new();
        for i in 1..=5u64 {
            let p = pipeline.clone();
            let state = stable_state(i, solid_frame(i, i as u8, i as u8, i as u8));
            handles.push(tokio::spawn(async move { p.analyze(state, format!("instruction {i}")).await }));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let mut results = Vec::new();
        for h in handles {
            results.push(h.await.unwrap());
        }

        let successes: Vec<_> = results.iter().filter(|r| r.is_ok()).collect();
        assert_eq!(successes.len(), 1, "only the latest request may ever succeed, not a queue of all of them");
        assert_eq!(successes[0].as_ref().unwrap().request_id, 5);
    }

    #[tokio::test]
    async fn explicit_cancel_invalidates_active_request() {
        let provider = Arc::new(FakeVisionProvider::with_delay(FakeOutcome::Success, Duration::from_millis(100)));
        let pipeline = Arc::new(VisionPipeline::new(provider, VisionImageConfig::default()));
        let state = stable_state(1, solid_frame(1, 1, 1, 1));

        let p = pipeline.clone();
        let handle = tokio::spawn(async move { p.analyze(state, "go".into()).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        pipeline.cancel().await;

        let result = handle.await.unwrap();
        assert!(matches!(result, Err(VisionError::Superseded { request_id: 1 })), "a cancelled request's result must never be accepted, got {result:?}");
    }

    #[tokio::test]
    async fn cancel_is_idempotent() {
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::Success));
        let pipeline = VisionPipeline::new(provider, VisionImageConfig::default());
        pipeline.cancel().await;
        pipeline.cancel().await;
        pipeline.cancel().await;
        assert!(!pipeline.is_analyzing().await);
    }

    #[tokio::test]
    async fn pipeline_reports_analyzing_state_during_and_after_analysis() {
        let provider = Arc::new(FakeVisionProvider::with_delay(FakeOutcome::Success, Duration::from_millis(60)));
        let pipeline = Arc::new(VisionPipeline::new(provider, VisionImageConfig::default()));
        let state = stable_state(1, solid_frame(1, 1, 1, 1));

        assert!(!pipeline.is_analyzing().await);
        let p = pipeline.clone();
        let handle = tokio::spawn(async move { p.analyze(state, "go".into()).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(pipeline.is_analyzing().await, "must report analyzing while the provider call is in flight");

        handle.await.unwrap().unwrap();
        assert!(!pipeline.is_analyzing().await, "must report idle once the (current) request completes");
    }

    /// Test 34 — the critical race: an OLDER request finishing after being superseded must not
    /// clear the NEWER, still-in-flight request's active marker.
    #[tokio::test]
    async fn superseded_old_completion_does_not_clear_new_active_state() {
        let provider = Arc::new(FakeVisionProvider::with_delay(FakeOutcome::Success, Duration::from_millis(40)));
        let pipeline = Arc::new(VisionPipeline::new(provider, VisionImageConfig::default()));

        let state1 = stable_state(1, solid_frame(1, 1, 1, 1));
        let state2 = stable_state(2, solid_frame(2, 2, 2, 2));

        let p1 = pipeline.clone();
        let handle1 = tokio::spawn(async move { p1.analyze(state1, "first".into()).await });
        tokio::time::sleep(Duration::from_millis(10)).await;

        let p2 = pipeline.clone();
        let handle2 = tokio::spawn(async move { p2.analyze(state2, "second".into()).await });
        tokio::time::sleep(Duration::from_millis(10)).await;

        // At this point request 1 is superseded but its provider call (40ms delay) hasn't
        // returned yet; request 2 is the current active one.
        assert!(pipeline.is_analyzing().await);

        // Wait for request 1's provider call to finish in the background.
        let result1 = handle1.await.unwrap();
        assert!(matches!(result1, Err(VisionError::Superseded { request_id: 1 })));

        // Request 1 finishing must NOT have cleared request 2's active marker.
        assert!(pipeline.is_analyzing().await, "request 1 completing must not clear request 2's active state");

        let result2 = handle2.await.unwrap();
        assert!(result2.is_ok());
        assert!(!pipeline.is_analyzing().await, "request 2 completing (the actual current request) must clear active state");
    }

    #[tokio::test]
    async fn successful_current_completion_clears_active_state() {
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::Success));
        let pipeline = VisionPipeline::new(provider, VisionImageConfig::default());
        let state = stable_state(1, solid_frame(1, 1, 1, 1));
        pipeline.analyze(state, "go".into()).await.unwrap();
        assert!(!pipeline.is_analyzing().await);
    }

    #[tokio::test]
    async fn provider_failure_clears_active_state() {
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::Failure));
        let pipeline = VisionPipeline::new(provider, VisionImageConfig::default());
        let state = stable_state(1, solid_frame(1, 1, 1, 1));
        let _ = pipeline.analyze(state, "go".into()).await;
        assert!(!pipeline.is_analyzing().await);
    }

    #[tokio::test]
    async fn invalid_provider_response_clears_active_state() {
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::EmptySummary));
        let pipeline = VisionPipeline::new(provider, VisionImageConfig::default());
        let state = stable_state(1, solid_frame(1, 1, 1, 1));
        let _ = pipeline.analyze(state, "go".into()).await;
        assert!(!pipeline.is_analyzing().await);
    }

    // ---- Tests 39-40: on-demand-only guarantees ----

    #[tokio::test]
    async fn image_preparation_happens_only_on_analyze() {
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::Success));
        let _pipeline = VisionPipeline::new(provider.clone(), VisionImageConfig::default());
        // Deliberately never call analyze().
        assert_eq!(provider.call_count(), 0);
        assert!(provider.received_requests().await.is_empty());
    }

    #[tokio::test]
    async fn no_automatic_stable_state_subscription_or_timer_triggers_analysis() {
        let provider = Arc::new(FakeVisionProvider::new(FakeOutcome::Success));
        let pipeline = VisionPipeline::new(provider.clone(), VisionImageConfig::default());
        // `VisionPipeline::new` takes only a provider and an image config — there is no
        // `CaptureManager`/`ScreenStateDetector`/`watch::Receiver` parameter anywhere in its
        // constructor or fields (see this file's `struct VisionPipeline` definition), so there
        // is nothing for it to have subscribed to even in principle. This waits past several
        // Phase 2/3 capture-and-stability intervals to also rule out a hidden timer.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(provider.call_count(), 0, "no analysis may occur without an explicit analyze() call");
        assert!(!pipeline.is_analyzing().await);
    }
}
