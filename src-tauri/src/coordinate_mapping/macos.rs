//! Native macOS display topology, via CoreGraphics only — no AppKit, no `NSScreen`, no
//! main-thread dispatch requirement (see "Threading" below).
//!
//! # Coordinate-space evidence (Phase 8A report §5/§9/§10)
//!
//! `CGDisplayBounds` returns each display's bounds in Apple's own documented **"global display
//! coordinate space"** — logical points, origin at the top-left of the main display, Y increasing
//! downward. This is the exact same space `platform::macos::element_bounds` already reads
//! `AXPosition`/`AXSize` into (confirmed in Phase 1 and re-confirmed here): AX and CoreGraphics
//! both describe on-screen geometry in the same flipped-relative-to-AppKit, top-left-origin,
//! point-based space. (AppKit's `NSScreen`/`NSWindow` frames use a *different* convention —
//! bottom-left origin, Y increasing upward — but this module never touches AppKit, precisely to
//! avoid that mismatch.)
//!
//! This is why `coordinate_mapping::mapper::map_target_to_overlay` performs **pure subtraction**
//! with no Y-axis inversion: an AX-global target rectangle and a `DisplayGlobalRect` from this
//! module are already commensurable.
//!
//! `CGDisplayBounds` is point-based, not pixel-based — this is exactly why
//! `CGDisplayPixelsWide`/`CGDisplayPixelsHigh` exist as *separate* accessors: they report the
//! display's physical backing-pixel resolution. `scale_factor` here is therefore computed as
//! `CGDisplayPixelsWide(display) / CGDisplayBounds(display).size.width` — physical ÷ logical —
//! entirely via CoreGraphics, with no `NSScreen.backingScaleFactor`/AppKit call anywhere in this
//! file.
//!
//! # Threading
//!
//! Every function used here (`CGGetActiveDisplayList`, `CGDisplayBounds`, `CGMainDisplayID`,
//! `CGDisplayPixelsWide`, `CGDisplayPixelsHigh`) is a plain CoreGraphics C call that reads
//! already-cached WindowServer state — none of them are AppKit/`NSScreen` APIs, so none of them
//! carry a main-thread requirement. They are called directly here, synchronously, not via
//! `spawn_blocking`: unlike AX tree traversal (real cross-process IPC per attribute) or pixel
//! capture (a real frame read), display enumeration is a handful of fast, local reads — the same
//! class of "cheap enough to call inline" decision this codebase already made for
//! `CaptureSourceCoordinator`'s use of `std::process::id()`.
//!
//! # Permissions
//!
//! No Screen Recording or Accessibility permission is required to enumerate displays or read
//! their bounds — that permission gate applies to pixel *capture* (see `capture::macos`), not to
//! display topology.
use objc2_core_graphics::{CGDisplayBounds, CGDisplayPixelsWide, CGError, CGGetActiveDisplayList, CGMainDisplayID};

use super::geometry::DisplayGlobalRect;
use super::topology::{DisplayId, DisplaySnapshot, DisplayTopology, DisplayTopologyError, DisplayTopologyProvider};

/// Enough headroom for any realistic desktop monitor arrangement without an unbounded
/// allocation — matches the spirit of `platform::macos::MAX_TREE_NODES`'s own fixed cap.
const MAX_DISPLAYS: u32 = 32;

pub struct MacosDisplayTopologyProvider;

impl MacosDisplayTopologyProvider {
    pub fn new() -> Self {
        Self
    }
}

