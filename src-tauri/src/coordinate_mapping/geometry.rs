//! Explicit, per-space rectangle types — deliberately three separate concrete structs rather
//! than one generic `Rect` reused everywhere, so a coordinate-space mistake (e.g. passing a
//! display-global rectangle where a target-global one was expected) is a compile error, not a
//! silent geometry bug. See the Phase 8A report §5/§12 for the exact evidence establishing which
//! space each type corresponds to.

/// Distinguishes the failure classes rectangle construction can actually produce. Only variants
/// with a real call site exist — see every other phase's report for the same "no speculative
/// variants" policy.
#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum GeometryError {
    #[error("rectangle contains a non-finite value: x={x}, y={y}, width={width}, height={height}")]
    NonFinite { x: f64, y: f64, width: f64, height: f64 },
    #[error("rectangle width/height must be > 0: width={width}, height={height}")]
    NonPositiveSize { width: f64, height: f64 },
}

fn validate(x: f64, y: f64, width: f64, height: f64) -> Result<(), GeometryError> {
    if !x.is_finite() || !y.is_finite() || !width.is_finite() || !height.is_finite() {
        return Err(GeometryError::NonFinite { x, y, width, height });
    }
    // Zero-size targets can never render a visible highlight (Phase 8A report §20/§39) — reject
    // rather than silently expand or accept an invisible rectangle.
    if width <= 0.0 || height <= 0.0 {
        return Err(GeometryError::NonPositiveSize { width, height });
    }
    Ok(())
}

/// A rectangle in AX/CoreGraphics **global desktop coordinates** — the exact space
/// `platform::BoundingBox`/`target_resolver::ResolvedTarget.bounds` already use: logical points,
/// origin at the top-left of the primary display, Y increasing downward. This is also
/// `CGDisplayBounds`'s own output space (see `coordinate_mapping::macos`'s module docs for the
/// full evidence trail) — which is exactly why mapping a target into a display's local space is
/// pure subtraction, with no Y-axis inversion and no scale-factor multiplication anywhere in this
/// module.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AxGlobalRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl AxGlobalRect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Result<Self, GeometryError> {
        validate(x, y, width, height)?;
        Ok(Self { x, y, width, height })
    }
}

/// A display's own bounds, in the same global point space as [`AxGlobalRect`] — `CGDisplayBounds`'s
/// output, used directly, never converted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayGlobalRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl DisplayGlobalRect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Result<Self, GeometryError> {
        validate(x, y, width, height)?;
        Ok(Self { x, y, width, height })
    }
}

/// A rectangle relative to the *selected* display's own top-left origin — the geometry a future
/// per-display overlay window (Phase 8B) would position its highlight at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayLocalRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl OverlayLocalRect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Result<Self, GeometryError> {
        validate(x, y, width, height)?;
        Ok(Self { x, y, width, height })
    }
}

