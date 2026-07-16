//! Pure Phase 8B presentation geometry — padding/clamping around Phase 8A's `target_local_bounds`,
//! plus the CG-global → AppKit-global window-placement conversion. Phase 8A's own coordinate
//! mapping (`coordinate_mapping::map_target_to_overlay`) is never modified or re-run here; every
//! function in this file operates purely on *its output*, producing new, presentation-only
//! rectangles. See the Phase 8B report §34-43 for the full derivation and worked examples behind
//! every formula below.
use crate::coordinate_mapping::{DisplayGlobalRect, OverlayLocalRect};

#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum OverlayGeometryError {
    #[error("overlay configuration value is invalid: {0}")]
    InvalidConfig(String),
}

/// A presentation rectangle in the *same* space as Phase 8A's `OverlayLocalRect` (selected
/// display's own top-left origin, Y down, logical points) — just expanded by padding and clamped
/// to the overlay's own bounds. Never negative, never extends past `[0, overlay_width] ×
/// [0, overlay_height]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HighlightPresentationRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Expands `target` by `padding` on every side, then clips the result to the overlay's own local
/// bounds (`[0, overlay_width] × [0, overlay_height]` — the selected display's logical size).
///
/// `padding` is presentation-only configuration (`OverlayConfig::highlight_padding_points`) — it
/// never touches Phase 8A's `target_local_bounds` itself, only this derived rectangle.
pub fn compute_presentation_rect(
    target: &OverlayLocalRect,
    padding: f64,
    overlay_width: f64,
    overlay_height: f64,
) -> Result<HighlightPresentationRect, OverlayGeometryError> {
    if !padding.is_finite() || padding < 0.0 {
        return Err(OverlayGeometryError::InvalidConfig(format!("highlight_padding_points must be finite and >= 0, got {padding}")));
    }

    let expanded_x = target.x - padding;
    let expanded_y = target.y - padding;
    let expanded_right = target.x + target.width + padding;
    let expanded_bottom = target.y + target.height + padding;

    let clipped_x = expanded_x.max(0.0);
    let clipped_y = expanded_y.max(0.0);
    let clipped_right = expanded_right.min(overlay_width);
    let clipped_bottom = expanded_bottom.min(overlay_height);

    Ok(HighlightPresentationRect {
        x: clipped_x,
        y: clipped_y,
        width: (clipped_right - clipped_x).max(0.0),
        height: (clipped_bottom - clipped_y).max(0.0),
    })
}

/// A rectangle in **AppKit global coordinates**: origin at the bottom-left of the primary
/// display, Y increasing upward — the convention `NSWindow::setFrame`/`NSScreen::frame` use.
/// Deliberately a distinct type from `DisplayGlobalRect` (CG-global, top-left, Y-down) so the two
/// conventions can never be silently confused at a call site.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AppKitGlobalRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Converts a CoreGraphics-global rectangle (Phase 8A's `DisplayGlobalRect` — top-left origin, Y
/// down) into AppKit-global coordinates (bottom-left origin, Y up), the space
/// `NSWindow::setFrame` requires.
///
/// `main_display_height` is the **primary** display's own CG-global height (i.e.
/// `CGDisplayBounds(CGMainDisplayID()).size.height`) — CG's global origin `(0,0)` is defined as
/// the top-left of the primary display, so converting *any* CG-global Y into AppKit-global Y
/// requires knowing that one reference height.
///
/// Formula (see the Phase 8B report §34/§35 for the full worked-example derivation):
/// ```text
/// appkit.x = cg.x
/// appkit.y = main_display_height - (cg.y + cg.height)
/// ```
/// `cg.y + cg.height` is the rectangle's CG-global **bottom** edge (Y increases downward, so the
/// bottom edge has the larger Y). Subtracting that from `main_display_height` converts it into
/// the AppKit-global Y of that same edge, measured upward from the primary display's bottom —
/// which is exactly the bottom-left origin AppKit's own rect convention expects. X is identical
/// in both conventions (only Y differs), so `appkit.x = cg.x` directly, with no conversion.
pub fn cg_global_to_appkit_global(rect: &DisplayGlobalRect, main_display_height: f64) -> AppKitGlobalRect {
    AppKitGlobalRect { x: rect.x, y: main_display_height - (rect.y + rect.height), width: rect.width, height: rect.height }
}

/// Converts a Phase 8A/8B top-left/Y-down local rectangle (already relative to the overlay
/// window's own content area) into the local coordinate space of a **non-flipped** `NSView`
/// (bottom-left origin, Y up) — used because Phase 8B deliberately uses a plain, non-flipped
/// content view rather than a custom flipped `NSView` subclass (see the Phase 8B report §37 for
/// why: it avoids `objc2::define_class!` subclassing complexity for a one-shot native
/// implementation, at the cost of this one explicit, well-tested conversion).
///
/// Formula: `y_view = view_height - y_local - height_local` — the same "flip relative to a
/// reference height" shape as `cg_global_to_appkit_global`, just applied to the *view's own*
/// height instead of the primary display's height.
pub fn local_rect_to_nonflipped_view_rect(rect: &HighlightPresentationRect, view_height: f64) -> HighlightPresentationRect {
    HighlightPresentationRect { x: rect.x, y: view_height - rect.y - rect.height, width: rect.width, height: rect.height }
}

/// Phase 9G.R3: bounded inward glow depth for the shared-source edge overlay. Replaces the R2
/// fixed-width stroked-mask model (`edge_ring_mask_rect`, removed) entirely — the primary visible
/// effect is now four directional gradient layers whose depth this function controls, not a
/// stroke `lineWidth`.
///
/// Returns the smaller of `configured_depth` and `maximum_fraction` of the panel's *smaller*
/// dimension, so a normal-sized shared display/window (always far larger than the configured
/// depth) renders at the full configured depth, while a very small shared window can never have
/// its opposing edge glows fully overlap and tint the entire center.
pub fn edge_glow_effective_depth(panel_width: f64, panel_height: f64, configured_depth: f64, maximum_fraction: f64) -> f64 {
    let bound = panel_width.min(panel_height) * maximum_fraction;
    configured_depth.min(bound).max(0.0)
}

/// Which outer edge a directional glow layer belongs to — used to select both its bounded frame
/// (`edge_glow_frames`) and its inward gradient direction (`edge_glow_direction`).
///
/// Phase 9G.R3.1: `edge_macos` no longer calls into this R3 four-directional-gradient model — it
/// was replaced by the rounded-perimeter-band model (`edge_glow_perimeter_bands`) because a
/// rectangular per-edge gradient clipped to a rounded corner still fades along its own straight
/// axis, not along the corner's curved boundary normal (see `edge_macos`'s module docs for the
/// measured evidence). Kept here, with its own tests intact, purely as a deliberately-not-deleted
/// regression fixture for the frozen per-edge frame/direction math this phase's spec required
/// left unchanged — not part of the active render path, hence `#[allow(dead_code)]`.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeSide {
    Top,
    Bottom,
    Left,
    Right,
}

/// The four directional edge-glow layer frames (Phase 9G.R3), in the same bottom-left-origin,
/// Y-up local space the panel's non-flipped content view/layer already use (see
/// `local_rect_to_nonflipped_view_rect`'s docs for why this view is non-flipped).
///
/// Left/right span the panel's *full* height; top/bottom are inset by `depth` on each side so
/// every corner of the panel is covered by exactly one layer (the left or right one) — this is
/// the corner-overlap handling required by spec §10: rather than four full-length layers additively
/// brightening every corner, only one layer ever draws into a corner at all.
#[allow(dead_code)] // Phase 9G.R3.1: superseded by `edge_glow_perimeter_bands` — see `EdgeSide`'s doc comment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EdgeGlowFrames {
    pub top: HighlightPresentationRect,
    pub bottom: HighlightPresentationRect,
    pub left: HighlightPresentationRect,
    pub right: HighlightPresentationRect,
}

#[allow(dead_code)] // Phase 9G.R3.1: superseded by `edge_glow_perimeter_bands` — see `EdgeSide`'s doc comment.
pub fn edge_glow_frames(panel_width: f64, panel_height: f64, depth: f64) -> EdgeGlowFrames {
    let d = depth.max(0.0).min(panel_width.max(0.0)).min(panel_height.max(0.0));
    let inner_width = (panel_width - 2.0 * d).max(0.0);
    EdgeGlowFrames {
        top: HighlightPresentationRect { x: d, y: (panel_height - d).max(0.0), width: inner_width, height: d },
        bottom: HighlightPresentationRect { x: d, y: 0.0, width: inner_width, height: d },
        left: HighlightPresentationRect { x: 0.0, y: 0.0, width: d, height: panel_height },
        right: HighlightPresentationRect { x: (panel_width - d).max(0.0), y: 0.0, width: d, height: panel_height },
    }
}

/// A `CAGradientLayer`'s `startPoint`/`endPoint`, in the layer's own unit coordinate space
/// (`(0,0)` = bottom-left, `(1,1)` = top-right of the layer's own bounds — Apple's documented
/// "unit coordinate space" for gradient direction, independent of `geometryFlipped`).
#[allow(dead_code)] // Phase 9G.R3.1: superseded by `edge_glow_perimeter_bands` — see `EdgeSide`'s doc comment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GradientDirection {
    pub start: (f64, f64),
    pub end: (f64, f64),
}

