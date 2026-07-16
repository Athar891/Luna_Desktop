//! The pure AX-global → overlay-local mapping algorithm, plus the thin `CoordinateMapper` that
//! pairs it with a `DisplayTopologyProvider`. See the module docs on `map_target_to_overlay` for
//! the exact ownership/tie-break/clipping algorithm.
use std::sync::Arc;

use super::geometry::{rect_intersection, AxGlobalRect, GeometryError, OverlayLocalRect};
use super::topology::{DisplayId, DisplaySnapshot, DisplayTopology, DisplayTopologyError, DisplayTopologyProvider};

/// Distinguishes the failure classes mapping can actually produce. Only variants with a real
/// call site exist.
#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum CoordinateMappingError {
    #[error("invalid target bounds: {0}")]
    InvalidTargetBounds(#[from] GeometryError),
    #[error("native display topology unavailable: {0}")]
    TopologyUnavailable(#[from] DisplayTopologyError),
    #[error("target bounds do not intersect any active display")]
    TargetOutsideActiveDisplays,
}

/// The complete, Phase-8B-ready result of mapping one `ResolvedTarget`'s AX bounds onto the
/// display that owns it. Geometry only — no border color, animation, or any other rendering
/// configuration (Phase 8A report §19).
#[derive(Debug, Clone, PartialEq)]
pub struct OverlayGeometry {
    pub display_id: DisplayId,
    pub display_global_bounds: super::geometry::DisplayGlobalRect,
    /// The exact, unmodified AX-global target bounds `TargetResolver` produced — preserved
    /// verbatim (Phase 8A report §45), never overwritten by anything this module computes.
    pub target_global_bounds: AxGlobalRect,
    pub target_local_bounds: OverlayLocalRect,
    pub scale_factor: f64,
}

/// Selects the display owning `target` (largest AX-global intersection area — Phase 8A report
/// §14) and expresses the *visible* portion of `target` in that display's own local coordinate
/// space.
///
/// **Ownership algorithm:** for every display, compute `rect_intersection(target, display)`'s
/// area. The display with the strictly largest area wins. On an exact tie (identical area, to
/// within `AREA_TIE_EPSILON`): the primary display wins if it's one of the tied candidates;
/// otherwise the smallest `display_id` wins — both rules applied over the *tied* candidates only,
/// never overriding a display that has a genuinely larger intersection. This makes selection
/// independent of `topology.displays`' enumeration order (proven by
/// `mapper::tests::selection_is_independent_of_topology_vector_order`).
///
/// **Y-axis / scale factor:** neither participates in this function's arithmetic. `target` and
/// every `DisplaySnapshot.global_bounds` are already in the same coordinate space (AX-global
/// points, top-left origin, Y down — see `coordinate_mapping::macos`'s module docs for the
/// evidence), so mapping into a display's local space is `local = intersection_origin -
/// display_origin`, pure subtraction, both axes, no inversion.
///
/// **Clipping:** the returned `target_local_bounds` is the *intersection* of `target` with the
/// owning display, not the full (possibly off-display) original target — so a target that spans
/// two displays or partially runs off the desktop edge always yields an on-display, positive-size
/// rectangle. `target_global_bounds` still carries the original, unclipped AX rectangle for
/// debugging/correlation.
pub fn map_target_to_overlay(target: AxGlobalRect, topology: &DisplayTopology) -> Result<OverlayGeometry, CoordinateMappingError> {
    const AREA_TIE_EPSILON: f64 = 1e-9;

    if topology.displays.is_empty() {
        return Err(CoordinateMappingError::TopologyUnavailable(DisplayTopologyError::NoActiveDisplays));
    }

    let mut best: Option<(&DisplaySnapshot, f64, (f64, f64, f64, f64))> = None;

    for display in &topology.displays {
        let db = &display.global_bounds;
        let (ix, iy, iw, ih) = rect_intersection(target.x, target.y, target.width, target.height, db.x, db.y, db.width, db.height);
        let area = iw * ih;
        if area <= 0.0 {
            continue;
        }

        let take_new = match &best {
            None => true,
            Some((current, current_area, _)) => {
                if area > current_area + AREA_TIE_EPSILON {
                    true
                } else if (area - current_area).abs() <= AREA_TIE_EPSILON {
                    // Tie: primary wins; if neither/both are primary, smallest display_id wins.
                    // Deterministic regardless of which one was encountered first.
                    if display.is_primary && !current.is_primary {
                        true
                    } else if display.is_primary == current.is_primary {
                        display.display_id < current.display_id
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        };

        if take_new {
            best = Some((display, area, (ix, iy, iw, ih)));
        }
    }

    let Some((display, _, (ix, iy, iw, ih))) = best else {
        return Err(CoordinateMappingError::TargetOutsideActiveDisplays);
    };

    let local = OverlayLocalRect::new(ix - display.global_bounds.x, iy - display.global_bounds.y, iw, ih)?;

    Ok(OverlayGeometry {
        display_id: display.display_id,
        display_global_bounds: display.global_bounds,
        target_global_bounds: target,
        target_local_bounds: local,
        scale_factor: display.scale_factor,
    })
}

/// Pairs `map_target_to_overlay` with a `DisplayTopologyProvider` — reads one fresh topology
/// snapshot per call, never caches (Phase 8A report §42/§44).
pub struct CoordinateMapper {
    topology_provider: Arc<dyn DisplayTopologyProvider>,
}

impl CoordinateMapper {
    pub fn new(topology_provider: Arc<dyn DisplayTopologyProvider>) -> Self {
        Self { topology_provider }
    }

    /// One fresh topology read + one pure mapping pass. Synchronous and direct (not
    /// `spawn_blocking`) — see `coordinate_mapping::macos`'s module docs for why the underlying
    /// CoreGraphics calls are cheap enough to call inline, unlike AX traversal or pixel capture.
    pub fn map_target(&self, target: AxGlobalRect) -> Result<OverlayGeometry, CoordinateMappingError> {
        let topology = self.topology_provider.snapshot()?;
        map_target_to_overlay(target, &topology)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinate_mapping::geometry::DisplayGlobalRect;

    fn display(id: DisplayId, x: f64, y: f64, w: f64, h: f64, scale: f64, primary: bool) -> DisplaySnapshot {
        DisplaySnapshot::new(id, DisplayGlobalRect::new(x, y, w, h).unwrap(), scale, primary).unwrap()
    }

    fn target(x: f64, y: f64, w: f64, h: f64) -> AxGlobalRect {
        AxGlobalRect::new(x, y, w, h).unwrap()
    }

    fn topology(displays: Vec<DisplaySnapshot>) -> DisplayTopology {
        DisplayTopology { displays }
    }

    // ---- baseline ----

    #[test]
    fn target_fully_inside_primary() {
        let topo = topology(vec![display(1, 0.0, 0.0, 1512.0, 982.0, 2.0, true)]);
        let t = target(100.0, 200.0, 300.0, 50.0);
        let result = map_target_to_overlay(t, &topo).unwrap();
        assert_eq!(result.display_id, 1);
        assert_eq!(result.target_local_bounds, OverlayLocalRect::new(100.0, 200.0, 300.0, 50.0).unwrap());
        assert_eq!(result.target_global_bounds, t, "original AX-global bounds must be preserved verbatim");
    }

    #[test]
    fn target_fully_inside_secondary() {
        let topo = topology(vec![display(1, 0.0, 0.0, 1512.0, 982.0, 2.0, true), display(2, 1512.0, 0.0, 1920.0, 1080.0, 1.0, false)]);
        let t = target(1600.0, 100.0, 200.0, 50.0);
        let result = map_target_to_overlay(t, &topo).unwrap();
        assert_eq!(result.display_id, 2);
        assert_eq!(result.target_local_bounds, OverlayLocalRect::new(88.0, 100.0, 200.0, 50.0).unwrap());
    }

    // ---- exact subtraction, negative origin, left-of-primary ----

    #[test]
    fn left_of_primary_negative_origin_exact_local_x() {
        let topo = topology(vec![
            display(1, 0.0, 0.0, 1512.0, 982.0, 2.0, true),
            display(2, -1920.0, 0.0, 1920.0, 1080.0, 1.0, false),
        ]);
        let t = target(-1800.0, 100.0, 200.0, 50.0);
        let result = map_target_to_overlay(t, &topo).unwrap();
        assert_eq!(result.display_id, 2);
        // x_local = -1800 - (-1920) = 120, exactly as worked in the Phase 8A brief's own example.
        assert_eq!(result.target_local_bounds.x, 120.0);
        assert_eq!(result.target_local_bounds.y, 100.0);
    }

    #[test]
    fn right_of_primary() {
        let topo = topology(vec![display(1, 0.0, 0.0, 1512.0, 982.0, 1.0, true), display(2, 1512.0, 0.0, 1920.0, 1080.0, 1.0, false)]);
        let t = target(1600.0, 50.0, 100.0, 30.0);
        let result = map_target_to_overlay(t, &topo).unwrap();
        assert_eq!(result.display_id, 2);
        assert_eq!(result.target_local_bounds.x, 88.0);
    }

    #[test]
    fn display_above_primary() {
        // Verified native convention (see coordinate_mapping::macos docs): AX-global/CG-global Y
        // increases downward, so "above the primary display" is a *smaller* (more negative) Y.
        let topo = topology(vec![display(1, 0.0, 0.0, 1512.0, 982.0, 1.0, true), display(2, 0.0, -1080.0, 1920.0, 1080.0, 1.0, false)]);
        let t = target(100.0, -1000.0, 200.0, 50.0);
        let result = map_target_to_overlay(t, &topo).unwrap();
        assert_eq!(result.display_id, 2);
        assert_eq!(result.target_local_bounds.y, 80.0); // -1000 - (-1080)
    }

    #[test]
    fn display_below_primary() {
        let topo = topology(vec![display(1, 0.0, 0.0, 1512.0, 982.0, 1.0, true), display(2, 0.0, 982.0, 1920.0, 1080.0, 1.0, false)]);
        let t = target(100.0, 1050.0, 200.0, 50.0);
        let result = map_target_to_overlay(t, &topo).unwrap();
        assert_eq!(result.display_id, 2);
        assert_eq!(result.target_local_bounds.y, 68.0); // 1050 - 982
    }

    #[test]
    fn negative_x_and_y_display_origin() {
        let topo = topology(vec![display(1, 0.0, 0.0, 1512.0, 982.0, 1.0, true), display(2, -1920.0, -200.0, 1920.0, 1080.0, 1.0, false)]);
        let t = target(-1800.0, -100.0, 100.0, 50.0);
        let result = map_target_to_overlay(t, &topo).unwrap();
        assert_eq!(result.display_id, 2);
        assert_eq!(result.target_local_bounds.x, 120.0); // -1800 - (-1920)
        assert_eq!(result.target_local_bounds.y, 100.0); // -100 - (-200)
    }

    // ---- Retina / scale factor: no accidental scaling ----

    #[test]
    fn retina_scale_does_not_alter_target_dimensions() {
        let topo = topology(vec![display(1, 0.0, 0.0, 1512.0, 982.0, 2.0, true)]);
        let t = target(100.0, 200.0, 300.0, 50.0);
        let result = map_target_to_overlay(t, &topo).unwrap();
        assert_eq!(result.target_local_bounds.width, 300.0, "width must not be doubled by a 2.0 scale factor");
        assert_eq!(result.target_local_bounds.height, 50.0, "height must not be doubled by a 2.0 scale factor");
        assert_eq!(result.scale_factor, 2.0, "scale factor is still reported as metadata");
    }

    #[test]
    fn non_retina_scale_one_behaves_identically() {
        let topo = topology(vec![display(1, 0.0, 0.0, 1512.0, 982.0, 1.0, true)]);
        let t = target(100.0, 200.0, 300.0, 50.0);
        let result = map_target_to_overlay(t, &topo).unwrap();
        assert_eq!(result.target_local_bounds.width, 300.0);
        assert_eq!(result.target_local_bounds.height, 50.0);
    }

    #[test]
    fn mixed_scale_target_on_display_a_uses_only_display_a_scale() {
        let topo = topology(vec![display(1, 0.0, 0.0, 1000.0, 1000.0, 2.0, true), display(2, 1000.0, 0.0, 1000.0, 1000.0, 1.0, false)]);
        let t = target(100.0, 100.0, 50.0, 50.0);
        let result = map_target_to_overlay(t, &topo).unwrap();
        assert_eq!(result.display_id, 1);
        assert_eq!(result.scale_factor, 2.0);
        assert_eq!(result.target_local_bounds.width, 50.0, "no scale factor leaked from display B or applied arithmetically");
    }

    #[test]
    fn mixed_scale_target_on_display_b_uses_only_display_b_scale() {
        let topo = topology(vec![display(1, 0.0, 0.0, 1000.0, 1000.0, 2.0, true), display(2, 1000.0, 0.0, 1000.0, 1000.0, 1.0, false)]);
        let t = target(1100.0, 100.0, 50.0, 50.0);
        let result = map_target_to_overlay(t, &topo).unwrap();
        assert_eq!(result.display_id, 2);
        assert_eq!(result.scale_factor, 1.0);
        assert_eq!(result.target_local_bounds.width, 50.0);
    }

    // ---- clipping / spanning ----

    #[test]
    fn target_partially_outside_display_is_clipped_to_the_visible_intersection() {
        let topo = topology(vec![display(1, 0.0, 0.0, 1000.0, 1000.0, 1.0, true)]);
        // Extends 50 past the display's right edge.
        let t = target(900.0, 100.0, 150.0, 50.0);
        let result = map_target_to_overlay(t, &topo).unwrap();
        assert_eq!(result.target_local_bounds, OverlayLocalRect::new(900.0, 100.0, 100.0, 50.0).unwrap(), "clipped to the visible 100px, not the full 150px");
        assert_eq!(result.target_global_bounds, t, "the original unclipped target is still preserved separately");
    }

    #[test]
    fn target_spanning_two_displays_unequal_intersection_selects_larger() {
        let topo = topology(vec![display(1, 0.0, 0.0, 1000.0, 1000.0, 1.0, true), display(2, 1000.0, 0.0, 1000.0, 1000.0, 1.0, false)]);
        // [950, 1150): 50 on display A, 150 on display B.
        let t = target(950.0, 100.0, 200.0, 50.0);
        let result = map_target_to_overlay(t, &topo).unwrap();
        assert_eq!(result.display_id, 2, "display B has the larger intersection (150 vs 50)");
    }

    #[test]
    fn target_spanning_two_displays_equal_intersection_ties_deterministically() {
        let topo = topology(vec![display(2, 1000.0, 0.0, 1000.0, 1000.0, 1.0, false), display(1, 0.0, 0.0, 1000.0, 1000.0, 1.0, true)]);
        // [900, 1100): exactly 100 on each side.
        let t = target(900.0, 100.0, 200.0, 50.0);
        let result = map_target_to_overlay(t, &topo).unwrap();
        assert_eq!(result.display_id, 1, "primary display wins an exact-area tie");
    }

    #[test]
    fn stable_display_id_tie_break_when_neither_is_primary() {
        let topo = topology(vec![
            display(5, 1000.0, 0.0, 1000.0, 1000.0, 1.0, false),
            display(2, 0.0, 0.0, 1000.0, 1000.0, 1.0, false),
        ]);
        let t = target(900.0, 100.0, 200.0, 50.0); // exact 50/50 split, neither primary
        let result = map_target_to_overlay(t, &topo).unwrap();
        assert_eq!(result.display_id, 2, "smallest display_id wins when neither tied candidate is primary");
    }

    #[test]
    fn selection_is_independent_of_topology_vector_order() {
        let a = display(1, 0.0, 0.0, 1000.0, 1000.0, 1.0, true);
        let b = display(2, 1000.0, 0.0, 1000.0, 1000.0, 1.0, false);
        let t = target(900.0, 100.0, 200.0, 50.0); // tie -> primary (display 1) must always win

        let forward = map_target_to_overlay(t, &topology(vec![a, b])).unwrap();
        let reversed = map_target_to_overlay(t, &topology(vec![b, a])).unwrap();
        assert_eq!(forward.display_id, reversed.display_id);
        assert_eq!(forward.display_id, 1);
    }

    // ---- failure paths ----

    #[test]
    fn empty_topology_is_a_typed_error_not_a_panic() {
        let topo = topology(vec![]);
        let result = map_target_to_overlay(target(0.0, 0.0, 10.0, 10.0), &topo);
        assert!(matches!(result, Err(CoordinateMappingError::TopologyUnavailable(DisplayTopologyError::NoActiveDisplays))));
    }

    #[test]
    fn target_outside_all_displays_fails_closed() {
        let topo = topology(vec![display(1, 0.0, 0.0, 1512.0, 982.0, 1.0, true)]);
        let t = target(50_000.0, 50_000.0, 10.0, 10.0);
        let result = map_target_to_overlay(t, &topo);
        assert!(matches!(result, Err(CoordinateMappingError::TargetOutsideActiveDisplays)), "{result:?}");
    }

    #[test]
    fn does_not_fall_back_to_primary_when_outside_all_displays() {
        let topo = topology(vec![display(1, 0.0, 0.0, 1512.0, 982.0, 1.0, true), display(2, 1512.0, 0.0, 1920.0, 1080.0, 1.0, false)]);
        let t = target(-50_000.0, -50_000.0, 10.0, 10.0);
        let result = map_target_to_overlay(t, &topo);
        assert!(matches!(result, Err(CoordinateMappingError::TargetOutsideActiveDisplays)));
    }
}
