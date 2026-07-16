//! Platform-neutral display topology domain types, plus the abstraction that reads them —
//! deliberately separate from `coordinate_mapping::mapper`'s pure geometry math (Phase 8A report
//! §17): almost every mapping invariant is testable with a synthetic `DisplayTopology`, with real
//! native reading isolated to `coordinate_mapping::macos`.
use super::geometry::{DisplayGlobalRect, GeometryError};

/// The stable native display identity — `CGDirectDisplayID` on macOS (a plain `u32`; see
/// `coordinate_mapping::macos`). Never a display array index — those are not stable across
/// topology changes or across enumeration order.
pub type DisplayId = u32;

/// One display's geometry — deliberately minimal (Phase 8A report §8): no name, manufacturer,
/// serial number, color profile, or refresh rate. Phase 8A needs geometry, not a display
/// inventory UX.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplaySnapshot {
    pub display_id: DisplayId,
    pub global_bounds: DisplayGlobalRect,
    /// Physical-pixels-per-logical-point for this display (e.g. `2.0` on Retina, `1.0`
    /// otherwise) — carried as **metadata only**. It never participates in the AX-global →
    /// overlay-local arithmetic in `coordinate_mapping::mapper` (see that module's docs for the
    /// evidence establishing why: AX bounds and `CGDisplayBounds` are already in the same
    /// logical-point space). A future Phase 8B may need it to size a physical-pixel-based
    /// rendering surface.
    pub scale_factor: f64,
    pub is_primary: bool,
}

impl DisplaySnapshot {
    /// Validates geometry once, at construction — `coordinate_mapping::mapper`'s pure functions
    /// trust every `DisplaySnapshot` inside a `DisplayTopology` to already be valid (Phase 8A
    /// report §21: "native provider must never emit invalid `DisplaySnapshot`"), so invalid
    /// geometry can never reach intersection/ownership arithmetic.
    pub fn new(display_id: DisplayId, global_bounds: DisplayGlobalRect, scale_factor: f64, is_primary: bool) -> Result<Self, GeometryError> {
        if !scale_factor.is_finite() || scale_factor <= 0.0 {
            return Err(GeometryError::NonPositiveSize { width: scale_factor, height: scale_factor });
        }
        Ok(Self { display_id, global_bounds, scale_factor, is_primary })
    }
}

/// A complete snapshot of active displays at one point in time. Never cached beyond one mapping
/// request (Phase 8A report §42) — display arrangement can change while Luna is running, unlike
/// the Phase 7.5 vision-model capability, which is safe to cache indefinitely.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayTopology {
    pub displays: Vec<DisplaySnapshot>,
}

/// Distinguishes the failure classes native topology reading can actually produce. Only variants
/// with a real call site exist.
#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum DisplayTopologyError {
    #[error("no active displays reported by the native display API")]
    NoActiveDisplays,
    #[error("native display topology read failed: {0}")]
    NativeFailure(String),
}

/// Reads the current display topology. A trait specifically because real multi-monitor layouts
/// (negative origins, mixed scale factors, secondary displays in every direction) cannot be
/// reliably reproduced in CI — see `coordinate_mapping::macos::MacosDisplayTopologyProvider` for
/// the real implementation and this module's own tests for the fake used everywhere else.
///
/// Deliberately narrow: reading active displays/bounds/scale/primary-identity only. It must
/// never resolve targets, render anything, emit Tauri events, read AX, or capture pixels.
pub trait DisplayTopologyProvider: Send + Sync {
    fn snapshot(&self) -> Result<DisplayTopology, DisplayTopologyError>;
}