/// The inward-fading direction for one edge's glow layer (Phase 9G.R3 — see spec §6). Each
/// layer's own frame (from `edge_glow_frames`) places its outer edge flush with the panel's
/// screen/window boundary and its inner edge `depth` points toward the center; the direction
/// below always starts at that layer's *outer* edge (full color/alpha) and ends at its *inner*
/// edge (transparent), regardless of which side of the panel the layer sits on.
#[allow(dead_code)] // Phase 9G.R3.1: superseded by `edge_glow_perimeter_bands` — see `EdgeSide`'s doc comment.
pub fn edge_glow_direction(side: EdgeSide) -> GradientDirection {
    match side {
        // The top layer's frame has its outer (screen-top) edge at local y=1 (the top of its own
        // bounds) and its inner edge at local y=0 — fade downward, from top to bottom.
        EdgeSide::Top => GradientDirection { start: (0.5, 1.0), end: (0.5, 0.0) },
        // The bottom layer's outer edge is at local y=0 (the bottom of its own bounds); fade
        // upward, toward the center.
        EdgeSide::Bottom => GradientDirection { start: (0.5, 0.0), end: (0.5, 1.0) },
        // The left layer's outer edge is at local x=0; fade rightward, toward the center.
        EdgeSide::Left => GradientDirection { start: (0.0, 0.5), end: (1.0, 0.5) },
        // The right layer's outer edge is at local x=1 (the right of its own bounds); fade
        // leftward, toward the center.
        EdgeSide::Right => GradientDirection { start: (1.0, 0.5), end: (0.0, 0.5) },
    }
}

/// Multi-stop opacity falloff for the inward edge glow (Phase 9G.R3, spec §8) — a plain two-stop
/// opaque→transparent gradient reads as a flat band breaking sharply into nothing; this five-stop
/// curve reads as ambient light fading inward. Locations are fractions of one glow layer's own
/// depth (`0.0` = the outer screen/window edge, `1.0` = the layer's inner edge, i.e. fully
/// transparent — the panel's actual center, beyond every layer's inner edge, is therefore never
/// touched by any layer at all).
pub const EDGE_GLOW_STOP_LOCATIONS: [f64; 5] = [0.0, 0.18, 0.42, 0.70, 1.0];

/// Alpha multipliers applied on top of each `EdgeMode`'s own base color alpha, at the
/// corresponding `EDGE_GLOW_STOP_LOCATIONS` index — strongest at the edge, zero at the inner edge.
pub const EDGE_GLOW_STOP_ALPHA_FACTORS: [f64; 5] = [1.00, 0.72, 0.40, 0.15, 0.00];

/// Phase 9G.R3.1: the bounded outer corner radius for the shared-surface edge glow's rounded
/// perimeter — an explicit *visual conformance policy*, not a value read from any native window
/// API (no such API exists; see the R3.1 audit). Applied uniformly to every shared surface
/// (window or display) per the product direction that most Mac surfaces, including built-in
/// displays, are themselves rounded — never a source-type-conditioned 0-for-display split.
///
/// Bounded the same shape as `edge_glow_effective_depth`: the smaller of `configured_radius` and
/// `maximum_fraction` of the panel's smaller dimension, additionally never exceeding half that
/// smaller dimension (the point at which a "rounded rectangle" degenerates into a capsule/circle)
/// — the same `.min(w/2).min(h/2)` clamp idiom `overlay::macos`'s target-highlight renderer
/// already uses inline (kept there; this is the edge overlay's own copy, deliberately not shared
/// code, matching the two systems' existing independence).
pub fn edge_glow_effective_corner_radius(panel_width: f64, panel_height: f64, configured_radius: f64, maximum_fraction: f64) -> f64 {
    let min_dim = panel_width.max(0.0).min(panel_height.max(0.0));
    let bound = (min_dim * maximum_fraction).min(min_dim / 2.0);
    configured_radius.max(0.0).min(bound).max(0.0)
}

/// Piecewise-linear interpolation of `EDGE_GLOW_STOP_ALPHA_FACTORS` over `EDGE_GLOW_STOP_LOCATIONS`
/// at an arbitrary `location` in `[0, 1]` (clamped) — the frozen R3 5-stop falloff, sampled
/// continuously rather than only at its own five knot points. `edge_glow_perimeter_bands` below
/// uses this so every band, at any inward inset, reads its alpha off the exact same accepted
/// curve `CAGradientLayer`'s own `locations`/`colors` arrays previously interpolated natively —
/// this function just does that same interpolation in Rust, once per band, up front.
pub fn edge_glow_alpha_factor_at(location: f64) -> f64 {
    let loc = location.clamp(0.0, 1.0);
    let locations = EDGE_GLOW_STOP_LOCATIONS;
    let alphas = EDGE_GLOW_STOP_ALPHA_FACTORS;
    if loc <= locations[0] {
        return alphas[0];
    }
    for i in 0..locations.len() - 1 {
        let (l0, l1) = (locations[i], locations[i + 1]);
        if loc <= l1 {
            let t = if l1 > l0 { (loc - l0) / (l1 - l0) } else { 0.0 };
            return alphas[i] + (alphas[i + 1] - alphas[i]) * t;
        }
    }
    *alphas.last().unwrap()
}

/// Phase 9G.R3.2: signed inward distance from a point to the rounded-rectangle outer boundary —
/// the analytic replacement for R3.1's `PerimeterBand` nested-ring model (removed; see this
/// module's R3.2 docs above `edge_glow_continuous_alpha_factor_at` for the proven root cause).
/// Positive when `(x, y)` is *inside* the rounded rect (the value is how far inward that point
/// sits from the nearest boundary point); negative when the point is outside the rounded
/// silhouette entirely (e.g. a literal corner pixel of the panel's bounding rectangle that falls
/// outside the rounded arc) — callers must treat negative distance as "never draw here", not as
/// "distance 0", or the panel's true square corners bleed glow past the rounded silhouette.
///
/// Standard rounded-box signed-distance formula (mirrored into the first quadrant relative to the
/// panel's own center, since a rounded rect is symmetric under both axes):
/// ```text
/// cx, cy = width/2, height/2
/// qx = |x - cx| - (cx - radius)
/// qy = |y - cy| - (cy - radius)
/// outside_len = length(max(qx, 0), max(qy, 0))
/// sdf = outside_len + min(max(qx, qy), 0) - radius   // negative inside, 0 on the boundary
/// inward_distance = -sdf
/// ```
/// Pure floating-point arithmetic only — never panics or produces `NaN` for finite inputs,
/// including zero/negative `panel_width`/`panel_height` (tested).
/// Floating-point rounding tolerance for the SDF's own exact-zero boundary case — e.g. a point
/// placed mathematically exactly on the corner arc (`outside_len == radius` in exact arithmetic)
/// can round to a few ULPs on either side of zero through `hypot`/subtraction, which would
/// otherwise flip a boundary sample between "fully bright" and "fully masked" depending on which
/// way the last bit rounded. Not a visual/product parameter — real raster samples are always
/// pixel-center offset by at least 0.5px from any exact geometric feature, so this tolerance can
/// never mask a pixel a real render pass would have drawn, only settle the true mathematical
/// zero-crossing consistently.
const EDGE_GLOW_BOUNDARY_EPSILON: f64 = 1e-6;

pub fn edge_glow_rounded_rect_inward_distance(x: f64, y: f64, panel_width: f64, panel_height: f64, outer_radius: f64) -> f64 {
    let (cx, cy) = (panel_width * 0.5, panel_height * 0.5);
    let r = outer_radius.max(0.0);
    let qx = (x - cx).abs() - (cx - r);
    let qy = (y - cy).abs() - (cy - r);
    let outside_len = qx.max(0.0).hypot(qy.max(0.0));
    let sdf = outside_len + qx.max(qy).min(0.0) - r;
    -sdf
}

/// Phase 9G.R3.2: the continuous per-point alpha multiplier — the direct replacement for
/// `PerimeterBand::alpha_factor`, now sampled at *any* point rather than only at 24 discrete ring
/// centerlines. Reuses the exact same frozen `edge_glow_alpha_factor_at` curve (spec §6: preserve
/// the accepted 5-stop falloff shape; only how densely it's sampled changes), so the visual
/// falloff character is identical to R3/R3.1 — what changes is that every one of a raster image's
/// pixels gets its own exact sample instead of 24 layers approximating it.
///
/// Returns `0.0` for any point outside the rounded silhouette (`inward_distance < 0`) — this is
/// the structural fix for the corner-bleed defect: R3.1's square-cornered inner bands (once
/// `corner_radius` hit its `max(..., 0)` floor) drew *rectangular* strokes whose miter-joined
/// corners extended coverage past the true rounded arc; a continuous per-pixel sample can simply
/// never draw there at all. Also returns `0.0` for `depth <= 0` (nothing to draw).
///
/// Not called by the production raster path (`edge_glow_location_field` inlines the same
/// distance/clamp logic directly for its whole-canvas loop) — kept `pub` as the directly-testable
/// single-point primitive the raster path's own tests prove pixel-for-pixel equivalent to, the
/// same "regression fixture, not dead code" posture this module already takes with
/// `edge_glow_frames`/`edge_glow_direction`.
#[allow(dead_code)]
pub fn edge_glow_continuous_alpha_factor_at(x: f64, y: f64, panel_width: f64, panel_height: f64, outer_radius: f64, depth: f64) -> f64 {
    if depth <= 0.0 {
        return 0.0;
    }
    let d = edge_glow_rounded_rect_inward_distance(x, y, panel_width, panel_height, outer_radius);
    if d < -EDGE_GLOW_BOUNDARY_EPSILON {
        return 0.0;
    }
    edge_glow_alpha_factor_at(d.max(0.0) / depth)
}

