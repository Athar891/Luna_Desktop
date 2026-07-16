//! Real native macOS shared-source edge overlay: one reused borderless, transparent,
//! click-through `NSPanel` sized to exactly frame the shared display or window, with **one**
//! persistent `CALayer` whose `contents` is a small, corner-accurate, continuously-shaded
//! `CGImage` stretched via 9-slice `contentsCenter` across the panel's whole rounded perimeter,
//! whose color/animation reflects Luna's current conversational activity (spec §17).
//!
//! A **separate** native panel and separate `thread_local!` state from `overlay::macos`'s
//! target-highlight panel — deliberately two independent presentation systems (spec §17: "Do
//! not combine their lifecycle").
//!
//! Phase 9G.R3.2: replaces R3.1's nested rounded-rect `CAShapeLayer` band model. R3.1's own tests
//! (`geometry::tests::perimeter_bands_inner_radius_decreases_consistently_with_inset_depth`)
//! proved that at the accepted 12pt radius / 32pt depth / 24 bands, 15 of the 24 bands' own
//! `corner_radius` hit the `max(outer_radius - inset, 0)` floor and rendered as **plain
//! rectangles**, not rounded arcs. A stroked rectangle's default miter join over-covers a sharp
//! 90° corner by a factor of `sqrt(2) ≈ 1.41x` versus a straight run of the same stroke — and
//! because every one of those 15 square-cornered bands shares the identical diagonal corner
//! locus, their independent miter-join coverage bumps compound directly on top of each other.
//! This was the real-device-observed brighter-corner defect (checklist item D). Independently, 24
//! discrete antialiased strokes composited one-at-a-time via Core Animation's `over` blending is a
//! piecewise-constant approximation of a smooth curve, not a true continuous gradient — the
//! real-device-observed visible-ring defect (checklist item M). No increase in band count fixes
//! either defect: it only shrinks the visible step size and the miter-join geometry is unrelated
//! to band count entirely.
//!
//! Instead, this file samples the *exact* rounded-rect signed-distance function
//! (`geometry::edge_glow_rounded_rect_inward_distance`) at every pixel of one small raster image,
//! turns that into a premultiplied-RGBA `CGImage` via `CGBitmapContextCreate`, and lets Core
//! Animation's own `contentsCenter` 9-slice stretching project it onto the panel's actual
//! (possibly display-sized) rounded perimeter: the four corner caps render pixel-exact and
//! unstretched, each straight edge stretches losslessly along its own length only (exact, not an
//! approximation — away from a corner the SDF reduces to pure perpendicular edge distance,
//! invariant along that edge), and the transparent center stretches in both directions (harmless,
//! since it carries zero alpha). There is exactly one alpha sample per destination pixel and zero
//! layer-to-layer compositing anywhere in this model — corner over-brightening from independent
//! layer accumulation is structurally impossible, not merely avoided by convention.
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSBackingStoreType, NSColor, NSPanel, NSView, NSWindowSharingType, NSWindowStyleMask};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGBitmapContextGetData, CGColorSpace, CGDisplayBounds, CGImage, CGImageAlphaInfo,
    CGImageByteOrderInfo, CGMainDisplayID,
};
use objc2_foundation::{NSNumber, NSString};
use objc2_quartz_core::{kCAGravityResize, CABasicAnimation, CALayer, CAMediaTiming, CATransaction};

use super::edge_backend::{EdgeMode, NativeEdgeOverlayBackend, NativeEdgeOverlayError, NativeEdgeRequest};
use super::geometry::{
    cg_global_to_appkit_global, edge_glow_cap_canvas_px, edge_glow_effective_corner_radius, edge_glow_effective_depth, edge_glow_location_field,
    edge_glow_rgba_premultiplied_from_locations, EdgeGlowMaskGeometryKey,
};
use super::macos_shared::{overlay_collection_behavior, overlay_window_level, reduced_motion_enabled};

/// Bounds the inward glow depth as a fraction of the panel's smaller dimension
/// (`geometry::edge_glow_effective_depth`) — kept safely under `0.5` so opposing edges (whose
/// combined depth is `2 * effective_depth`) can never fully consume even a small shared window,
/// leaving the interior strictly transparent (spec §7: "opposite edge gradients must not
/// completely overlap and tint the entire center").
const EDGE_GLOW_MAX_DEPTH_FRACTION: f64 = 0.35;

