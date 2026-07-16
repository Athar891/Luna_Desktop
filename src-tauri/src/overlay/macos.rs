//! Real native macOS overlay backend: one reused, borderless, transparent, click-through
//! `NSPanel` with a `CAShapeLayer` highlight, animated via Core Animation (`CABasicAnimation`) —
//! never a Rust-driven frame loop.
//!
//! # Thread safety (Phase 8B report §9/§10/§34)
//!
//! Every AppKit/Core Animation object this file touches (`NSPanel`, `NSView`, `CAShapeLayer`,
//! `CABasicAnimation`) is created, read, and mutated **exclusively** inside closures dispatched
//! via `tauri::AppHandle::run_on_main_thread` — the exact bridge Tauri itself uses internally
//! (confirmed by reading `tauri::app::App::run_on_main_thread`'s own body, which calls
//! `objc2::MainThreadMarker::new().unwrap()` inside such a closure). The native state itself
//! lives in a `thread_local!`, never as a field of `MacosOverlayBackend` — `MacosOverlayBackend`
//! itself holds only a `tauri::AppHandle` (which is `Send + Sync`), so **no `unsafe impl Send`/
//! `unsafe impl Sync` is written anywhere in this file**: the type is naturally `Send + Sync`
//! because it never actually stores a non-`Send` AppKit object as one of its own fields. The
//! `thread_local!` structurally guarantees the panel/view/layer are only ever touched from the
//! one OS thread that happens to run them, without needing any unsafe trait implementation to
//! claim that guarantee.
//!
//! Every async `show_highlight`/`hide` call bridges to the main thread via a `tokio::sync::oneshot`
//! channel: the main-thread closure computes its `Result` and sends it back; the async function
//! awaits the receiver.
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSBackingStoreType, NSColor, NSPanel, NSView, NSWindowSharingType, NSWindowStyleMask};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGColor, CGDisplayBounds, CGError, CGGetActiveDisplayList, CGMainDisplayID, CGPath};
use objc2_foundation::{NSArray, NSNumber, NSString};
use objc2_quartz_core::{CABasicAnimation, CAGradientLayer, CAMediaTiming, CAShapeLayer};

use crate::overlay::backend::{NativeHighlightRequest, NativeOverlayBackend, NativeOverlayError};
use crate::overlay::geometry::{cg_global_to_appkit_global, local_rect_to_nonflipped_view_rect};
use crate::overlay::macos_shared::{cf_color_to_retained, overlay_collection_behavior, overlay_window_level, reduced_motion_enabled};

/// Main-thread-confined native state — deliberately holds **only** native objects: no session
/// ID, no target text, no vision output, nothing semantic. `NSPanel`'s style mask includes
/// `NonactivatingPanel`, which is what makes `canBecomeKeyWindow`/`canBecomeMainWindow` return
/// `false` without needing a custom `NSWindow` subclass.
struct NativeOverlayState {
    panel: Retained<NSPanel>,
    content_view: Retained<NSView>,
    /// The visible layer: a blue→purple gradient, masked to a stroked rounded-rect outline by
    /// `mask_layer` below — this is what actually renders the gradient border.
    gradient_layer: Retained<CAGradientLayer>,
    /// Mask-only (never added as a sublayer itself, never given a stroke *color* that matters —
    /// only its rendered alpha is used): a `CAShapeLayer` whose stroked path is the rounded-rect
    /// outline, so `gradient_layer` only shows through where the outline actually is.
    mask_layer: Retained<CAShapeLayer>,
    /// The last generation this native state was actually told to show — the backend's own
    /// defense-in-depth guard, independent of `OverlayManager`'s own (logically authoritative)
    /// generation tracking.
    displayed_generation: Option<u64>,
    /// Phase 9G: the `fade_duration` the currently-displayed highlight's own `OverlayConfig` was
    /// shown with — read back by `hide()` so its fade-out uses the same duration the config
    /// already specifies, rather than a second/unrelated hardcoded value.
    fade_duration: std::time::Duration,
}

thread_local! {
    static STATE: std::cell::RefCell<Option<NativeOverlayState>> = const { std::cell::RefCell::new(None) };
}

