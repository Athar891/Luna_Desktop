use super::image::PreparedVisionImage;
use super::VisionError;
use std::future::Future;
use std::pin::Pin;

/// A single visual observation extracted from the analyzed screen. Deliberately minimal for
/// Phase 4 — no coordinates, confidence, or "clickable" fields. Bounding boxes and any other
/// target-resolution-shaped data belong to a future Target Resolver phase; defining that
/// contract prematurely here would risk locking in a shape before the actual consumer (and its
/// real requirements — AX-first vs. vision-fallback fusion, coordinate space, etc.) exists.
#[derive(Debug, Clone)]
pub struct VisionObservation {
    pub description: String,
}

/// Provider-independent analysis result. Carries the same three correlation fields the request
/// carried (`request_id`, `stable_state_id`, `frame_sequence`) — `VisionPipeline::analyze`
/// verifies all three still match before accepting this as a real result (see the Phase 4
/// report §26).
#[derive(Debug, Clone)]
pub struct VisionAnalysis {
    pub request_id: u64,
    pub stable_state_id: u64,
    pub frame_sequence: u64,
    pub summary: String,
    pub observations: Vec<VisionObservation>,
}

/// The provider-facing request — deliberately smaller than the pipeline's own internal request
/// context: a provider needs only enough to perform (and correctly echo back) one analysis, and
/// should never need to know `ScreenStateTracker`, `CaptureManager`, or `StableScreenState`
/// exist as types.
#[derive(Debug, Clone)]
pub struct VisionProviderRequest {
    pub request_id: u64,
    pub stable_state_id: u64,
    pub frame_sequence: u64,
    pub instruction: String,
    pub image: PreparedVisionImage,
}

/// Provider-independent vision analysis contract. Implementations decide their own transport
/// (a local model, a cloud API, or — for tests — an in-memory fake); this trait and
/// `VisionPipeline` know nothing about any of that, and Phase 4 ships no real implementation of
/// it (see the Phase 4 report §3/§7).
///
/// **Why not native `async fn` in this trait:** `VisionPipeline` needs to hold its provider as
/// `Arc<dyn VisionProvider>` so a future concrete provider can be swapped in without recompiling
/// or changing the pipeline. A trait using `async fn` directly is not object-safe in stable
/// Rust — it desugars to an unnameable `impl Future` return type, which can't be part of a
/// `dyn Trait`. Closing that gap normally means either the `async-trait` macro or hand-writing
/// the boxed-future shape it expands to. `async-trait` is only a *transitive* dependency in
/// this repository today (present in `Cargo.lock` because something else in the graph pulls it
/// in; absent from `Cargo.toml`) — adding it directly as a dependency for exactly one trait was
/// judged unnecessary, since the hand-written form below is the same number of moving parts
/// with no new dependency.
pub trait VisionProvider: Send + Sync {
    fn analyze(&self, request: VisionProviderRequest) -> Pin<Box<dyn Future<Output = Result<VisionAnalysis, VisionError>> + Send + '_>>;
}