/// Phase 9G.R3.1/R3.2: the configured outer corner radius for the rounded-perimeter glow — an
/// explicit visual-conformance policy, not a value read from any native window API (no such API
/// exists; see the R3.1 audit). Applied uniformly to every shared surface — window or display —
/// per the product direction that most Mac surfaces, including built-in displays, are themselves
/// rounded. `geometry::edge_glow_effective_corner_radius` bounds this against the panel's own size
/// before use, same shape as `EDGE_GLOW_DEPTH_POINTS`. Unchanged from R3.1 (spec §9: preserve).
const EDGE_GLOW_CORNER_RADIUS_POINTS: f64 = 12.0;

/// Mirrors `EDGE_GLOW_MAX_DEPTH_FRACTION`'s bounding shape for the corner radius. Unchanged from
/// R3.1.
const EDGE_GLOW_MAX_CORNER_FRACTION: f64 = 0.35;

/// One cached, mode-independent raster mask (spec §11: "mode color changes should reuse
/// geometry/mask data") — `locations` is `geometry::edge_glow_location_field`'s own output for
/// `key`, cloned out under this cache's lock on a hit rather than recomputed.
struct CachedMask {
    key: EdgeGlowMaskGeometryKey,
    locations: Vec<f32>,
}

struct EdgeOverlayState {
    panel: Retained<NSPanel>,
    content_view: Retained<NSView>,
    /// The single persistent layer carrying the continuous glow — created once in `ensure_panel`
    /// and never recreated (spec §12: mode/state transitions must not recreate shape ownership).
    /// Its `contents` (a `CGImage`) and `contentsCenter`/`contentsScale` are updated per `show()`;
    /// breathing/fade-out opacity animations target this layer directly (one layer, one
    /// animation — there is nothing else to keep in lockstep).
    glow_layer: Retained<CALayer>,
    cached_mask: Option<CachedMask>,
}

thread_local! {
    static STATE: std::cell::RefCell<Option<EdgeOverlayState>> = const { std::cell::RefCell::new(None) };
}

/// Each mode's two base tones (r, g, b, a) — unchanged from R3/R3.1 (spec §13: preserve exact mode
/// colors) — the *edge* (outer, most vivid) and *inner* (toward the glow's transparent inner
/// boundary) tonal endpoints of the fade, now sampled per pixel instead of per stroked ring.
fn base_colors_for(mode: EdgeMode) -> ((f64, f64, f64, f64), (f64, f64, f64, f64)) {
    match mode {
        // Connecting: dim, barely-there blue — a fade-in destination, not yet a "present" state.
        EdgeMode::Connecting => ((0.22, 0.42, 0.8, 0.45), (0.26, 0.5, 0.85, 0.45)),
        // Ready: calm, subtle, static — noticeably present but not attention-grabbing.
        EdgeMode::Ready => ((0.22, 0.46, 0.9, 0.65), (0.26, 0.56, 0.94, 0.65)),
        // Listening: slow blue glow — a single restrained hue.
        EdgeMode::Listening => ((0.24, 0.5, 0.95, 0.85), (0.3, 0.6, 1.0, 0.85)),
        // Thinking: the full blue-purple sweep — visually "active."
        EdgeMode::Thinking => ((0.28, 0.56, 0.98, 0.9), (0.58, 0.36, 0.98, 0.9)),
        // Speaking: a softer, warmer pulse, slightly stronger presence than Listening.
        EdgeMode::Speaking => ((0.42, 0.48, 0.98, 0.95), (0.62, 0.42, 0.98, 0.95)),
        // Guiding: stable, clear, fully-saturated blue/cyan — the most "present" static state.
        EdgeMode::Guiding => ((0.2, 0.55, 0.98, 0.95), (0.24, 0.82, 0.94, 0.95)),
        // Recovering: muted/desaturated — visually "less certain" while capture is unavailable.
        EdgeMode::Recovering => ((0.35, 0.55, 0.85, 0.55), (0.4, 0.62, 0.9, 0.55)),
        // Ending: dimmed toward the eventual fade-out `hide()` performs a moment later.
        EdgeMode::Ending => ((0.3, 0.45, 0.75, 0.35), (0.34, 0.5, 0.8, 0.35)),
        // Failed: neutral, desaturated gray-blue — deliberately NOT red/alarming (spec §13).
        EdgeMode::Failed => ((0.45, 0.47, 0.52, 0.4), (0.5, 0.52, 0.56, 0.4)),
    }
}