/// Blue → blue-purple, the Live Share 2.0 target-highlight gradient (spec §14): a saturated
/// blue reads clearly as an assistive highlight against both light and dark application chrome,
/// warming toward violet gives it a distinct, premium identity versus a plain system-blue
/// selection outline.
fn gradient_colors() -> Retained<NSArray> {
    let blue = cf_color_to_retained(CGColor::new_generic_rgb(0.28, 0.56, 0.98, 0.95));
    let purple = cf_color_to_retained(CGColor::new_generic_rgb(0.58, 0.36, 0.98, 0.95));
    NSArray::from_retained_slice(&[blue, purple])
}

fn glow_color() -> objc2_core_foundation::CFRetained<CGColor> {
    CGColor::new_generic_rgb(0.5, 0.4, 0.98, 0.9)
}

fn ensure_panel(mtm: MainThreadMarker) -> (Retained<NSPanel>, Retained<NSView>, Retained<CAGradientLayer>, Retained<CAShapeLayer>) {
    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        if let Some(s) = state.as_ref() {
            return (s.panel.clone(), s.content_view.clone(), s.gradient_layer.clone(), s.mask_layer.clone());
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
        panel.setIgnoresMouseEvents(true);
        panel.setLevel(overlay_window_level());
        panel.setCollectionBehavior(overlay_collection_behavior());
        // Never let this purely-presentational highlight appear in someone else's capture of
        // Luna's own windows (irrelevant to the Live Share *target* content itself, which comes
        // from the shared source, not from Luna) — the same posture the shared-source edge
        // overlay takes for the opposite reason (excluded from the user's own shared stream).
        panel.setSharingType(NSWindowSharingType::None);
        unsafe { panel.setReleasedWhenClosed(false) };

        let content_view = NSView::initWithFrame(NSView::alloc(mtm), CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1.0, 1.0)));
        content_view.setWantsLayer(true);
        panel.setContentView(Some(&content_view));

        let mask_layer = CAShapeLayer::new();
        mask_layer.setFillColor(None);
        // Only the mask's rendered *alpha* matters — opaque white stroke pixels are exactly
        // where the gradient beneath shows through; the color itself is never seen.
        mask_layer.setStrokeColor(Some(&CGColor::new_generic_rgb(1.0, 1.0, 1.0, 1.0)));

        let gradient_layer = CAGradientLayer::new();
        unsafe { gradient_layer.setColors(Some(&gradient_colors())) };
        gradient_layer.setStartPoint(CGPoint::new(0.0, 0.0));
        gradient_layer.setEndPoint(CGPoint::new(1.0, 1.0));
        unsafe { gradient_layer.setMask(Some(&mask_layer)) };
        gradient_layer.setShadowColor(Some(&glow_color()));
        gradient_layer.setShadowOpacity(0.85);
        gradient_layer.setShadowRadius(8.0);
        gradient_layer.setShadowOffset(CGSize::new(0.0, 0.0));

        if let Some(base_layer) = content_view.layer() {
            base_layer.addSublayer(&gradient_layer);
        }

        *state = Some(NativeOverlayState {
            panel: panel.clone(),
            content_view: content_view.clone(),
            gradient_layer: gradient_layer.clone(),
            mask_layer: mask_layer.clone(),
            displayed_generation: None,
            fade_duration: super::manager::OverlayConfig::DEFAULT_FADE_DURATION,
        });
        (panel, content_view, gradient_layer, mask_layer)
    })
}

fn display_still_active(display_id: u32) -> bool {
    let mut ids = vec![0u32; 32];
    let mut count: u32 = 0;
    let err = unsafe { CGGetActiveDisplayList(32, ids.as_mut_ptr(), &mut count) };
    if err != CGError::Success {
        return false;
    }
    ids.truncate(count as usize);
    ids.contains(&display_id)
}

pub struct MacosOverlayBackend {
    app: tauri::AppHandle,
}

impl MacosOverlayBackend {
    pub fn new(app: tauri::AppHandle) -> Self {
        Self { app }
    }
}

