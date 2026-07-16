//! The native overlay abstraction — isolates `OverlayManager`'s logical lifecycle from the real
//! AppKit implementation, the same "trait + real + fake" pattern already established repeatedly
//! in this codebase (`capture::CaptureBackend`, `vision::VisionProvider`,
//! `live_share::FrontmostAppTracker`, `vision::OllamaVisionTransport`). Boxed-future shape
//! (not native `async fn`) for the same dyn-compatibility reason `vision::VisionProvider`
//! documents: `Arc<dyn NativeOverlayBackend>` needs to be usable as a trait object.
use crate::coordinate_mapping::DisplayId;
use crate::overlay::geometry::HighlightPresentationRect;
use crate::overlay::manager::OverlayConfig;
use std::future::Future;
use std::pin::Pin;

/// Distinguishes the failure classes the native backend can actually produce. Only variants with
/// a real call site exist (see every other phase's report for the same policy).
#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum NativeOverlayError {
    #[error("failed to dispatch work to the main thread")]
    MainThreadDispatchFailed,
    #[error("the selected display is no longer active")]
    DisplayUnavailable,
    #[error("native overlay window creation failed")]
    WindowCreationFailed,
    #[error("native overlay operation failed: {0}")]
    NativeOperationFailed(String),
}

/// Everything the native backend needs to show one highlight — geometry and presentation
/// configuration only. No semantic screen content (AX text, vision text, target intent) is ever
/// present in this type, only correlation IDs and numbers (Phase 8B report §63).
#[derive(Debug, Clone, PartialEq)]
pub struct NativeHighlightRequest {
    pub highlight_generation: u64,
    pub display_id: DisplayId,
    /// The selected display's own CG-global bounds (Phase 8A's `OverlayGeometry.display_global_bounds`)
    /// — used only for window placement (§13/§34), never for highlight-shape math.
    pub display_global_bounds: crate::coordinate_mapping::DisplayGlobalRect,
    /// Already padded and clamped to the overlay's own bounds (`overlay::geometry::compute_presentation_rect`)
    /// — the native backend performs no further geometry computation beyond the one coordinate
    /// *conversion* required to place it (CG-global/view-local → AppKit/view coordinates).
    pub presentation_rect: HighlightPresentationRect,
    pub config: OverlayConfig,
}

/// Deliberately narrow: show one highlight, hide by generation. Nothing else — no target
/// resolution, no vision, no AX, no capture, no Tauri event emission (see the module docs on
/// `overlay::mod` for the full boundary).
pub trait NativeOverlayBackend: Send + Sync {
    fn show_highlight(&self, request: NativeHighlightRequest) -> Pin<Box<dyn Future<Output = Result<(), NativeOverlayError>> + Send + '_>>;
    /// Hides the overlay **only if** `generation` is still what the backend most recently showed
    /// — defense-in-depth alongside `OverlayManager`'s own generation guard (Phase 8B report §56).
    /// Idempotent: hiding an already-hidden or superseded generation is a safe no-op.
    fn hide(&self, generation: u64) -> Pin<Box<dyn Future<Output = Result<(), NativeOverlayError>> + Send + '_>>;
}