/// A soft breathing opacity pulse's cycle duration for modes that warrant continuous motion, or
/// `None` for modes that stay static (spec §13/§17). Unchanged from R3/R3.1.
fn breathing_duration(mode: EdgeMode) -> Option<f64> {
    match mode {
        EdgeMode::Listening => Some(3.2),
        EdgeMode::Thinking => Some(1.4),
        EdgeMode::Speaking => Some(0.9),
        EdgeMode::Recovering => Some(1.8),
        EdgeMode::Connecting | EdgeMode::Ready | EdgeMode::Guiding | EdgeMode::Ending | EdgeMode::Failed => None,
    }
}

/// `CFRetained<T>`'s +1 retain count is transferable into `objc2::rc::Retained` for any
/// toll-free-bridged CoreFoundation type via one raw-pointer hop (mirrors
/// `macos_shared::cf_color_to_retained`, applied here to `CGImage` instead of `CGColor` — both are
/// `impl Message for T` toll-free-bridged CF types, so CFRetain/CFRelease and
/// -retain/-release are the same operation on Apple platforms).
fn cf_image_to_retained(image: CFRetained<CGImage>) -> Retained<objc2::runtime::AnyObject> {
    let ptr = CFRetained::into_raw(image).as_ptr();
    let retained: Retained<CGImage> = unsafe { Retained::from_raw(ptr).expect("CGBitmapContextCreateImage never returns a null image here") };
    unsafe { Retained::cast_unchecked(retained) }
}

/// Builds one small, premultiplied-RGBA `CGImage` from `geometry`'s pure byte buffer (Phase
/// 9G.R3.2) — the only native CoreGraphics bridging this renderer needs. `rgba` must be exactly
/// `canvas_px * canvas_px * 4` bytes, row-major, `[R, G, B, A]` premultiplied per pixel (the exact
/// layout `geometry::edge_glow_rgba_premultiplied_from_locations` produces). Returns `None` only
/// if CoreGraphics itself fails to allocate the bitmap context/image (not expected in practice,
/// but callers must degrade to "no glow this frame" rather than panic).
fn build_glow_image(rgba: &[u8], canvas_px: usize) -> Option<CFRetained<CGImage>> {
    if canvas_px == 0 || rgba.len() != canvas_px * canvas_px * 4 {
        return None;
    }
    let color_space = CGColorSpace::new_device_rgb()?;
    let bytes_per_row = canvas_px * 4;
    let bitmap_info = CGImageByteOrderInfo::Order32Big.0 | CGImageAlphaInfo::PremultipliedLast.0;
    // SAFETY: `data = null` lets CoreGraphics allocate and own the backing buffer itself; we only
    // ever write into it through `CGBitmapContextGetData` below, immediately after creation and
    // before any other access, matching the documented single-writer bitmap-context pattern.
    let context = unsafe { CGBitmapContextCreate(std::ptr::null_mut(), canvas_px, canvas_px, 8, bytes_per_row, Some(&color_space), bitmap_info) }?;
    let data_ptr = CGBitmapContextGetData(Some(&context));
    if data_ptr.is_null() {
        return None;
    }
    // SAFETY: `data_ptr` is CoreGraphics' own freshly-allocated bitmap buffer, sized exactly
    // `bytes_per_row * canvas_px` (we requested that exact stride, matching `rgba`'s own tightly
    // packed layout byte-for-byte, so a single non-overlapping copy is sound with no row-stride
    // remainder to reconcile).
    unsafe { std::ptr::copy_nonoverlapping(rgba.as_ptr(), data_ptr as *mut u8, rgba.len()) };
    CGBitmapContextCreateImage(Some(&context))
}