impl NativeOverlayBackend for MacosOverlayBackend {
    fn show_highlight(
        &self,
        request: NativeHighlightRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), NativeOverlayError>> + Send + '_>> {
        Box::pin(async move {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let dispatch = self.app.run_on_main_thread(move || {
                let result = (|| -> Result<(), NativeOverlayError> {
                    let mtm = MainThreadMarker::new().expect("run_on_main_thread callback must execute on the main thread");

                    if !display_still_active(request.display_id) {
                        return Err(NativeOverlayError::DisplayUnavailable);
                    }

                    // main_display_height for the CG-global -> AppKit-global conversion (Phase 8A
                    // evidence) — one additional cheap CG call, negligible relative to everything
                    // else in this pipeline.
                    let main_display_height = CGDisplayBounds(CGMainDisplayID()).size.height;

                    let (panel, content_view, gradient_layer, mask_layer) = ensure_panel(mtm);

                    let appkit_frame = cg_global_to_appkit_global(&request.display_global_bounds, main_display_height);
                    let ns_frame = CGRect::new(CGPoint::new(appkit_frame.x, appkit_frame.y), CGSize::new(appkit_frame.width, appkit_frame.height));
                    panel.setFrame_display(ns_frame, true);
                    content_view.setFrame(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(appkit_frame.width, appkit_frame.height)));
                    if let Some(base_layer) = content_view.layer() {
                        base_layer.setFrame(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(appkit_frame.width, appkit_frame.height)));
                    }

                    let view_rect = local_rect_to_nonflipped_view_rect(&request.presentation_rect, appkit_frame.height);
                    let cg_rect = CGRect::new(CGPoint::new(view_rect.x, view_rect.y), CGSize::new(view_rect.width, view_rect.height));
                    gradient_layer.setFrame(cg_rect);
                    let local_path_rect = CGRect::new(CGPoint::new(0.0, 0.0), cg_rect.size);
                    let corner = request.config.corner_radius_points.min(view_rect.width / 2.0).min(view_rect.height / 2.0).max(0.0);
                    let path = unsafe { CGPath::with_rounded_rect(local_path_rect, corner, corner, std::ptr::null()) };
                    // The mask lives in `gradient_layer`'s own bounds space (origin zero, same
                    // size as the gradient it masks) — never the panel/content-view space.
                    mask_layer.setFrame(local_path_rect);
                    mask_layer.setPath(Some(&path));
                    mask_layer.setLineWidth(request.config.border_width_points);
                    gradient_layer.setShadowPath(Some(&path));
                    gradient_layer.setCornerRadius(corner);
                    gradient_layer.removeAllAnimations();
                    gradient_layer.setOpacity(1.0);

                    // Phase 9G: fade in (spec §15's "Resolved -> Fade in -> ... " lifecycle) — a
                    // one-shot, non-repeating opacity ramp purely presentational over the already-
                    // committed `opacity(1.0)` model value above, so it never affects anything
                    // `OverlayManager`/generation logic reads. Skipped under Reduced Motion, same
                    // as the breathing pulse below — a static outline still appears instantly.
                    if !reduced_motion_enabled() {
                        let fade_in = CABasicAnimation::animationWithKeyPath(Some(&NSString::from_str("opacity")));
                        unsafe {
                            fade_in.setFromValue(Some(&*NSNumber::new_f64(0.0)));
                            fade_in.setToValue(Some(&*NSNumber::new_f64(1.0)));
                        }
                        fade_in.setDuration(request.config.fade_duration.as_secs_f64().min(0.3));
                        fade_in.setRemovedOnCompletion(true);
                        gradient_layer.addAnimation_forKey(&fade_in, Some(&NSString::from_str("luna-highlight-fadein")));
                    }

                    // Subtle breathing (spec §15: never aggressive flashing), and skipped
                    // entirely under Reduced Motion — a static glowing border still clearly
                    // marks the target without any animation.
                    if request.config.pulse_count > 0 && !reduced_motion_enabled() {
                        let breathe = CABasicAnimation::animationWithKeyPath(Some(&NSString::from_str("opacity")));
                        unsafe {
                            breathe.setFromValue(Some(&*NSNumber::new_f64(1.0)));
                            breathe.setToValue(Some(&*NSNumber::new_f64(0.72)));
                        }
                        breathe.setDuration(request.config.pulse_duration.as_secs_f64());
                        breathe.setAutoreverses(true);
                        breathe.setRepeatCount(request.config.pulse_count as f32);
                        breathe.setRemovedOnCompletion(true);
                        gradient_layer.addAnimation_forKey(&breathe, Some(&NSString::from_str("luna-highlight-breathe")));
                    }

                    panel.orderFrontRegardless();

                    STATE.with(|cell| {
                        if let Some(s) = cell.borrow_mut().as_mut() {
                            s.displayed_generation = Some(request.highlight_generation);
                            s.fade_duration = request.config.fade_duration;
                        }
                    });

                    Ok(())
                })();
                let _ = tx.send(result);
            });

