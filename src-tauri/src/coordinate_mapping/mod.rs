//! Phase 8A: converts a `target_resolver::ResolvedTarget`'s AX-global bounds into
//! `OverlayGeometry` — the display that owns the target, plus the target's rectangle expressed in
//! that display's own local coordinate space. **Geometry only** — no overlay window, no
//! rendering, no coordinate tracking loop, no mouse/keyboard control lives here or anywhere in
//! this phase (see the Phase 8A report §63 for the full out-of-scope list).
//!
//! Dependency direction: `coordinate_mapping` depends on nothing else in this crate (it is a pure
//! geometry/native-display domain, parallel to `platform`); `commands::live_share` depends on
//! `coordinate_mapping` (see that module's integration for where mapping actually happens — after
//! `LiveShareOrchestrator::observe` returns a `Resolved` outcome, never inside the orchestrator
//! itself). `live_share`, `vision`, and `target_resolver` do not know this module exists.
//!
//! **No `#![allow(dead_code)]` here** — unlike every prior Phase 0–7.5 module at its own
//! introduction, `coordinate_mapping` is fully production-reachable from the moment it's added:
//! `commands::live_share` calls `CoordinateMapper::map_target` on every `Resolved` outcome, so
//! every real code path (including every `CoordinateMappingError`/`DisplayTopologyError` variant
//! this module can actually produce) is already exercised outside its own tests. Confirmed
//! empirically, not assumed — see the Phase 8A report §98. A narrow `#![allow(unused_imports)]`
//! remains only for the handful of `pub use` re-exports below (`DisplayGlobalRect`,
//! `OverlayLocalRect`, `rect_intersection`, `map_target_to_overlay`, and the raw `topology`
//! types) that no external call site happens to import yet — kept public for a future Phase 8B
//! consumer, exercised today only by this module's own submodule tests.
#![allow(unused_imports)]

mod geometry;
mod mapper;
mod topology;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(target_os = "macos"))]
mod unsupported;

pub use geometry::{rect_intersection, AxGlobalRect, DisplayGlobalRect, GeometryError, OverlayLocalRect};
pub use mapper::{map_target_to_overlay, CoordinateMapper, CoordinateMappingError, OverlayGeometry};
pub use topology::{DisplayId, DisplaySnapshot, DisplayTopology, DisplayTopologyError, DisplayTopologyProvider};

#[cfg(target_os = "macos")]
pub use macos::MacosDisplayTopologyProvider;
#[cfg(not(target_os = "macos"))]
pub use unsupported::MacosDisplayTopologyProvider;
