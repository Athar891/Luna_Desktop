//! Native-window configuration and color-bridging helpers shared by the two independent overlay
//! presentation systems — `overlay::macos` (target highlight) and `overlay::edge_macos` (shared-
//! source edge gradient). Sharing this file, not the panels/state themselves, is deliberate:
//! the two overlays' *lifecycles* must never be combined (spec §17), but the "how do we
//! configure a click-through, non-activating, capture-excluded `NSPanel`" answer is identical
//! for both, and duplicating it would be the kind of drift a future maintainer could easily miss
//! keeping in sync.
use objc2::rc::Retained;
use objc2_app_kit::{NSWindowCollectionBehavior, NSWindowLevel, NSWorkspace};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::CGColor;

/// Above normal application windows, below modal panels (`NSModalPanelWindowLevel = 8`),
/// pop-up menus (`101`), and the screen saver level (`1000`) — chosen deliberately, not the
/// highest available level, so an overlay never covers a security dialog or other critical
/// system UI it has no business obscuring. `NSFloatingWindowLevel` (`3`) is the standard level
/// AppKit uses for tool/utility windows that must float above normal document windows without
/// claiming screen-saver-grade priority.
pub fn overlay_window_level() -> NSWindowLevel {
    objc2_app_kit::NSFloatingWindowLevel
}

/// - `CanJoinAllSpaces`: visible on whichever Space the user is currently on, not pinned to the
///   Space that was active when Luna started.
/// - `FullScreenAuxiliary`: allowed to appear alongside a full-screen target application instead
///   of being forced behind it.
/// - `Stationary`: excluded from window-dragging-between-Spaces gestures — this is a fixed
///   presentation layer, not a document window a user would drag around.
/// - `IgnoresCycle`: excluded from Cmd-` / Mission Control window cycling — not a real
///   application window from the user's point of view.
pub fn overlay_collection_behavior() -> NSWindowCollectionBehavior {
    NSWindowCollectionBehavior::CanJoinAllSpaces
        | NSWindowCollectionBehavior::FullScreenAuxiliary
        | NSWindowCollectionBehavior::Stationary
        | NSWindowCollectionBehavior::IgnoresCycle
}

/// Whether Reduced Motion is enabled system-wide (spec §15: respect it where technically
/// available) — checked fresh on every show, never cached, since the user can toggle it at any
/// time in System Settings.
pub fn reduced_motion_enabled() -> bool {
    unsafe { NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion() }
}

/// `CGColor` is a toll-free-bridged CoreFoundation type (`impl Message for CGColor`, confirmed
/// via `objc2-core-graphics`'s own trait impls) — CoreFoundation's `CFRetain`/`CFRelease` and
/// Objective-C's `-retain`/`-release` are the same operation for such types on Apple platforms,
/// so transferring the +1 retain count `CFRetained` already holds into `objc2::rc::Retained`
/// (the ownership type `NSArray::from_retained_slice` needs) via one raw-pointer hop is sound.
pub fn cf_color_to_retained(color: CFRetained<CGColor>) -> Retained<objc2::runtime::AnyObject> {
    let ptr = CFRetained::into_raw(color).as_ptr();
    let retained: Retained<CGColor> = unsafe { Retained::from_raw(ptr).expect("CGColor::new_generic_rgb never returns a null color") };
    unsafe { Retained::cast_unchecked(retained) }
}