/// Looks up (or rebuilds, on a geometry-key miss) the cached mode-independent location field for
/// `key` — the cache-reuse half of spec §11. Returns `(locations, mask_reused)`; a hit clones a
/// small `Vec<f32>` (at most a few hundred KB — see the R3.2 report's memory analysis) rather than
/// re-running the O(canvas_px²) distance-field pass, which only reruns on an actual geometry
/// change (panel resize, depth/radius/backing-scale change).
fn locations_for_key(key: EdgeGlowMaskGeometryKey) -> (Vec<f32>, bool) {
    STATE.with(|cell| {
        let mut state_ref = cell.borrow_mut();
        let state = state_ref.as_mut().expect("ensure_panel must run before locations_for_key");
        if let Some(cached) = &state.cached_mask {
            if cached.key == key {
                return (cached.locations.clone(), true);
            }
        }
        let locations = edge_glow_location_field(key.canvas_px, key.outer_radius_px, key.depth_px);
        state.cached_mask = Some(CachedMask { key, locations: locations.clone() });
        (locations, false)
    })
}

fn ensure_panel(mtm: MainThreadMarker) -> (Retained<NSPanel>, Retained<NSView>, Retained<CALayer>) {
    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        if let Some(s) = state.as_ref() {
            return (s.panel.clone(), s.content_view.clone(), s.glow_layer.clone());
        }

        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1.0, 1.0)),
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(false);
        panel.setIgnoresMouseEvents(true); // click-through — never intercepts clicks on the shared app underneath
        panel.setLevel(overlay_window_level());
        panel.setCollectionBehavior(overlay_collection_behavior());
        // The whole point of this overlay is to indicate Luna's state to the *local* user, not
        // to appear inside the screen content the user is sharing — exclude it from capture.
        panel.setSharingType(NSWindowSharingType::None);
        unsafe { panel.setReleasedWhenClosed(false) };

        let content_view = NSView::initWithFrame(NSView::alloc(mtm), CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1.0, 1.0)));
        content_view.setWantsLayer(true);
        panel.setContentView(Some(&content_view));

        let glow_layer = CALayer::new();
        // The standard native 9-slice/stretchable-image recipe: `contentsGravity = kCAGravityResize`
        // plus a `contentsCenter` set per-`show()` (once geometry is known) tells Core Animation to
        // stretch only the interior of `contents`, leaving the four corner caps and edge-perpendicular
        // falloff pixel-exact.
        unsafe { glow_layer.setContentsGravity(kCAGravityResize) };

        if let Some(base_layer) = content_view.layer() {
            base_layer.addSublayer(&glow_layer);
        }

        *state = Some(EdgeOverlayState { panel: panel.clone(), content_view: content_view.clone(), glow_layer: glow_layer.clone(), cached_mask: None });
        (panel, content_view, glow_layer)
    })
}

/// How long `hide()`'s opacity fade plays before the panel is actually ordered out (spec §17:
/// "Ending: Fade out" / "session gradient fades") — unchanged from R3.1.
const EDGE_FADE_OUT_SECONDS: f64 = 0.28;

pub struct MacosEdgeOverlayBackend {
    app: tauri::AppHandle,
}

impl MacosEdgeOverlayBackend {
    pub fn new(app: tauri::AppHandle) -> Self {
        Self { app }
    }
}

