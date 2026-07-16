//! Phase 8B: consumes `coordinate_mapping::OverlayGeometry` and renders a real native macOS
//! transparent, click-through highlight around a resolved target. **Terminal presentation
//! only** — this module never triggers vision, AX reads, target resolution, screen capture, or
//! display polling (see the module docs on `manager::OverlayManager` for the full boundary), and
//! it never implements mouse/keyboard control or interaction automation of any kind.
//!
//! Dependency direction: `overlay` depends on `coordinate_mapping` (for `OverlayGeometry`) and
//! nothing else in this crate — it does not know `live_share`, `vision`, `target_resolver`, or
//! `capture` exist. `commands::live_share` (the adapter layer) depends on `overlay`, exactly the
//! same relationship it already has with `coordinate_mapping` (Phase 8A report §46).
//!
//! `dead_code`/`unused_imports`: only a narrow `#![allow(unused_imports)]` is used, matching
//! `coordinate_mapping`'s own precedent — see the Phase 8B report §110 for the empirical
//! warning-count evidence establishing this module needs no `dead_code` allowance at all.
#![allow(unused_imports)]

mod backend;
mod edge_backend;
mod edge_manager;
mod geometry;
mod manager;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
mod macos_shared;
#[cfg(not(target_os = "macos"))]
mod unsupported;

#[cfg(target_os = "macos")]
mod edge_macos;
#[cfg(not(target_os = "macos"))]
mod edge_unsupported;

pub use backend::{NativeHighlightRequest, NativeOverlayBackend, NativeOverlayError};
pub use edge_backend::{EdgeMode, NativeEdgeOverlayBackend, NativeEdgeOverlayError, NativeEdgeRequest};
pub use edge_manager::{EdgeOverlayError, EdgeOverlayManager};
pub use geometry::{
    cg_global_to_appkit_global, compute_presentation_rect, edge_glow_direction, edge_glow_effective_depth, edge_glow_frames,
    local_rect_to_nonflipped_view_rect, AppKitGlobalRect, EdgeGlowFrames, EdgeSide, GradientDirection, HighlightPresentationRect,
    OverlayGeometryError, EDGE_GLOW_STOP_ALPHA_FACTORS, EDGE_GLOW_STOP_LOCATIONS,
};
pub use manager::{HighlightRequest, OverlayConfig, OverlayError, OverlayManager};

#[cfg(target_os = "macos")]
pub use macos::MacosOverlayBackend;
#[cfg(not(target_os = "macos"))]
pub use unsupported::MacosOverlayBackend;

#[cfg(target_os = "macos")]
pub use edge_macos::MacosEdgeOverlayBackend;
#[cfg(not(target_os = "macos"))]
pub use edge_unsupported::MacosEdgeOverlayBackend;