            if dispatch.is_err() {
                return Err(NativeOverlayError::MainThreadDispatchFailed);
            }
            rx.await.map_err(|_| NativeOverlayError::MainThreadDispatchFailed)?
        })
    }

    /// Phase 9G: fades out (spec §15's "... -> Fade out" lifecycle) rather than disappearing
    /// instantly — but the fade happens in a **detached** delayed dispatch, never inside the
    /// future this method returns. `OverlayManager` (and every controller.rs call site that
    /// awaits `cancel_session`/`hide`) must keep observing exactly the same latency as before
    /// Phase 9G — target-overlay invalidation is on the hot path of every meaningful screen
    /// transition/turn, unlike the edge gradient's session-teardown-only `hide()`. The detached
    /// task re-checks `displayed_generation == Some(generation)` immediately before the actual
    /// `orderOut` (main-thread again), so if a newer highlight has already taken over by the time
    /// the fade finishes, this is a safe no-op — the exact same generation guard `manager.rs`'s
    /// own tests already prove, just also applied to this delayed step.
    fn hide(&self, generation: u64) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), NativeOverlayError>> + Send + '_>> {
        Box::pin(async move {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let app_for_fade_out = self.app.clone();
            let dispatch = self.app.run_on_main_thread(move || {
                let mut fade_duration = None;
                STATE.with(|cell| {
                    let mut state = cell.borrow_mut();
                    if let Some(s) = state.as_mut() {
                        if s.displayed_generation == Some(generation) {
                            let reduced_motion = reduced_motion_enabled();
                            // Capped: the fade must never meaningfully outlast a fast sequence of
                            // target replacements (spec §15 "smooth new highlight" transitions).
                            let duration = s.fade_duration.as_secs_f64().min(0.3);
                            if !reduced_motion {
                                let fade_out = CABasicAnimation::animationWithKeyPath(Some(&NSString::from_str("opacity")));
                                unsafe {
                                    fade_out.setFromValue(Some(&*NSNumber::new_f64(1.0)));
                                    fade_out.setToValue(Some(&*NSNumber::new_f64(0.0)));
                                }
                                fade_out.setDuration(duration);
                                fade_out.setRemovedOnCompletion(false);
                                s.gradient_layer.addAnimation_forKey(&fade_out, Some(&NSString::from_str("luna-highlight-fadeout")));
                                fade_duration = Some(duration);
                            } else {
                                s.panel.orderOut(None);
                                s.gradient_layer.removeAllAnimations();
                                s.displayed_generation = None;
                            }
                        }
                    }
                });
                let _ = tx.send(Ok(()));

                if let Some(duration) = fade_duration {
                    let app_for_delayed_order_out = app_for_fade_out.clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_secs_f64(duration)).await;
                        let _ = app_for_delayed_order_out.run_on_main_thread(move || {
                            STATE.with(|cell| {
                                let mut state = cell.borrow_mut();
                                if let Some(s) = state.as_mut() {
                                    if s.displayed_generation == Some(generation) {
                                        s.panel.orderOut(None);
                                        s.gradient_layer.removeAllAnimations();
                                        s.displayed_generation = None;
                                    }
                                }
                            });
                        });
                    });
                }
            });
            if dispatch.is_err() {
                return Err(NativeOverlayError::MainThreadDispatchFailed);
            }
            rx.await.map_err(|_| NativeOverlayError::MainThreadDispatchFailed)?
        })
    }
}