/// The single, shared rectangle-intersection implementation this module uses for display
/// ownership selection (`coordinate_mapping::mapper`) — operates on plain `f64` components so it
/// can intersect an `AxGlobalRect` against a `DisplayGlobalRect` (two different types, same
/// numeric space) without either type needing to know about the other.
///
/// For rectangles `R1 = [x1, x1+w1] × [y1, y1+h1]` and `R2 = [x2, x2+w2] × [y2, y2+h2]`:
/// - intersection width  `wi = max(0, min(x1+w1, x2+w2) - max(x1, x2))`
/// - intersection height `hi = max(0, min(y1+h1, y2+h2) - max(y1, y2))`
///
/// Returns `(x, y, width, height)` of the intersection rectangle — `width`/`height` are `0.0`
/// (never negative) when the rectangles don't overlap; `x`/`y` are only meaningful when the
/// returned area is positive.
pub fn rect_intersection(x1: f64, y1: f64, w1: f64, h1: f64, x2: f64, y2: f64, w2: f64, h2: f64) -> (f64, f64, f64, f64) {
    let x = x1.max(x2);
    let y = y1.max(y2);
    let width = ((x1 + w1).min(x2 + w2) - x).max(0.0);
    let height = ((y1 + h1).min(y2 + h2) - y).max(0.0);
    (x, y, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_rect_is_accepted() {
        assert!(AxGlobalRect::new(10.0, 20.0, 100.0, 50.0).is_ok());
    }

    #[test]
    fn nan_is_rejected() {
        assert!(matches!(AxGlobalRect::new(f64::NAN, 0.0, 10.0, 10.0), Err(GeometryError::NonFinite { .. })));
        assert!(matches!(AxGlobalRect::new(0.0, f64::NAN, 10.0, 10.0), Err(GeometryError::NonFinite { .. })));
    }

    #[test]
    fn infinity_is_rejected() {
        assert!(matches!(AxGlobalRect::new(f64::INFINITY, 0.0, 10.0, 10.0), Err(GeometryError::NonFinite { .. })));
        assert!(matches!(AxGlobalRect::new(0.0, f64::NEG_INFINITY, 10.0, 10.0), Err(GeometryError::NonFinite { .. })));
        assert!(matches!(AxGlobalRect::new(0.0, 0.0, f64::INFINITY, 10.0), Err(GeometryError::NonFinite { .. })));
    }

    #[test]
    fn negative_width_is_rejected() {
        assert!(matches!(AxGlobalRect::new(0.0, 0.0, -10.0, 10.0), Err(GeometryError::NonPositiveSize { .. })));
    }

    #[test]
    fn negative_height_is_rejected() {
        assert!(matches!(AxGlobalRect::new(0.0, 0.0, 10.0, -10.0), Err(GeometryError::NonPositiveSize { .. })));
    }

    #[test]
    fn zero_width_is_rejected() {
        assert!(matches!(AxGlobalRect::new(0.0, 0.0, 0.0, 10.0), Err(GeometryError::NonPositiveSize { .. })));
    }

    #[test]
    fn zero_height_is_rejected() {
        assert!(matches!(AxGlobalRect::new(0.0, 0.0, 10.0, 0.0), Err(GeometryError::NonPositiveSize { .. })));
    }

    #[test]
    fn negative_origin_is_valid() {
        // Legitimate on multi-monitor layouts — a display/target left of or above the primary
        // display has negative global coordinates. No special-casing, no abs().
        assert!(AxGlobalRect::new(-1920.0, -100.0, 200.0, 50.0).is_ok());
    }

    // ---- rect_intersection ----

    #[test]
    fn intersection_of_fully_overlapping_rects_is_the_smaller_rect() {
        let (x, y, w, h) = rect_intersection(0.0, 0.0, 1000.0, 1000.0, 100.0, 100.0, 50.0, 50.0);
        assert_eq!((x, y, w, h), (100.0, 100.0, 50.0, 50.0));
    }

    #[test]
    fn intersection_of_disjoint_rects_is_zero_area() {
        let (_, _, w, h) = rect_intersection(0.0, 0.0, 10.0, 10.0, 100.0, 100.0, 10.0, 10.0);
        assert_eq!(w * h, 0.0);
    }

    #[test]
    fn intersection_of_partially_overlapping_rects() {
        // R1: [0,100] x [0,100]; R2: [50,150] x [50,150] -> intersection [50,100]x[50,100]
        let (x, y, w, h) = rect_intersection(0.0, 0.0, 100.0, 100.0, 50.0, 50.0, 100.0, 100.0);
        assert_eq!((x, y, w, h), (50.0, 50.0, 50.0, 50.0));
    }

    #[test]
    fn intersection_with_negative_origins() {
        // Display at x=-1920..0, target at x=-1800..-1600 -> intersection x=-1800..-1600
        let (x, _, w, _) = rect_intersection(-1800.0, 100.0, 200.0, 50.0, -1920.0, 0.0, 1920.0, 1080.0);
        assert_eq!((x, w), (-1800.0, 200.0));
    }
}