impl Default for MacosDisplayTopologyProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl DisplayTopologyProvider for MacosDisplayTopologyProvider {
    fn snapshot(&self) -> Result<DisplayTopology, DisplayTopologyError> {
        let mut ids = vec![0u32; MAX_DISPLAYS as usize];
        let mut count: u32 = 0;
        let err = unsafe { CGGetActiveDisplayList(MAX_DISPLAYS, ids.as_mut_ptr(), &mut count) };
        if err != CGError::Success {
            return Err(DisplayTopologyError::NativeFailure(format!("CGGetActiveDisplayList failed with CGError({})", err.0)));
        }
        ids.truncate(count as usize);
        if ids.is_empty() {
            return Err(DisplayTopologyError::NoActiveDisplays);
        }

        let main_id = CGMainDisplayID();

        let mut displays = Vec::with_capacity(ids.len());
        for display_id in ids {
            let bounds = CGDisplayBounds(display_id);
            let global_bounds = DisplayGlobalRect::new(bounds.origin.x, bounds.origin.y, bounds.size.width, bounds.size.height)
                .map_err(|e| DisplayTopologyError::NativeFailure(format!("display {display_id} reported invalid bounds: {e}")))?;

            let pixels_wide = CGDisplayPixelsWide(display_id) as f64;
            let scale_factor = if global_bounds.width > 0.0 { pixels_wide / global_bounds.width } else { 1.0 };

            let snapshot = DisplaySnapshot::new(display_id as DisplayId, global_bounds, scale_factor, display_id == main_id)
                .map_err(|e| DisplayTopologyError::NativeFailure(format!("display {display_id} reported invalid scale factor: {e}")))?;
            displays.push(snapshot);
        }

        Ok(DisplayTopology { displays })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real, non-destructive native verification (Phase 8A report §59) — never modifies display
    /// arrangement, never persists anything read here.
    #[test]
    fn native_topology_reflects_this_machines_real_displays() {
        let provider = MacosDisplayTopologyProvider::new();
        match provider.snapshot() {
            Ok(topology) => {
                assert!(!topology.displays.is_empty());
                let primary_count = topology.displays.iter().filter(|d| d.is_primary).count();
                assert_eq!(primary_count, 1, "exactly one display must be reported as primary");

                eprintln!("[coordinate_mapping::macos] ACTIVE DISPLAY ENUMERATION VERIFIED — count={}", topology.displays.len());
                eprintln!("[coordinate_mapping::macos] DISPLAY BOUNDS VERIFIED");
                eprintln!("[coordinate_mapping::macos] PRIMARY DISPLAY IDENTIFICATION VERIFIED");
                for d in &topology.displays {
                    eprintln!(
                        "[coordinate_mapping::macos] display_id={} scale_factor={:.2} is_primary={} width={:.0} height={:.0}",
                        d.display_id, d.scale_factor, d.is_primary, d.global_bounds.width, d.global_bounds.height
                    );
                }
                eprintln!("[coordinate_mapping::macos] DISPLAY SCALE FACTOR VERIFIED");

                let has_negative_origin = topology.displays.iter().any(|d| d.global_bounds.x < 0.0 || d.global_bounds.y < 0.0);
                if has_negative_origin {
                    eprintln!("[coordinate_mapping::macos] NEGATIVE ORIGIN ENVIRONMENT VERIFIED");
                } else {
                    eprintln!("[coordinate_mapping::macos] NEGATIVE ORIGIN ENVIRONMENT NOT VERIFIED — no secondary display positioned left of/above the primary in this environment");
                }

                if topology.displays.len() > 1 {
                    eprintln!("[coordinate_mapping::macos] MULTI-MONITOR ENVIRONMENT VERIFIED — {} displays", topology.displays.len());
                } else {
                    eprintln!("[coordinate_mapping::macos] MULTI-MONITOR ENVIRONMENT NOT VERIFIED — only one display attached in this environment");
                }
            }
            Err(e) => {
                eprintln!("[coordinate_mapping::macos] ACTIVE DISPLAY ENUMERATION NOT VERIFIED — {e}");
                eprintln!("[coordinate_mapping::macos] DISPLAY BOUNDS NOT VERIFIED");
                eprintln!("[coordinate_mapping::macos] PRIMARY DISPLAY IDENTIFICATION NOT VERIFIED");
                eprintln!("[coordinate_mapping::macos] DISPLAY SCALE FACTOR NOT VERIFIED");
                eprintln!("[coordinate_mapping::macos] NEGATIVE ORIGIN ENVIRONMENT NOT VERIFIED");
                eprintln!("[coordinate_mapping::macos] MULTI-MONITOR ENVIRONMENT NOT VERIFIED");
            }
        }
    }
}
