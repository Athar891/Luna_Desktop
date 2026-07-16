//! The shared-source edge overlay's native abstraction — deliberately its own trait, not a
//! reuse of `NativeOverlayBackend`: the target highlight and the edge overlay are two separate
//! presentation systems with two separate lifecycles (spec §17), and forcing them through one
//! trait would blur that boundary at the exact seam meant to keep it sharp.
use crate::coordinate_mapping::DisplayGlobalRect;
use std::future::Future;
use std::pin::Pin;

/// What the shared-source edge gradient communicates about Luna's current session presentation
/// (Phase 9G; formerly `EdgeActivityKind`, Listening/Thinking/Speaking only). Deliberately local
/// to `overlay` — this module must not depend on `live_share` (see `overlay/mod.rs`'s
/// dependency-direction docs); the command layer maps
/// `live_share::voice_session::PresentationState` to this at the boundary, not the other way
/// around. Extended with `Connecting`/`Ready`/`Guiding`/`Recovering`/`Ending`/`Failed` so every
/// presentation state that shows the gradient at all has its own native visual treatment
/// (`SelectingSource`/`Idle` never reach here — the gradient is hidden entirely for those).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeMode {
    Connecting,
    Ready,
    Listening,
    Thinking,
    Speaking,
    Guiding,
    Recovering,
    Ending,
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NativeEdgeRequest {
    /// CG-global bounds of the shared source (a display's own bounds, or the tracked window's
    /// current bounds) — the panel is sized and positioned to exactly frame this rectangle.
    pub bounds: DisplayGlobalRect,
    pub activity: EdgeMode,
    /// The *configured* inward glow depth in points (Phase 9G.R3) — the native backend still
    /// bounds this against the panel's own size (`geometry::edge_glow_effective_depth`) before
    /// use, so this is a ceiling, not the depth actually rendered for every panel size.
    pub glow_depth_points: f64,
}

#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum NativeEdgeOverlayError {
    #[error("failed to dispatch work to the main thread")]
    MainThreadDispatchFailed,
    #[error("native edge overlay operation failed: {0}")]
    NativeOperationFailed(String),
}

pub trait NativeEdgeOverlayBackend: Send + Sync {
    /// Shows (or updates, if already showing) the edge overlay at `request`'s geometry/activity.
    /// A single idempotent entry point rather than separate show/update-geometry/update-activity
    /// calls — the manager above always has the full current state, so there's no benefit to a
    /// partial-update API, only more surface for the two halves to drift out of sync.
    ///
    /// Evidence status (Phase 9G.R3 — see `edge_macos`'s module docs for the full derivation):
    /// the directional four-layer inward-fade geometry (bounded depth, non-overlapping per-edge
    /// frames, monotonically-fading stops) is **structurally proven and unit-tested**
    /// (`geometry::edge_glow_frames`/`edge_glow_direction`/`EDGE_GLOW_STOP_LOCATIONS`'s own
    /// tests). Neither `Ok(())` from this method nor any state flag it logs (`is_visible`,
    /// `alpha`, non-zero bounds) is proof that pixels are actually visible on a real display —
    /// that requires real-device visual verification (manual acceptance checklist), which
    /// remains pending until performed on real hardware.
    fn show(&self, request: NativeEdgeRequest) -> Pin<Box<dyn Future<Output = Result<(), NativeEdgeOverlayError>> + Send + '_>>;
    /// Hides immediately. Idempotent.
    fn hide(&self) -> Pin<Box<dyn Future<Output = Result<(), NativeEdgeOverlayError>> + Send + '_>>;
}