/// Phase 9G.R3.2: the continuous per-point straight (non-premultiplied) RGBA color — the direct
/// per-pixel equivalent of `edge_macos::band_stroke_color`, now evaluated at any point rather than
/// only at 24 ring centerlines. `edge_color`/`inner_color` are `base_colors_for(mode)`'s existing
/// frozen tone pair unchanged; RGB and the alpha *ceiling* both lerp by the same `location`
/// fraction the ring model used, multiplied by the continuous falloff — same formula, continuous
/// domain. Returns `(0, 0, 0, 0)` outside the rounded silhouette or beyond the effective depth.
///
/// Not called by the production raster path (`edge_glow_rgba_premultiplied_from_locations`
/// implements the equivalent per-pixel formula directly against a cached `locations` buffer, to
/// avoid recomputing the distance field on every mode/color change) — kept `pub` as the
/// directly-testable single-point primitive proven equivalent by this module's own tests, same
/// posture as `edge_glow_continuous_alpha_factor_at` above.
#[allow(dead_code)]
pub fn edge_glow_continuous_color_at(
    x: f64,
    y: f64,
    panel_width: f64,
    panel_height: f64,
    outer_radius: f64,
    depth: f64,
    edge_color: (f64, f64, f64, f64),
    inner_color: (f64, f64, f64, f64),
) -> (f64, f64, f64, f64) {
    if depth <= 0.0 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let d = edge_glow_rounded_rect_inward_distance(x, y, panel_width, panel_height, outer_radius);
    if d < -EDGE_GLOW_BOUNDARY_EPSILON {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let location = (d.max(0.0) / depth).clamp(0.0, 1.0);
    let r = lerp(edge_color.0, inner_color.0, location);
    let g = lerp(edge_color.1, inner_color.1, location);
    let b = lerp(edge_color.2, inner_color.2, location);
    let base_alpha = lerp(edge_color.3, inner_color.3, location);
    (r, g, b, base_alpha * edge_glow_alpha_factor_at(location))
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

/// Geometry inputs that determine the Phase 9G.R3.2 raster mask's *shape* — deliberately excludes
/// `EdgeMode`/color, so a cache keyed on this struct is reused unchanged across mode/state
/// transitions (spec §11: "mode color changes should reuse geometry/mask data") and only
/// invalidated when the panel's actual geometry moves. `canvas_px` is the small stretched-cap
/// source image's own side length in *physical* pixels (see `edge_glow_cap_canvas_px`), not the
/// real (possibly display-sized) panel's pixel dimensions — this is what keeps mask generation
/// cost and memory bounded regardless of how large the shared surface is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EdgeGlowMaskGeometryKey {
    pub canvas_px: usize,
    pub outer_radius_px: f64,
    pub depth_px: f64,
    pub backing_scale: f64,
}

/// The small stretched-cap source canvas's side length in physical pixels for given effective
/// (already panel-size-bounded) radius/depth in *points* and a window's `backingScaleFactor`
/// (spec §10: mask generation must operate in physical pixels, not logical points, so a 2x/3x
/// backing scale never stretches a 1x bitmap blurry). `+1` guarantees an odd side length so there
/// is always a single well-defined center row/column for `contentsCenter` to stretch — the
/// straight-edge falloff is invariant along an edge's own length (see
/// `edge_glow_rounded_rect_inward_distance`'s docs), so stretching that one center pixel across
/// the real panel's much larger straight runs is exact, not an approximation. Never smaller than
/// 3 (a degenerate 0/1-wide canvas would leave no room for antialiasing at the boundary).
pub fn edge_glow_cap_canvas_px(outer_radius_points: f64, depth_points: f64, backing_scale: f64) -> usize {
    let scale = if backing_scale.is_finite() && backing_scale > 0.0 { backing_scale } else { 1.0 };
    let margin_px = ((outer_radius_points.max(0.0) + depth_points.max(0.0)) * scale).ceil();
    let side = (2.0 * margin_px + 1.0) as usize;
    side.max(3)
}

/// Builds the Phase 9G.R3.2 continuous location field for the small square cap canvas — one
/// `f32` per pixel, `NaN` for any pixel outside the rounded silhouette (never drawn; see
/// `edge_glow_continuous_alpha_factor_at`'s docs on why negative distance must not be treated as
/// location 0), otherwise the same `[0, 1]` fraction `edge_glow_alpha_factor_at` samples. Pure
/// geometry only — no color, so this is exactly the data a mode-independent cache reuses
/// (`EdgeGlowMaskGeometryKey`). The canvas is always treated as its own `canvas_px x canvas_px`
/// square panel using the *real* panel's `outer_radius_px`/`depth_px` — valid because
/// `canvas_px = 2*(radius+depth)+1` is exactly large enough that the canvas's own single center
/// pixel sits at least `radius + depth` from every one of its four corners, so no corner's
/// falloff ever contaminates another's (proven by `cap_canvas_corners_are_independent` below).
pub fn edge_glow_location_field(canvas_px: usize, outer_radius_px: f64, depth_px: f64) -> Vec<f32> {
    if canvas_px == 0 {
        return Vec::new();
    }
    let dim = canvas_px as f64;
    let mut out = Vec::with_capacity(canvas_px * canvas_px);
    for row in 0..canvas_px {
        for col in 0..canvas_px {
            let x = col as f64 + 0.5;
            let y = row as f64 + 0.5;
            let d = edge_glow_rounded_rect_inward_distance(x, y, dim, dim, outer_radius_px);
            if depth_px <= 0.0 || d < -EDGE_GLOW_BOUNDARY_EPSILON {
                out.push(f32::NAN);
            } else {
                out.push(((d.max(0.0) / depth_px).clamp(0.0, 1.0)) as f32);
            }
        }
    }
    out
}

/// Phase 9G.R3.2: the cheap "color pass" — turns a cached, mode-independent `locations` field
/// (from `edge_glow_location_field`) into a premultiplied-alpha RGBA8 buffer for one specific
/// mode's tone pair, without recomputing any distance-field geometry (spec §11: mode/state color
/// changes must reuse geometry/mask data). Byte layout is `[R, G, B, A]` repeating, row-major,
/// tightly packed (`canvas_px * 4` bytes per row) — matches `kCGBitmapByteOrder32Big |
/// kCGImageAlphaPremultipliedLast` the native bridge creates the `CGImage` with.
pub fn edge_glow_rgba_premultiplied_from_locations(
    locations: &[f32],
    edge_color: (f64, f64, f64, f64),
    inner_color: (f64, f64, f64, f64),
) -> Vec<u8> {
    let mut out = Vec::with_capacity(locations.len() * 4);
    for &loc in locations {
        if loc.is_nan() {
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        let location = (loc as f64).clamp(0.0, 1.0);
        let r = lerp(edge_color.0, inner_color.0, location);
        let g = lerp(edge_color.1, inner_color.1, location);
        let b = lerp(edge_color.2, inner_color.2, location);
        let base_alpha = lerp(edge_color.3, inner_color.3, location);
        let a = (base_alpha * edge_glow_alpha_factor_at(location)).clamp(0.0, 1.0);
        let to_byte = |channel: f64| ((channel.clamp(0.0, 1.0) * a) * 255.0).round() as u8;
        out.push(to_byte(r));
        out.push(to_byte(g));
        out.push(to_byte(b));
        out.push((a * 255.0).round() as u8);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(x: f64, y: f64, w: f64, h: f64) -> OverlayLocalRect {
        OverlayLocalRect::new(x, y, w, h).unwrap()
    }

    // ---- presentation rect: padding + clipping ----

    #[test]
    fn center_target_with_padding() {
        let r = compute_presentation_rect(&local(100.0, 100.0, 200.0, 50.0), 8.0, 1920.0, 1080.0).unwrap();
        assert_eq!(r, HighlightPresentationRect { x: 92.0, y: 92.0, width: 216.0, height: 66.0 });
    }

    #[test]
    fn zero_padding_is_identity() {
        let r = compute_presentation_rect(&local(100.0, 100.0, 200.0, 50.0), 0.0, 1920.0, 1080.0).unwrap();
        assert_eq!(r, HighlightPresentationRect { x: 100.0, y: 100.0, width: 200.0, height: 50.0 });
    }

    #[test]
    fn negative_padding_is_rejected() {
        assert!(matches!(compute_presentation_rect(&local(0.0, 0.0, 10.0, 10.0), -1.0, 100.0, 100.0), Err(OverlayGeometryError::InvalidConfig(_))));
    }

    #[test]
    fn non_finite_padding_is_rejected() {
        assert!(matches!(compute_presentation_rect(&local(0.0, 0.0, 10.0, 10.0), f64::NAN, 100.0, 100.0), Err(OverlayGeometryError::InvalidConfig(_))));
        assert!(matches!(compute_presentation_rect(&local(0.0, 0.0, 10.0, 10.0), f64::INFINITY, 100.0, 100.0), Err(OverlayGeometryError::InvalidConfig(_))));
    }

    #[test]
    fn left_edge_clipping() {
        let r = compute_presentation_rect(&local(2.0, 100.0, 50.0, 50.0), 8.0, 1920.0, 1080.0).unwrap();
        assert_eq!(r.x, 0.0, "left padding must clip at the overlay origin, never go negative");
        assert_eq!(r.width, 60.0); // right edge = 2+50+8=60, left clipped to 0 -> width 60
    }

    #[test]
    fn top_edge_clipping() {
        let r = compute_presentation_rect(&local(100.0, 3.0, 50.0, 50.0), 8.0, 1920.0, 1080.0).unwrap();
        assert_eq!(r.y, 0.0);
        assert_eq!(r.height, 61.0);
    }

    #[test]
    fn right_edge_clipping() {
        let r = compute_presentation_rect(&local(1900.0, 100.0, 50.0, 50.0), 8.0, 1920.0, 1080.0).unwrap();
        assert_eq!(r.x, 1892.0);
        assert_eq!(r.x + r.width, 1920.0, "must clip exactly at overlay_width, never exceed it");
    }

    #[test]
    fn bottom_edge_clipping() {
        let r = compute_presentation_rect(&local(100.0, 1060.0, 50.0, 50.0), 8.0, 1920.0, 1080.0).unwrap();
        assert_eq!(r.y + r.height, 1080.0);
    }

    #[test]
    fn top_left_corner_clipping() {
        let r = compute_presentation_rect(&local(2.0, 2.0, 20.0, 20.0), 8.0, 1920.0, 1080.0).unwrap();
        assert_eq!((r.x, r.y), (0.0, 0.0));
    }

    #[test]
    fn bottom_right_corner_clipping() {
        let r = compute_presentation_rect(&local(1900.0, 1060.0, 20.0, 20.0), 8.0, 1920.0, 1080.0).unwrap();
        assert_eq!((r.x + r.width, r.y + r.height), (1920.0, 1080.0));
    }

    #[test]
    fn full_display_target_is_not_rejected() {
        let r = compute_presentation_rect(&local(0.0, 0.0, 1920.0, 1080.0), 8.0, 1920.0, 1080.0).unwrap();
        assert_eq!(r, HighlightPresentationRect { x: 0.0, y: 0.0, width: 1920.0, height: 1080.0 });
    }

    #[test]
    fn tiny_target() {
        let r = compute_presentation_rect(&local(500.0, 500.0, 1.0, 1.0), 4.0, 1920.0, 1080.0).unwrap();
        assert_eq!(r, HighlightPresentationRect { x: 496.0, y: 496.0, width: 9.0, height: 9.0 });
    }

    #[test]
    fn fractional_coordinates_preserved() {
        let r = compute_presentation_rect(&local(100.5, 200.25, 50.5, 20.75), 2.5, 1920.0, 1080.0).unwrap();
        assert_eq!(r, HighlightPresentationRect { x: 98.0, y: 197.75, width: 55.5, height: 25.75 });
    }

    #[test]
    fn result_never_has_negative_size() {
        // A target already fully outside the overlay bounds (shouldn't happen given Phase 8A's
        // own clipping, but this function must still be robust to it).
        let r = compute_presentation_rect(&local(-500.0, -500.0, 10.0, 10.0), 0.0, 1920.0, 1080.0).unwrap();
        assert!(r.width >= 0.0 && r.height >= 0.0);
    }

    // ---- CG-global -> AppKit-global conversion ----

    #[test]
    fn primary_display_maps_to_itself() {
        let cg = DisplayGlobalRect::new(0.0, 0.0, 1512.0, 982.0).unwrap();
        let appkit = cg_global_to_appkit_global(&cg, 982.0);
        assert_eq!(appkit, AppKitGlobalRect { x: 0.0, y: 0.0, width: 1512.0, height: 982.0 });
    }

    #[test]
    fn display_left_of_primary() {
        let cg = DisplayGlobalRect::new(-1920.0, 0.0, 1920.0, 1080.0).unwrap();
        let appkit = cg_global_to_appkit_global(&cg, 982.0);
        // Same height as primary in this example -> same AppKit y (0), x unchanged.
        assert_eq!(appkit.x, -1920.0);
        assert_eq!(appkit.y, 982.0 - 1080.0);
    }

    #[test]
    fn display_right_of_primary() {
        let cg = DisplayGlobalRect::new(1512.0, 0.0, 1920.0, 1080.0).unwrap();
        let appkit = cg_global_to_appkit_global(&cg, 982.0);
        assert_eq!(appkit.x, 1512.0);
    }

    #[test]
    fn display_above_primary_cg_negative_y_becomes_larger_appkit_y() {
        // CG "above" = negative Y (Y-down convention); must map to a *larger* AppKit Y (Y-up).
        let cg = DisplayGlobalRect::new(0.0, -1080.0, 1920.0, 1080.0).unwrap();
        let appkit = cg_global_to_appkit_global(&cg, 982.0);
        assert_eq!(appkit.y, 982.0, "a display directly above the primary must sit exactly at the primary's own top edge in AppKit space");
    }

    #[test]
    fn display_below_primary_cg_positive_y_becomes_negative_appkit_y() {
        let cg = DisplayGlobalRect::new(0.0, 982.0, 1920.0, 1080.0).unwrap();
        let appkit = cg_global_to_appkit_global(&cg, 982.0);
        assert_eq!(appkit.y, -1080.0);
    }

    #[test]
    fn negative_x_is_preserved_unchanged() {
        let cg = DisplayGlobalRect::new(-1920.0, -200.0, 1920.0, 1080.0).unwrap();
        let appkit = cg_global_to_appkit_global(&cg, 982.0);
        assert_eq!(appkit.x, -1920.0, "X is identical in both conventions, never transformed");
    }

    #[test]
    fn negative_y_display_mixed_arrangement() {
        let cg = DisplayGlobalRect::new(500.0, -300.0, 800.0, 600.0).unwrap();
        let appkit = cg_global_to_appkit_global(&cg, 982.0);
        assert_eq!(appkit.y, 982.0 - (-300.0 + 600.0));
    }

    #[test]
    fn main_display_non_zero_dimensions_used_directly() {
        let cg = DisplayGlobalRect::new(0.0, 0.0, 3024.0, 1964.0).unwrap();
        let appkit = cg_global_to_appkit_global(&cg, 1964.0);
        assert_eq!(appkit, AppKitGlobalRect { x: 0.0, y: 0.0, width: 3024.0, height: 1964.0 });
    }

    #[test]
    fn conversion_never_multiplies_by_a_scale_factor() {
        // Same rect, converted twice with the same main_display_height, must be byte-identical —
        // there is no scale_factor parameter anywhere in this function's signature at all.
        let cg = DisplayGlobalRect::new(10.0, 20.0, 300.0, 400.0).unwrap();
        let a = cg_global_to_appkit_global(&cg, 982.0);
        let b = cg_global_to_appkit_global(&cg, 982.0);
        assert_eq!(a, b);
        assert_eq!(a.width, 300.0);
        assert_eq!(a.height, 400.0);
    }

    // ---- view-local (non-flipped) conversion ----

    #[test]
    fn view_local_conversion_flips_y_relative_to_view_height() {
        let r = HighlightPresentationRect { x: 10.0, y: 20.0, width: 100.0, height: 50.0 };
        let flipped = local_rect_to_nonflipped_view_rect(&r, 982.0);
        assert_eq!(flipped, HighlightPresentationRect { x: 10.0, y: 982.0 - 20.0 - 50.0, width: 100.0, height: 50.0 });
    }

    #[test]
    fn view_local_conversion_preserves_width_and_height() {
        let r = HighlightPresentationRect { x: 0.0, y: 0.0, width: 1920.0, height: 1080.0 };
        let flipped = local_rect_to_nonflipped_view_rect(&r, 1080.0);
        assert_eq!(flipped.width, 1920.0);
        assert_eq!(flipped.height, 1080.0);
    }

    // ---- edge glow: effective depth (Phase 9G.R3, TEST 1/2) ----

    #[test]
    fn edge_glow_effective_depth_uses_configured_depth_for_a_normal_sized_surface() {
        // A real shared display/window is always far larger than the configured depth, so the
        // fraction-of-min-dimension bound never actually binds.
        let d = edge_glow_effective_depth(1920.0, 1080.0, 32.0, 0.35);
        assert_eq!(d, 32.0);
    }

    #[test]
    fn edge_glow_effective_depth_is_bounded_for_a_very_small_surface() {
        // A 40x40 surface's smaller dimension is 40; 0.35 * 40 = 14, well under the 32pt default.
        let d = edge_glow_effective_depth(40.0, 40.0, 32.0, 0.35);
        assert_eq!(d, 14.0);
        assert!(d < 32.0);
    }

    #[test]
    fn edge_glow_effective_depth_never_exceeds_configured_depth() {
        let d = edge_glow_effective_depth(10_000.0, 10_000.0, 32.0, 0.35);
        assert_eq!(d, 32.0, "an enormous surface must not scale depth up past what was configured");
    }

    // ---- edge glow: per-side bounded frames (Phase 9G.R3, TEST 3-6) ----

    #[test]
    fn top_edge_frame_occupies_only_the_top_glow_region() {
        let f = edge_glow_frames(1920.0, 1080.0, 32.0);
        assert_eq!(f.top, HighlightPresentationRect { x: 32.0, y: 1048.0, width: 1856.0, height: 32.0 });
        assert_eq!(f.top.y + f.top.height, 1080.0, "the top layer's outer edge must be flush with the panel's own top edge");
    }

    #[test]
    fn bottom_edge_frame_occupies_only_the_bottom_glow_region() {
        let f = edge_glow_frames(1920.0, 1080.0, 32.0);
        assert_eq!(f.bottom, HighlightPresentationRect { x: 32.0, y: 0.0, width: 1856.0, height: 32.0 });
        assert_eq!(f.bottom.y, 0.0, "the bottom layer's outer edge must be flush with the panel's own bottom edge");
    }

    #[test]
    fn left_edge_frame_occupies_only_the_left_glow_region() {
        let f = edge_glow_frames(1920.0, 1080.0, 32.0);
        assert_eq!(f.left, HighlightPresentationRect { x: 0.0, y: 0.0, width: 32.0, height: 1080.0 });
        assert_eq!(f.left.height, 1080.0, "left/right span the panel's full height so every corner is covered exactly once");
    }

    #[test]
    fn right_edge_frame_occupies_only_the_right_glow_region() {
        let f = edge_glow_frames(1920.0, 1080.0, 32.0);
        assert_eq!(f.right, HighlightPresentationRect { x: 1888.0, y: 0.0, width: 32.0, height: 1080.0 });
        assert_eq!(f.right.x + f.right.width, 1920.0, "the right layer's outer edge must be flush with the panel's own right edge");
    }

    #[test]
    fn top_and_bottom_frames_never_overlap_left_or_right_frames() {
        // The corner-overlap handling itself: top/bottom are inset by depth on both sides, so
        // no pixel is ever covered by more than one of the four layers.
        let f = edge_glow_frames(1920.0, 1080.0, 32.0);
        assert_eq!(f.top.x, f.left.width);
        assert_eq!(f.top.x + f.top.width, f.right.x);
        assert_eq!(f.bottom.x, f.left.width);
        assert_eq!(f.bottom.x + f.bottom.width, f.right.x);
    }

    // ---- edge glow: gradient direction fades inward (Phase 9G.R3, TEST 7-10) ----

    #[test]
    fn top_gradient_direction_fades_inward() {
        let dir = edge_glow_direction(EdgeSide::Top);
        assert_eq!(dir, GradientDirection { start: (0.5, 1.0), end: (0.5, 0.0) }, "top must start at its own outer (top) edge and fade downward");
    }

    #[test]
    fn bottom_gradient_direction_fades_inward() {
        let dir = edge_glow_direction(EdgeSide::Bottom);
        assert_eq!(dir, GradientDirection { start: (0.5, 0.0), end: (0.5, 1.0) }, "bottom must start at its own outer (bottom) edge and fade upward");
    }

    #[test]
    fn left_gradient_direction_fades_inward() {
        let dir = edge_glow_direction(EdgeSide::Left);
        assert_eq!(dir, GradientDirection { start: (0.0, 0.5), end: (1.0, 0.5) }, "left must start at its own outer (left) edge and fade rightward");
    }

    #[test]
    fn right_gradient_direction_fades_inward() {
        let dir = edge_glow_direction(EdgeSide::Right);
        assert_eq!(dir, GradientDirection { start: (1.0, 0.5), end: (0.0, 0.5) }, "right must start at its own outer (right) edge and fade leftward");
    }

    // ---- edge glow: gradient stops (Phase 9G.R3, TEST 11-12) ----

    #[test]
    fn gradient_stops_end_at_zero_alpha_transparent_interior() {
        assert_eq!(*EDGE_GLOW_STOP_ALPHA_FACTORS.last().unwrap(), 0.0);
        assert_eq!(EDGE_GLOW_STOP_LOCATIONS.last(), Some(&1.0), "the fully-transparent stop must sit at the layer's own inner edge");
    }

    #[test]
    fn gradient_locations_are_monotonically_increasing() {
        for pair in EDGE_GLOW_STOP_LOCATIONS.windows(2) {
            assert!(pair[0] < pair[1], "locations must be strictly increasing: {pair:?}");
        }
    }

    // ---- edge glow: geometry is a pure function of panel size (Phase 9G.R3, TEST 13) ----

    #[test]
    fn edge_glow_geometry_is_deterministic_and_mode_independent() {
        // `edge_glow_frames`/`edge_glow_direction` take no `EdgeMode` parameter at all — a mode
        // transition (Connecting -> Speaking, etc.) only ever changes colors upstream in
        // `edge_macos::colors_for`, never this geometry. Calling twice with identical panel
        // dimensions (as every mode-only `show()` re-invocation does) must be byte-identical.
        let a = edge_glow_frames(1920.0, 1080.0, 32.0);
        let b = edge_glow_frames(1920.0, 1080.0, 32.0);
        assert_eq!(a, b);
    }

    // ---- edge glow: effective corner radius (Phase 9G.R3.1) ----

    #[test]
    fn effective_corner_radius_uses_configured_radius_for_a_normal_sized_surface() {
        let r = edge_glow_effective_corner_radius(1920.0, 1080.0, 12.0, 0.35);
        assert_eq!(r, 12.0);
    }

    #[test]
    fn effective_corner_radius_is_bounded_for_a_very_small_surface() {
        // A 40x40 surface's smaller dimension is 40; 0.35 * 40 = 14, still above the configured
        // 12pt, so the fraction bound doesn't itself bind here (the half-dimension bound below
        // covers the case where it would).
        let r = edge_glow_effective_corner_radius(40.0, 40.0, 12.0, 0.35);
        assert_eq!(r, 12.0);
    }

    #[test]
    fn effective_corner_radius_is_zero_for_a_zero_width_surface() {
        let r = edge_glow_effective_corner_radius(0.0, 1080.0, 12.0, 0.35);
        assert_eq!(r, 0.0);
    }

    #[test]
    fn effective_corner_radius_is_zero_for_a_zero_height_surface() {
        let r = edge_glow_effective_corner_radius(1920.0, 0.0, 12.0, 0.35);
        assert_eq!(r, 0.0);
    }

    #[test]
    fn effective_corner_radius_never_exceeds_half_the_smaller_width() {
        // A 10x1000 sliver: half of the smaller dimension (10) is 5, well under the configured
        // 12pt and under 0.35 * 10 = 3.5 too — the half-dimension bound is the tighter of the two
        // only once the fraction bound itself is loose; here the fraction bound (3.5) already
        // binds tighter than half-width (5), so assert against whichever is smaller.
        let r = edge_glow_effective_corner_radius(10.0, 1000.0, 12.0, 0.35);
        assert!(r <= 5.0, "must never exceed half the smaller dimension (5.0), got {r}");
        assert!(r <= 10.0 * 0.35, "must never exceed the configured fraction bound, got {r}");
    }

    #[test]
    fn effective_corner_radius_never_exceeds_half_the_smaller_height() {
        let r = edge_glow_effective_corner_radius(1000.0, 10.0, 12.0, 0.35);
        assert!(r <= 5.0, "must never exceed half the smaller dimension (5.0), got {r}");
    }

    #[test]
    fn effective_corner_radius_never_exceeds_configured_radius() {
        let r = edge_glow_effective_corner_radius(10_000.0, 10_000.0, 12.0, 0.35);
        assert_eq!(r, 12.0, "an enormous surface must not scale the radius up past what was configured");
    }

    #[test]
    fn effective_corner_radius_is_deterministic() {
        let a = edge_glow_effective_corner_radius(1512.0, 982.0, 12.0, 0.35);
        let b = edge_glow_effective_corner_radius(1512.0, 982.0, 12.0, 0.35);
        assert_eq!(a, b);
    }

    #[test]
    fn effective_corner_radius_never_negative() {
        assert!(edge_glow_effective_corner_radius(0.0, 0.0, 12.0, 0.35) >= 0.0);
        assert!(edge_glow_effective_corner_radius(-5.0, -5.0, 12.0, 0.35) >= 0.0);
    }

    #[test]
    fn corner_radius_calculation_does_not_alter_glow_depth_calculation() {
        // The two policies are independent pure functions of the same panel size — computing one
        // must never perturb the other's own result (spec TEST 8).
        let depth_before = edge_glow_effective_depth(1920.0, 1080.0, 32.0, 0.35);
        let _ = edge_glow_effective_corner_radius(1920.0, 1080.0, 12.0, 0.35);
        let depth_after = edge_glow_effective_depth(1920.0, 1080.0, 32.0, 0.35);
        assert_eq!(depth_before, depth_after);
    }

    #[test]
    fn corner_radius_policy_applies_uniformly_regardless_of_surface_kind() {
        // Phase 9G.R3.1 (product direction): most Mac surfaces — windows *and* built-in displays
        // — are themselves rounded, so the radius policy is adaptive-by-size only, never
        // conditioned on a window-vs-display source type. A "window-shaped" surface and a
        // "display-shaped" surface of comparable size both receive the same non-zero radius.
        let window_like = edge_glow_effective_corner_radius(900.0, 640.0, 12.0, 0.35);
        let display_like = edge_glow_effective_corner_radius(1920.0, 1080.0, 12.0, 0.35);
        assert_eq!(window_like, 12.0);
        assert_eq!(display_like, 12.0);
        assert_eq!(window_like, display_like, "the same size-adaptive policy must apply to both surface kinds");
    }

    // ---- edge glow: continuous alpha-factor sampling (Phase 9G.R3.1) ----

    #[test]
    fn alpha_factor_matches_the_frozen_profile_at_every_knot() {
        for (loc, alpha) in EDGE_GLOW_STOP_LOCATIONS.iter().zip(EDGE_GLOW_STOP_ALPHA_FACTORS.iter()) {
            assert!((edge_glow_alpha_factor_at(*loc) - *alpha).abs() < 1e-9, "location {loc} must sample exactly {alpha}");
        }
    }

    #[test]
    fn alpha_factor_interpolates_between_knots() {
        // Halfway between the first two knots (0.0 -> 0.18), expect the midpoint of 1.00 -> 0.72.
        let a = edge_glow_alpha_factor_at(0.09);
        assert!((a - 0.86).abs() < 1e-9, "expected 0.86, got {a}");
    }

    #[test]
    fn alpha_factor_reaches_zero_at_the_inner_edge() {
        assert_eq!(edge_glow_alpha_factor_at(1.0), 0.0);
    }

    #[test]
    fn alpha_factor_clamps_out_of_range_locations() {
        assert_eq!(edge_glow_alpha_factor_at(-1.0), edge_glow_alpha_factor_at(0.0));
        assert_eq!(edge_glow_alpha_factor_at(2.0), edge_glow_alpha_factor_at(1.0));
    }

    // ---- edge glow: continuous rounded-rect distance field (Phase 9G.R3.2) ----
    //
    // Replaces the R3.1 `PerimeterBand`/`edge_glow_perimeter_bands` nested-ring model entirely.
    // R3.1's own tests (`perimeter_bands_inner_radius_decreases_consistently_with_inset_depth`)
    // *proved* that 15 of 24 bands hit `corner_radius == 0` (plain rectangles) at the accepted
    // depth/radius — the root cause of the real-device-observed brighter corner blobs (their
    // sharp miter joins overlap on the diagonal) and visible ring boundaries (24 discrete
    // antialiased strokes composited independently, not a true continuous gradient). Every
    // invariant those tests proved is preserved below, now proved against the continuous
    // per-point sampler instead of per-band centerlines: monotonic falloff, no-negative-distance,
    // corner/straight equivalence, all-four-corner ownership, tiny/degenerate-surface safety,
    // determinism, and mode-independence of geometry. The `location`/`alpha_factor` *shape*
    // itself is untouched — `edge_glow_alpha_factor_at` (tested above) is reused verbatim.

    #[test]
    fn inward_distance_is_zero_on_the_boundary_of_a_square_corner() {
        // At outer_radius = 0 (a plain rectangle), the corner point itself sits exactly on the
        // boundary.
        let d = edge_glow_rounded_rect_inward_distance(0.0, 0.0, 100.0, 100.0, 0.0);
        assert!(d.abs() < 1e-9, "expected ~0 at a square corner, got {d}");
    }

    #[test]
    fn inward_distance_is_positive_at_the_center() {
        let d = edge_glow_rounded_rect_inward_distance(50.0, 50.0, 100.0, 100.0, 12.0);
        assert!((d - 50.0).abs() < 1e-9, "center of a 100x100 panel must be 50 inward, got {d}");
    }

    #[test]
    fn inward_distance_matches_straight_edge_perpendicular_distance() {
        // Far from any corner, inward distance reduces to plain perpendicular distance from the
        // nearest straight edge.
        let d = edge_glow_rounded_rect_inward_distance(960.0, 10.0, 1920.0, 1080.0, 12.0);
        assert!((d - 10.0).abs() < 1e-9, "expected 10 (distance from the top edge), got {d}");
    }

    #[test]
    fn inward_distance_is_zero_exactly_on_a_rounded_corner_arc() {
        // A point exactly on the rounded corner arc (radius 12, centered 12 in from each edge)
        // must sit at distance 0, same as a point on a straight edge.
        let r: f64 = 12.0;
        let arc_center = (12.0, 12.0);
        let x = arc_center.0 - r * std::f64::consts::FRAC_1_SQRT_2;
        let y = arc_center.1 - r * std::f64::consts::FRAC_1_SQRT_2;
        let d = edge_glow_rounded_rect_inward_distance(x, y, 1920.0, 1080.0, r);
        assert!(d.abs() < 1e-6, "expected ~0 exactly on the corner arc, got {d}");
    }

    #[test]
    fn inward_distance_is_negative_outside_the_rounded_silhouette() {
        // The literal corner pixel (0,0) of a panel with a non-zero radius sits outside the
        // rounded silhouette entirely — this is the exact defect R3.1 got wrong (its degenerate
        // square-cornered bands drew here at full alpha).
        let d = edge_glow_rounded_rect_inward_distance(0.0, 0.0, 1920.0, 1080.0, 12.0);
        assert!(d < 0.0, "the true square corner outside a rounded silhouette must be negative, got {d}");
    }

    #[test]
    fn inward_distance_safe_for_zero_width_or_height() {
        assert!(edge_glow_rounded_rect_inward_distance(0.0, 0.0, 0.0, 100.0, 12.0).is_finite());
        assert!(edge_glow_rounded_rect_inward_distance(0.0, 0.0, 100.0, 0.0, 12.0).is_finite());
        assert!(edge_glow_rounded_rect_inward_distance(0.0, 0.0, 0.0, 0.0, 12.0).is_finite());
    }

    #[test]
    fn inward_distance_safe_for_oversized_radius() {
        // Radius larger than half the panel's smaller dimension — callers are expected to
        // pre-clamp via `edge_glow_effective_corner_radius`, but the raw SDF math itself must
        // never panic or produce NaN even if given one anyway.
        let d = edge_glow_rounded_rect_inward_distance(50.0, 50.0, 100.0, 100.0, 500.0);
        assert!(d.is_finite());
    }

    // ---- edge glow: continuous alpha (Phase 9G.R3.2) ----

    #[test]
    fn continuous_alpha_is_strongest_at_the_boundary() {
        let a = edge_glow_continuous_alpha_factor_at(960.0, 0.0, 1920.0, 1080.0, 12.0, 32.0);
        assert!((a - 1.0).abs() < 1e-9, "expected full alpha at distance 0, got {a}");
    }

    #[test]
    fn continuous_alpha_is_zero_outside_the_rounded_silhouette() {
        // TEST (regression for the R3.1 corner-bleed defect): a point outside the rounded
        // silhouette must be alpha 0, never alpha 1 (which the naive `clamp(0,1)` on a negative
        // location would incorrectly produce).
        let a = edge_glow_continuous_alpha_factor_at(0.0, 0.0, 1920.0, 1080.0, 12.0, 32.0);
        assert_eq!(a, 0.0, "outside the rounded silhouette must never glow, got {a}");
    }

    #[test]
    fn continuous_alpha_decreases_monotonically_inward_on_a_straight_edge() {
        let mut prev = f64::INFINITY;
        for i in 0..=200 {
            let inset = 32.0 * (i as f64 / 200.0);
            let a = edge_glow_continuous_alpha_factor_at(960.0, inset, 1920.0, 1080.0, 12.0, 32.0);
            assert!(a <= prev + 1e-12, "alpha must never increase moving inward: prev={prev} now={a} at inset={inset}");
            prev = a;
        }
    }

    #[test]
    fn continuous_alpha_decreases_monotonically_inward_through_a_corner() {
        // Walk inward along the exact 45-degree corner bisector — same monotonic requirement, now
        // through curved geometry instead of a straight edge.
        let (cx, cy) = (12.0, 12.0); // corner arc center for outer_radius=12
        let mut prev = f64::INFINITY;
        for i in 0..=200 {
            let d = 32.0 * (i as f64 / 200.0);
            let offset = (12.0 - d) * std::f64::consts::FRAC_1_SQRT_2;
            let x = cx - offset;
            let y = cy - offset;
            let a = edge_glow_continuous_alpha_factor_at(x, y, 1920.0, 1080.0, 12.0, 32.0);
            assert!(a <= prev + 1e-12, "alpha must never increase moving inward through the corner: prev={prev} now={a}");
            prev = a;
        }
    }

    #[test]
    fn continuous_alpha_reaches_zero_at_effective_depth_and_stays_zero_beyond() {
        let at_depth = edge_glow_continuous_alpha_factor_at(960.0, 32.0, 1920.0, 1080.0, 12.0, 32.0);
        assert!(at_depth < 1e-9, "expected ~0 exactly at the effective depth, got {at_depth}");
        let beyond = edge_glow_continuous_alpha_factor_at(960.0, 200.0, 1920.0, 1080.0, 12.0, 32.0);
        assert_eq!(beyond, 0.0, "must remain exactly 0 well beyond the effective depth");
    }

    #[test]
    fn continuous_alpha_is_zero_for_non_positive_depth() {
        assert_eq!(edge_glow_continuous_alpha_factor_at(960.0, 0.0, 1920.0, 1080.0, 12.0, 0.0), 0.0);
        assert_eq!(edge_glow_continuous_alpha_factor_at(960.0, 0.0, 1920.0, 1080.0, 12.0, -5.0), 0.0);
    }

    #[test]
    fn continuous_alpha_is_deterministic() {
        let a = edge_glow_continuous_alpha_factor_at(960.0, 10.0, 1920.0, 1080.0, 12.0, 32.0);
        let b = edge_glow_continuous_alpha_factor_at(960.0, 10.0, 1920.0, 1080.0, 12.0, 32.0);
        assert_eq!(a, b);
    }

    #[test]
    fn continuous_alpha_has_no_discrete_plateaus_between_knots() {
        // TEST: proves there is no renderer-induced constant-alpha "step" anywhere in (0, 1) other
        // than what the frozen 5-knot profile itself mathematically defines (a piecewise-linear
        // curve between distinct alpha values has no zero-slope segment at all) — the exact defect
        // the R3.1 24-band model had (each of its 24 rings *was* a visible constant-alpha plateau
        // across its own width). Consecutive fine-grained samples must differ by roughly the same
        // small increment, never jump then hold flat.
        let samples: Vec<f64> = (0..=1000).map(|i| edge_glow_continuous_alpha_factor_at(960.0, 32.0 * (i as f64 / 1000.0), 1920.0, 1080.0, 12.0, 32.0)).collect();
        let mut flat_run = 0;
        let mut max_flat_run = 0;
        for pair in samples.windows(2) {
            if (pair[0] - pair[1]).abs() < 1e-9 {
                flat_run += 1;
                max_flat_run = max_flat_run.max(flat_run);
            } else {
                flat_run = 0;
            }
        }
        // Only the tail beyond location 1.0 (already alpha 0) may plateau; that's ~0 samples here
        // since we stop exactly at depth. A 24-band renderer would show ~40+ consecutive
        // identical samples per ring at this resolution.
        assert!(max_flat_run < 5, "found a {max_flat_run}-sample flat plateau — indicates discrete-band-style banding, not a continuous curve");
    }

    // ---- edge glow: straight-edge / corner equivalence (Phase 9G.R3.2 spec §7) ----

    #[test]
    fn straight_edge_and_corner_alpha_match_at_equal_inward_distance() {
        // TEST (critical acceptance criterion): at equal inward distance, a straight-edge sample
        // and all four corner samples must derive equivalent alpha. There is only one shared
        // sampler (`edge_glow_continuous_alpha_factor_at`) with no separate corner code path at
        // all, so any two points at the same true distance are structurally guaranteed equal —
        // this test proves it numerically at several distances, not just by architecture. `d` is
        // swept over `[0, r]`: beyond `d > r`, a point "on the shrunk arc" is no longer
        // geometrically well-defined (the arc's own radius would go negative), so this analytic
        // bisector-offset construction is only exact within the corner's own radius — deeper
        // interior equivalence is separately covered by `corner_alpha_never_exceeds_the_straight_edge_ceiling`.
        let (w, h, r, depth) = (1920.0, 1080.0, 12.0, 32.0);
        for i in 0..=10 {
            let d = r * (i as f64 / 10.0);
            let straight = edge_glow_continuous_alpha_factor_at(w / 2.0, d, w, h, r, depth);
            let offset = (r - d).min(r) * std::f64::consts::FRAC_1_SQRT_2;
            let top_left = edge_glow_continuous_alpha_factor_at(r - offset, r - offset, w, h, r, depth);
            let top_right = edge_glow_continuous_alpha_factor_at(w - r + offset, r - offset, w, h, r, depth);
            let bottom_left = edge_glow_continuous_alpha_factor_at(r - offset, h - r + offset, w, h, r, depth);
            let bottom_right = edge_glow_continuous_alpha_factor_at(w - r + offset, h - r + offset, w, h, r, depth);
            for (name, corner_alpha) in [("top_left", top_left), ("top_right", top_right), ("bottom_left", bottom_left), ("bottom_right", bottom_right)] {
                assert!(
                    (straight - corner_alpha).abs() < 1e-6,
                    "at d={d}: straight={straight} vs {name}={corner_alpha} must match within tolerance"
                );
            }
        }
    }

    #[test]
    fn corner_alpha_never_exceeds_the_straight_edge_ceiling() {
        // TEST: corner intensity cannot independently accumulate. Sample many points across the
        // whole corner quadrant and assert none ever exceeds alpha 1.0 (the single-field ceiling)
        // — additive overlap from independently-composited layers is what would produce >1
        // effective coverage; a single per-pixel sampler cannot structurally exceed its own curve.
        let (w, h, r, depth) = (1920.0, 1080.0, 12.0, 32.0);
        let mut max_alpha = 0.0_f64;
        for xi in 0..60 {
            for yi in 0..60 {
                let x = xi as f64;
                let y = yi as f64;
                max_alpha = max_alpha.max(edge_glow_continuous_alpha_factor_at(x, y, w, h, r, depth));
            }
        }
        assert!(max_alpha <= 1.0 + 1e-9, "alpha must never exceed the single-field ceiling of 1.0, got {max_alpha}");
    }

    // ---- edge glow: continuous color (Phase 9G.R3.2) ----

    #[test]
    fn continuous_color_matches_edge_tone_at_the_boundary() {
        let edge = (0.24, 0.5, 0.95, 0.85);
        let inner = (0.3, 0.6, 1.0, 0.85);
        let (r, g, b, a) = edge_glow_continuous_color_at(960.0, 0.0, 1920.0, 1080.0, 12.0, 32.0, edge, inner);
        assert!((r - edge.0).abs() < 1e-9 && (g - edge.1).abs() < 1e-9 && (b - edge.2).abs() < 1e-9);
        assert!((a - edge.3).abs() < 1e-9);
    }

    #[test]
    fn continuous_color_is_fully_transparent_outside_the_silhouette() {
        let (r, g, b, a) = edge_glow_continuous_color_at(0.0, 0.0, 1920.0, 1080.0, 12.0, 32.0, (0.24, 0.5, 0.95, 0.85), (0.3, 0.6, 1.0, 0.85));
        assert_eq!((r, g, b, a), (0.0, 0.0, 0.0, 0.0));
    }

    #[test]
    fn continuous_color_is_fully_transparent_beyond_effective_depth() {
        let (_, _, _, a) = edge_glow_continuous_color_at(960.0, 200.0, 1920.0, 1080.0, 12.0, 32.0, (0.24, 0.5, 0.95, 0.85), (0.3, 0.6, 1.0, 0.85));
        assert_eq!(a, 0.0);
    }

    // ---- edge glow: transparent center (Phase 9G.R3.2 spec §8) ----

    #[test]
    fn center_of_a_normal_sized_surface_is_fully_transparent() {
        let a = edge_glow_continuous_alpha_factor_at(960.0, 540.0, 1920.0, 1080.0, 12.0, 32.0);
        assert_eq!(a, 0.0);
    }

    #[test]
    fn center_of_a_display_sized_surface_is_fully_transparent() {
        let a = edge_glow_continuous_alpha_factor_at(2560.0, 1440.0, 5120.0, 2880.0, 12.0, 32.0);
        assert_eq!(a, 0.0);
    }

    // ---- edge glow: cap canvas sizing + backing scale (Phase 9G.R3.2 spec §10) ----

    #[test]
    fn cap_canvas_px_scales_with_backing_scale() {
        let at_1x = edge_glow_cap_canvas_px(12.0, 32.0, 1.0);
        let at_2x = edge_glow_cap_canvas_px(12.0, 32.0, 2.0);
        // margin doubles, so canvas side (2*margin+1) is close to double, never a stretched 1x
        // bitmap silently reused for 2x.
        assert!(at_2x > at_1x * 3 / 2, "2x backing scale must produce a meaningfully larger physical-pixel canvas, got {at_1x} -> {at_2x}");
    }

    #[test]
    fn cap_canvas_px_is_always_odd_and_at_least_three() {
        for scale in [0.5, 1.0, 1.5, 2.0, 3.0] {
            let side = edge_glow_cap_canvas_px(12.0, 32.0, scale);
            assert!(side >= 3);
            assert_eq!(side % 2, 1, "side must be odd so there is a single well-defined center pixel, got {side}");
        }
    }

    #[test]
    fn cap_canvas_px_handles_degenerate_backing_scale() {
        assert!(edge_glow_cap_canvas_px(12.0, 32.0, 0.0) >= 3);
        assert!(edge_glow_cap_canvas_px(12.0, 32.0, -1.0) >= 3);
        assert!(edge_glow_cap_canvas_px(12.0, 32.0, f64::NAN) >= 3);
    }

    #[test]
    fn cap_canvas_px_safe_for_zero_radius_and_depth() {
        let side = edge_glow_cap_canvas_px(0.0, 0.0, 1.0);
        assert_eq!(side, 3, "must still produce a minimal valid odd canvas, not 1 or 0");
    }

    // ---- edge glow: location field raster (Phase 9G.R3.2 spec §17.F) ----

    #[test]
    fn location_field_has_expected_length() {
        let side = 65;
        let field = edge_glow_location_field(side, 12.0, 32.0);
        assert_eq!(field.len(), side * side);
    }

    #[test]
    fn location_field_is_empty_for_zero_canvas() {
        assert!(edge_glow_location_field(0, 12.0, 32.0).is_empty());
    }

    #[test]
    fn location_field_center_pixel_is_fully_transparent() {
        // The canvas center is still *inside* the rounded silhouette (inward distance ≈
        // radius+depth, matching the real panel's own true center), just past the effective
        // depth — so it must clamp to location 1.0 (alpha 0 downstream), not the NaN "outside
        // the silhouette entirely" sentinel `location_field_literal_corner_pixels...` tests.
        let side = edge_glow_cap_canvas_px(12.0, 32.0, 1.0);
        let field = edge_glow_location_field(side, 12.0, 32.0);
        let center_idx = (side / 2) * side + (side / 2);
        let v = field[center_idx];
        assert!(!v.is_nan(), "canvas center is inside the silhouette, must not be masked out");
        assert!((v - 1.0).abs() < 1e-5, "canvas center must clamp to location 1.0 (fully transparent), got {v}");
    }

    #[test]
    fn location_field_boundary_pixel_is_near_zero_location() {
        let side = edge_glow_cap_canvas_px(12.0, 32.0, 1.0);
        let field = edge_glow_location_field(side, 12.0, 32.0);
        // Top-center pixel of the canvas sits right on the panel's own outer boundary.
        let idx = 0 * side + (side / 2);
        assert!(field[idx] < 0.1, "boundary pixel must be near location 0, got {}", field[idx]);
    }

    #[test]
    fn location_field_literal_corner_pixels_are_correctly_masked_outside_the_arc() {
        // TEST: all four corners represented. For any radius large enough to be visually
        // meaningful (> ~1.7px), the raster canvas's own literal corner *pixel* sits outside the
        // true rounded arc (the arc cuts across well before reaching the bounding square's
        // corner) — so all four must be masked (NaN), never a stray full-alpha square corner
        // pixel bleeding past the rounded silhouette (the exact R3.1 defect this replaces).
        let side = edge_glow_cap_canvas_px(12.0, 32.0, 1.0);
        let field = edge_glow_location_field(side, 12.0, 32.0);
        let corner_00 = field[0];
        let corner_01 = field[side - 1];
        let corner_10 = field[(side - 1) * side];
        let corner_11 = field[(side - 1) * side + (side - 1)];
        assert!(corner_00.is_nan() && corner_01.is_nan() && corner_10.is_nan() && corner_11.is_nan(), "literal square corners must be masked out for a non-trivial radius");
    }

    #[test]
    fn location_field_near_corner_pixels_are_symmetric_across_all_four_corners() {
        // TEST: the four true rounded corners carry equivalent (mirror-symmetric) geometry. Just
        // inside each of the canvas's four corners (offset past the masked literal-corner pixels
        // above), the same relative offset from each of the four corners must yield the same
        // location value — a square canvas built from a symmetric SDF is exactly mirror-symmetric
        // across both axes.
        let side = edge_glow_cap_canvas_px(12.0, 32.0, 1.0);
        let field = edge_glow_location_field(side, 12.0, 32.0);
        let offset = 5usize; // safely past the ~1-2px masked literal-corner region
        let top_left = field[offset * side + offset];
        let top_right = field[offset * side + (side - 1 - offset)];
        let bottom_left = field[(side - 1 - offset) * side + offset];
        let bottom_right = field[(side - 1 - offset) * side + (side - 1 - offset)];
        for (name, v) in [("top_right", top_right), ("bottom_left", bottom_left), ("bottom_right", bottom_right)] {
            assert!(!v.is_nan() && !top_left.is_nan(), "near-corner samples must be inside the silhouette");
            assert!((v - top_left).abs() < 1e-5, "{name} corner ({v}) must match top_left corner ({top_left}) by symmetry");
        }
    }

    #[test]
    fn location_field_is_deterministic() {
        let a = edge_glow_location_field(65, 12.0, 32.0);
        let b = edge_glow_location_field(65, 12.0, 32.0);
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b.iter()) {
            match (x.is_nan(), y.is_nan()) {
                (true, true) => {}
                (false, false) => assert_eq!(x, y),
                _ => panic!("mismatched NaN-ness between two deterministic calls"),
            }
        }
    }

    #[test]
    fn location_field_safe_for_tiny_canvas() {
        let field = edge_glow_location_field(3, 12.0, 32.0);
        assert_eq!(field.len(), 9);
        for v in field {
            assert!(v.is_nan() || v.is_finite());
        }
    }

    // ---- edge glow: RGBA raster generation (Phase 9G.R3.2 spec §17.F) ----

    fn sample_colors() -> ((f64, f64, f64, f64), (f64, f64, f64, f64)) {
        ((0.24, 0.5, 0.95, 0.85), (0.3, 0.6, 1.0, 0.85))
    }

    #[test]
    fn rgba_buffer_has_four_bytes_per_pixel() {
        let side = 33;
        let field = edge_glow_location_field(side, 12.0, 32.0);
        let (edge, inner) = sample_colors();
        let rgba = edge_glow_rgba_premultiplied_from_locations(&field, edge, inner);
        assert_eq!(rgba.len(), side * side * 4);
    }

    #[test]
    fn rgba_buffer_masked_pixels_are_fully_zero() {
        let field = vec![f32::NAN, 0.0, 0.5, 1.0];
        let (edge, inner) = sample_colors();
        let rgba = edge_glow_rgba_premultiplied_from_locations(&field, edge, inner);
        assert_eq!(&rgba[0..4], &[0, 0, 0, 0], "a masked (NaN) location must produce fully transparent zero bytes");
    }

    #[test]
    fn rgba_buffer_boundary_pixel_has_near_max_alpha() {
        let (edge, _) = sample_colors();
        let field = vec![0.0_f32];
        let rgba = edge_glow_rgba_premultiplied_from_locations(&field, edge, sample_colors().1);
        let expected_alpha = (edge.3 * 255.0).round() as u8;
        assert_eq!(rgba[3], expected_alpha, "location 0 alpha byte must match the mode's edge alpha ceiling");
    }

    #[test]
    fn rgba_buffer_inner_edge_pixel_is_zero_alpha() {
        let (edge, inner) = sample_colors();
        let field = vec![1.0_f32];
        let rgba = edge_glow_rgba_premultiplied_from_locations(&field, edge, inner);
        assert_eq!(rgba[3], 0, "location 1.0 (fully transparent inner edge) must produce alpha byte 0");
    }

    #[test]
    fn rgba_buffer_generation_is_deterministic() {
        let side = 33;
        let field = edge_glow_location_field(side, 12.0, 32.0);
        let (edge, inner) = sample_colors();
        let a = edge_glow_rgba_premultiplied_from_locations(&field, edge, inner);
        let b = edge_glow_rgba_premultiplied_from_locations(&field, edge, inner);
        assert_eq!(a, b);
    }

    #[test]
    fn rgba_buffer_alpha_never_exceeds_the_mode_ceiling() {
        // TEST: no additive layer overlap by architecture — every byte in the buffer is produced
        // by one independent per-pixel computation (no layer compositing at all), so the max alpha
        // byte anywhere can never exceed the mode's own edge alpha ceiling.
        let side = edge_glow_cap_canvas_px(12.0, 32.0, 1.0);
        let field = edge_glow_location_field(side, 12.0, 32.0);
        let (edge, inner) = sample_colors();
        let rgba = edge_glow_rgba_premultiplied_from_locations(&field, edge, inner);
        let ceiling_byte = (edge.3.max(inner.3) * 255.0).round() as u8;
        let max_alpha = rgba.iter().skip(3).step_by(4).copied().max().unwrap_or(0);
        assert!(max_alpha <= ceiling_byte, "max alpha byte {max_alpha} exceeded the mode ceiling {ceiling_byte} — indicates additive overlap");
    }

    // ---- edge glow: mask geometry cache key (Phase 9G.R3.2 spec §17.G) ----

    #[test]
    fn mask_geometry_key_equal_for_identical_geometry() {
        let a = EdgeGlowMaskGeometryKey { canvas_px: 89, outer_radius_px: 24.0, depth_px: 64.0, backing_scale: 2.0 };
        let b = EdgeGlowMaskGeometryKey { canvas_px: 89, outer_radius_px: 24.0, depth_px: 64.0, backing_scale: 2.0 };
        assert_eq!(a, b, "identical geometry must reuse a compatible cached mask");
    }

    #[test]
    fn mask_geometry_key_differs_when_size_changes() {
        let a = EdgeGlowMaskGeometryKey { canvas_px: 89, outer_radius_px: 24.0, depth_px: 64.0, backing_scale: 2.0 };
        let b = EdgeGlowMaskGeometryKey { canvas_px: 121, ..a };
        assert_ne!(a, b, "a canvas-size change must invalidate the cached mask");
    }

    #[test]
    fn mask_geometry_key_differs_when_radius_changes() {
        let a = EdgeGlowMaskGeometryKey { canvas_px: 89, outer_radius_px: 24.0, depth_px: 64.0, backing_scale: 2.0 };
        let b = EdgeGlowMaskGeometryKey { outer_radius_px: 30.0, ..a };
        assert_ne!(a, b, "a radius change must invalidate the cached mask");
    }

    #[test]
    fn mask_geometry_key_differs_when_depth_changes() {
        let a = EdgeGlowMaskGeometryKey { canvas_px: 89, outer_radius_px: 24.0, depth_px: 64.0, backing_scale: 2.0 };
        let b = EdgeGlowMaskGeometryKey { depth_px: 48.0, ..a };
        assert_ne!(a, b, "a depth change must invalidate the cached mask");
    }

    #[test]
    fn mask_geometry_key_differs_when_backing_scale_changes() {
        let a = EdgeGlowMaskGeometryKey { canvas_px: 89, outer_radius_px: 24.0, depth_px: 64.0, backing_scale: 2.0 };
        let b = EdgeGlowMaskGeometryKey { backing_scale: 1.0, ..a };
        assert_ne!(a, b, "a backing-scale change (moving displays) must invalidate the cached mask");
    }

    #[test]
    fn mask_geometry_key_has_no_mode_or_color_field() {
        // TEST: mode color changes do not rebuild geometry. `EdgeGlowMaskGeometryKey` structurally
        // has no field derived from `EdgeMode`/color at all, so constructing it never requires (or
        // is affected by) the caller's current mode — this is what makes location-field reuse
        // across mode transitions correct by construction, not by convention.
        let a = EdgeGlowMaskGeometryKey { canvas_px: 89, outer_radius_px: 24.0, depth_px: 64.0, backing_scale: 2.0 };
        // Same key used for two different modes' color passes — the key itself carries no trace
        // of which mode produced the eventual RGBA buffer.
        let (edge1, inner1) = ((0.24, 0.5, 0.95, 0.85), (0.3, 0.6, 1.0, 0.85)); // Listening
        let (edge2, inner2) = ((0.42, 0.48, 0.98, 0.95), (0.62, 0.42, 0.98, 0.95)); // Speaking
        let field = edge_glow_location_field(a.canvas_px, a.outer_radius_px, a.depth_px);
        let rgba1 = edge_glow_rgba_premultiplied_from_locations(&field, edge1, inner1);
        let rgba2 = edge_glow_rgba_premultiplied_from_locations(&field, edge2, inner2);
        assert_ne!(rgba1, rgba2, "different modes must still produce different pixels despite sharing one geometry key/location field");
    }
}
