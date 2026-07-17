use serde::Serialize;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(target_os = "macos"))]
mod windows;

// `read_window_tree` / `read_focused_window_tree_of_frontmost_app` are Phase 1 additions with
// no internal caller yet — `guidance::read_target` still goes through the text-returning
// functions below, which now derive their output from these internally. These structured,
// geometry-bearing entry points are intentionally prepared here for a future target resolver
// (out of scope for Phase 1) rather than left unreachable; hence the explicit allow instead of
// deleting or stubbing them out.
#[allow(unused_imports)]
#[cfg(target_os = "macos")]
pub use macos::{
    ax_trusted, frontmost_app_name, list_guidable_windows, read_focused_window_of_frontmost_app, read_focused_window_tree_of_frontmost_app,
    read_window_summary, read_window_tree, read_window_tree_for_pid, request_ax_trust, resolve_app_path, AxWindowLookupError,
};
#[allow(unused_imports)]
#[cfg(not(target_os = "macos"))]
pub use windows::{
    ax_trusted, frontmost_app_name, list_guidable_windows, read_focused_window_of_frontmost_app, read_focused_window_tree_of_frontmost_app,
    read_window_summary, read_window_tree, read_window_tree_for_pid, request_ax_trust, resolve_app_path, AxWindowLookupError,
};

#[derive(Debug, Clone, Serialize)]
pub struct GuidableWindow {
    pub pid: i32,
    pub app_name: String,
    pub window_title: String,
}

/// One accessible UI element read from the platform's native accessibility tree (macOS
/// Accessibility API today; a future Windows implementation would populate the same shape).
///
/// `bounds` is best-effort and frequently `None` — many elements (groups, static text,
/// non-visual nodes) legitimately expose no usable geometry, and a missing bounding box must
/// never be treated as a tree-read failure. See `platform::macos::element_bounds` for exactly
/// when it is populated.
#[derive(Debug, Clone, Serialize)]
pub struct UiNode {
    pub role: String,
    pub title: String,
    pub value: String,
    pub desc: String,
    pub enabled: bool,
    pub bounds: Option<BoundingBox>,
}

/// The bounds of a single accessible UI element.
///
/// Coordinate-space contract (see the full audit in `platform/macos.rs`): this preserves
/// whatever coordinate space the platform's native accessibility API returns natively — on
/// macOS, that's `AXPosition`/`AXSize`, i.e. **global screen coordinates in points** (logical,
/// not physical/Retina-scaled pixels), with the origin at the top-left of the primary display.
/// Values are **not** converted to any other coordinate space here (CSS pixels, screenshot
/// pixels, normalized 0-1, overlay-window space) — that conversion belongs to a later,
/// explicitly-defined coordinate-mapping boundary once a concrete consumer (overlay, vision
/// fallback) exists to define what space it needs.
///
/// Negative `x`/`y` are valid and expected on multi-monitor layouts (a window on a display
/// placed left of or above the primary display has negative AXPosition coordinates) — only
/// `width`/`height` are constrained to be positive and finite.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct BoundingBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl BoundingBox {
    /// Builds a bounding box only from geometry that is actually usable: all four values
    /// finite, and `width`/`height` strictly positive. `x`/`y` may be any finite value,
    /// including negative (see the struct's coordinate-space docs).
    ///
    /// Invalid geometry returns `None` rather than being clamped — a future target resolver
    /// needs to be able to tell "this element has no usable geometry" apart from geometry
    /// that was silently coerced into looking plausible.
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Option<Self> {
        if !x.is_finite() || !y.is_finite() || !width.is_finite() || !height.is_finite() {
            return None;
        }
        if width <= 0.0 || height <= 0.0 {
            return None;
        }
        Some(Self { x, y, width, height })
    }
}

#[cfg(test)]
mod tests {
    use super::BoundingBox;

    #[test]
    fn valid_bounds_are_accepted() {
        let b = BoundingBox::new(118.0, 332.0, 206.0, 42.0).expect("valid geometry should produce Some");
        assert_eq!(b, BoundingBox { x: 118.0, y: 332.0, width: 206.0, height: 42.0 });
    }

    #[test]
    fn negative_origin_is_valid() {
        // Legitimate on multi-monitor macOS layouts — a window on a display to the left of
        // or above the primary display has negative AXPosition coordinates.
        assert!(BoundingBox::new(-1920.0, 100.0, 500.0, 400.0).is_some());
    }

    #[test]
    fn zero_width_is_rejected() {
        assert!(BoundingBox::new(0.0, 0.0, 0.0, 42.0).is_none());
    }

    #[test]
    fn zero_height_is_rejected() {
        assert!(BoundingBox::new(0.0, 0.0, 42.0, 0.0).is_none());
    }

    #[test]
    fn negative_size_is_rejected() {
        assert!(BoundingBox::new(0.0, 0.0, -10.0, -10.0).is_none());
        assert!(BoundingBox::new(0.0, 0.0, -10.0, 10.0).is_none());
        assert!(BoundingBox::new(0.0, 0.0, 10.0, -10.0).is_none());
    }

    #[test]
    fn nan_in_any_field_is_rejected() {
        assert!(BoundingBox::new(f64::NAN, 0.0, 10.0, 10.0).is_none());
        assert!(BoundingBox::new(0.0, f64::NAN, 10.0, 10.0).is_none());
        assert!(BoundingBox::new(0.0, 0.0, f64::NAN, 10.0).is_none());
        assert!(BoundingBox::new(0.0, 0.0, 10.0, f64::NAN).is_none());
    }

    #[test]
    fn infinity_in_any_field_is_rejected() {
        assert!(BoundingBox::new(f64::INFINITY, 0.0, 10.0, 10.0).is_none());
        assert!(BoundingBox::new(f64::NEG_INFINITY, 0.0, 10.0, 10.0).is_none());
        assert!(BoundingBox::new(0.0, 0.0, f64::INFINITY, 10.0).is_none());
        assert!(BoundingBox::new(0.0, 0.0, 10.0, f64::INFINITY).is_none());
    }
}