impl NativeEdgeOverlayBackend for MacosEdgeOverlayBackend {
    fn show(&self, request: NativeEdgeRequest) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), NativeEdgeOverlayError>> + Send + '_>> {
        Box::pin(async move {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let dispatch = self.app.run_on_main_thread(move || {
                let mtm = MainThreadMarker::new().expect("run_on_main_thread callback must execute on the main thread");
                let main_display_height = CGDisplayBounds(CGMainDisplayID()).size.height;

                let (panel, content_view, glow_layer) = ensure_panel(mtm);

                let appkit_frame = cg_global_to_appkit_global(&request.bounds, main_display_height);
                let ns_frame = CGRect::new(CGPoint::new(appkit_frame.x, appkit_frame.y), CGSize::new(appkit_frame.width, appkit_frame.height));
                panel.setFrame_display(ns_frame, true);
                let full_rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(appkit_frame.width, appkit_frame.height));

                // Phase 9G.R3.2 spec §10: mask geometry is computed in *physical* pixels via the
                // panel's own `backingScaleFactor` — read fresh every `show()` so moving the shared
                // window to a display with a different backing scale (spec §10/§19.L) is picked up
                // on the very next geometry update, never cached across a display move.
                let backing_scale = panel.backingScaleFactor();

                let depth = edge_glow_effective_depth(appkit_frame.width, appkit_frame.height, request.glow_depth_points, EDGE_GLOW_MAX_DEPTH_FRACTION);
                let outer_radius =
                    edge_glow_effective_corner_radius(appkit_frame.width, appkit_frame.height, EDGE_GLOW_CORNER_RADIUS_POINTS, EDGE_GLOW_MAX_CORNER_FRACTION);

                content_view.setFrame(full_rect);
                if let Some(base_layer) = content_view.layer() {
                    base_layer.setFrame(full_rect);
                }

                // Phase 9G.R3.2 spec §13: geometry/content mutation must never implicitly animate —
                // a window-move geometry update should snap to its new frame immediately, not
                // visibly morph over Core Animation's default 0.25s implicit action.
                CATransaction::begin();
                CATransaction::setDisableActions(true);
                glow_layer.setFrame(full_rect);

                let (canvas_px, mask_reused) = if depth <= 0.0 {
                    unsafe { glow_layer.setContents(None) };
                    (0usize, false)
                } else {
                    let canvas_px = edge_glow_cap_canvas_px(outer_radius, depth, backing_scale);
                    let key = EdgeGlowMaskGeometryKey {
                        canvas_px,
                        outer_radius_px: outer_radius * backing_scale,
                        depth_px: depth * backing_scale,
                        backing_scale,
                    };
                    let (locations, reused) = locations_for_key(key);
                    let (edge_color, inner_color) = base_colors_for(request.activity);
                    let rgba = edge_glow_rgba_premultiplied_from_locations(&locations, edge_color, inner_color);
                    if let Some(image) = build_glow_image(&rgba, canvas_px) {
                        unsafe { glow_layer.setContents(Some(&cf_image_to_retained(image))) };
                        glow_layer.setContentsScale(backing_scale);
                        let side = canvas_px as f64;
                        let center_index = (canvas_px / 2) as f64;
                        let contents_center =
                            CGRect::new(CGPoint::new(center_index / side, center_index / side), CGSize::new(1.0 / side, 1.0 / side));
                        glow_layer.setContentsCenter(contents_center);
                    } else {
                        unsafe { glow_layer.setContents(None) };
                    }
                    (canvas_px, reused)
                };

                CATransaction::commit();

                glow_layer.removeAllAnimations();
                glow_layer.setOpacity(1.0);

                if !reduced_motion_enabled() {
                    if let Some(duration) = breathing_duration(request.activity) {
                        // A soft breathing pulse on the one glow layer — GPU/Core-Animation-driven
                        // opacity animation, never a per-frame bitmap rebuild (spec §11).
                        let breathe = CABasicAnimation::animationWithKeyPath(Some(&NSString::from_str("opacity")));
                        unsafe {
                            breathe.setFromValue(Some(&*NSNumber::new_f64(1.0)));
                            breathe.setToValue(Some(&*NSNumber::new_f64(0.65)));
                        }
                        breathe.setDuration(duration);
                        breathe.setAutoreverses(true);
                        breathe.setRepeatCount(f32::INFINITY);
                        breathe.setRemovedOnCompletion(false);
                        glow_layer.addAnimation_forKey(&breathe, Some(&NSString::from_str("luna-edge-breathe")));
                    }
                }

                panel.orderFrontRegardless();

                // Phase 9G.R3.2: `edge_render_model`/`mask_model`/`sampling_model` distinguish this
                // continuous-raster architecture from R3.1's discrete-band one at a glance in any
                // captured log — `rounded_perimeter_inward_bands` must never appear again.
                // `corner_intensity_model=single_field_no_overlap` and `mask_reused` are backed by
                // this file's own cache/no-compositing structure, not asserted merely because the
                // layer exists. Neither this diagnostic nor `is_visible`/`alpha` is proof of actual
                // rendered pixels on screen — only real-device observation is (spec §19).
                eprintln!(
                    "[LIVE_V2_DIAG] event=edge_panel_shown edge_render_model=continuous_rounded_perimeter_field mask_model=continuous_distance_alpha \
                     sampling_model=pixel_distance_interpolated mode={:?} panel_frame=({:.0},{:.0},{:.0},{:.0}) glow_depth={:.1} \
                     effective_glow_depth={:.1} corner_conformance=rounded_surface outer_corner_radius={:.1} corner_radius_policy=adaptive \
                     corner_intensity_model=single_field_no_overlap center_transparent=true backing_scale={:.2} mask_pixel_width={} \
                     mask_pixel_height={} mask_reused={} is_visible={} alpha={:.2} occlusion_state_visible={}",
                    request.activity,
                    ns_frame.origin.x,
                    ns_frame.origin.y,
                    ns_frame.size.width,
                    ns_frame.size.height,
                    depth,
                    depth,
                    outer_radius,
                    backing_scale,
                    canvas_px,
                    canvas_px,
                    mask_reused,
                    panel.isVisible(),
                    panel.alphaValue(),
                    panel.occlusionState().contains(objc2_app_kit::NSWindowOcclusionState::Visible),
                );

                let _ = tx.send(Ok(()));
            });
            if dispatch.is_err() {
                return Err(NativeEdgeOverlayError::MainThreadDispatchFailed);
            }
            rx.await.map_err(|_| NativeEdgeOverlayError::MainThreadDispatchFailed)?
        })
    }

    fn hide(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), NativeEdgeOverlayError>> + Send + '_>> {
        Box::pin(async move {
            let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), NativeEdgeOverlayError>>();
            let reduced_motion = reduced_motion_enabled();
            let dispatch = self.app.run_on_main_thread(move || {
                STATE.with(|cell| {
                    if let Some(s) = cell.borrow_mut().as_mut() {
                        s.glow_layer.removeAllAnimations();
                        if !reduced_motion {
                            // A short one-shot fade so disappearance reads as intentional
                            // (spec §17), not a cut — `panel.orderOut` still happens
                            // unconditionally below after the fade duration elapses, never
                            // gated on the animation actually completing.
                            let fade = CABasicAnimation::animationWithKeyPath(Some(&NSString::from_str("opacity")));
                            unsafe {
                                fade.setFromValue(Some(&*NSNumber::new_f64(1.0)));
                                fade.setToValue(Some(&*NSNumber::new_f64(0.0)));
                            }
                            fade.setDuration(EDGE_FADE_OUT_SECONDS);
                            fade.setRemovedOnCompletion(false);
                            s.glow_layer.addAnimation_forKey(&fade, Some(&NSString::from_str("luna-edge-fade-out")));
                        }
                    }
                });
                let _ = tx.send(Ok(()));
            });
            if dispatch.is_err() {
                return Err(NativeEdgeOverlayError::MainThreadDispatchFailed);
            }
            let _ = rx.await.map_err(|_| NativeEdgeOverlayError::MainThreadDispatchFailed)?;

            if !reduced_motion {
                tokio::time::sleep(std::time::Duration::from_secs_f64(EDGE_FADE_OUT_SECONDS)).await;
            }

            let (tx2, rx2) = tokio::sync::oneshot::channel::<Result<(), NativeEdgeOverlayError>>();
            let dispatch2 = self.app.run_on_main_thread(move || {
                STATE.with(|cell| {
                    if let Some(s) = cell.borrow_mut().as_mut() {
                        s.panel.orderOut(None);
                        s.glow_layer.removeAllAnimations();
                        s.glow_layer.setOpacity(1.0); // reset for the next `show`
                    }
                });
                let _ = tx2.send(Ok(()));
            });
            if dispatch2.is_err() {
                return Err(NativeEdgeOverlayError::MainThreadDispatchFailed);
            }
            rx2.await.map_err(|_| NativeEdgeOverlayError::MainThreadDispatchFailed)?
        })
    }
}
