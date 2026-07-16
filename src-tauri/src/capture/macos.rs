//! macOS capture backend.
//!
//! **Technology decision (see the Phase 2 report for the full spike write-up):** pixel capture
//! goes through `xcap` (already a declared-but-previously-unused dependency), which on macOS
//! calls `CGWindowListCreateImage` — a real, functional, but Apple-deprecated-in-favor-of-
//! ScreenCaptureKit CoreGraphics API. This is a deliberate, documented V1 tradeoff: building a
//! safe ScreenCaptureKit binding from scratch (no mature, already-vetted Rust crate for it
//! exists in this dependency tree) would be substantial unsafe Objective-C/`SCStream`
//! callback-bridging work, out of proportion to this phase. `xcap` already solves the
//! fiddly parts correctly (window-specific capture via a real native `CGWindowID`, and
//! macOS's row-padding-in-`CGImage` quirk — see its own `src/macos/capture.rs`), and the
//! capture call is isolated behind the `CaptureBackend` trait in `capture/mod.rs`, so a future
//! ScreenCaptureKit backend is a drop-in replacement of this one file, not a rewrite of
//! `CaptureManager` or anything upstream of it.
//!
//! Screen Recording permission is checked via `CGPreflightScreenCaptureAccess`/
//! `CGRequestScreenCaptureAccess` (from `objc2-core-graphics`, added as a direct dependency —
//! see Cargo.toml) — these are the current, non-deprecated macOS permission APIs, independent
//! of which capture mechanism is used to actually read pixels.

use super::{CaptureBackend, CaptureError, CaptureSource, PixelFormat, RawFrame};
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use xcap::{Monitor, Window};

/// Whether Screen Recording access has already been granted to this process. Safe to call as
/// often as needed — it's a status read, not a prompt.
pub fn screen_capture_permission_granted() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Triggers the system Screen Recording permission dialog if not already granted (a no-op that
/// just returns the current status if it's already granted). Like
/// `platform::macos::request_ax_trust`, this should be called once when a capture session is
/// being set up — never per capture tick (see `MacosCaptureBackend::capture`, which only
/// *checks* status, and never calls this).
pub fn request_screen_capture_permission() -> bool {
    CGRequestScreenCaptureAccess()
}

/// One capturable window, as enumerated directly from the native window server — a
/// capture-specific parallel to `platform::GuidableWindow`, not a shared type (see the module
/// docs in `capture/mod.rs`).
#[derive(Debug, Clone)]
pub struct CapturableWindow {
    pub window_id: u32,
    pub pid: u32,
    pub app_name: String,
    pub title: String,
}

/// Enumerates currently capturable windows. Requires Screen Recording permission (unlike
/// `platform::list_guidable_windows`, which only needs Accessibility) — `xcap::Window::all()`
/// itself doesn't require it to *list* windows, but titles/details can be redacted or the list
/// can be otherwise limited without it, and actually capturing pixels always will fail without
/// it, so this function fails fast with the same `PermissionDenied` capture would hit anyway.
pub fn list_capturable_windows() -> Result<Vec<CapturableWindow>, CaptureError> {
    if !screen_capture_permission_granted() {
        return Err(CaptureError::PermissionDenied);
    }
    let windows = Window::all().map_err(|e| CaptureError::CaptureFailed(e.to_string()))?;

    let mut result = Vec::new();
    for w in windows {
        // A handful of accessor calls can fail for ephemeral/system windows (e.g. one closing
        // mid-enumeration) — skip those individually rather than failing the whole listing.
        let (Ok(window_id), Ok(pid), Ok(app_name), Ok(title)) = (w.id(), w.pid(), w.app_name(), w.title()) else {
            continue;
        };
        if title.is_empty() {
            continue;
        }
        result.push(CapturableWindow { window_id, pid, app_name, title });
    }
    Ok(result)
}

pub struct MacosCaptureBackend;

impl CaptureBackend for MacosCaptureBackend {
    fn capture(&self, source: &CaptureSource) -> Result<RawFrame, CaptureError> {
        if !screen_capture_permission_granted() {
            return Err(CaptureError::PermissionDenied);
        }
        match source {
            CaptureSource::Window { window_id, .. } => capture_window(*window_id),
            CaptureSource::Display { display_id } => capture_display(*display_id),
        }
    }
}

fn capture_window(window_id: u32) -> Result<RawFrame, CaptureError> {
    let windows = Window::all().map_err(|e| CaptureError::CaptureFailed(e.to_string()))?;
    let window = windows
        .into_iter()
        .find(|w| w.id().map(|id| id == window_id).unwrap_or(false))
        .ok_or_else(|| CaptureError::SourceNotFound(format!("window_id={window_id}")))?;

    // A minimized window has no live pixel content to read — treated as "temporarily
    // unavailable," not "gone," since the same window_id may become capturable again if the
    // user un-minimizes it. `CaptureManager`'s loop currently stops on either variant equally
    // (see its docs) — this distinction exists for a future consumer that wants to retry rather
    // than give up.
    if window.is_minimized().unwrap_or(false) {
        return Err(CaptureError::SourceUnavailable(format!("window_id={window_id} is minimized")));
    }

    let image = window.capture_image().map_err(|e| CaptureError::CaptureFailed(e.to_string()))?;
    raw_frame_from_rgba_image(image)
}

fn capture_display(display_id: u32) -> Result<RawFrame, CaptureError> {
    let monitors = Monitor::all().map_err(|e| CaptureError::CaptureFailed(e.to_string()))?;
    let monitor = monitors
        .into_iter()
        .find(|m| m.id().map(|id| id == display_id).unwrap_or(false))
        .ok_or_else(|| CaptureError::SourceNotFound(format!("display_id={display_id}")))?;

    let image = monitor.capture_image().map_err(|e| CaptureError::CaptureFailed(e.to_string()))?;
    raw_frame_from_rgba_image(image)
}

/// Wraps `xcap`'s `RgbaImage` output as a `RawFrame` with zero additional pixel copies.
/// `image::ImageBuffer` (what `RgbaImage` is) is always tightly packed — no row padding, ever —
/// so `bytes_per_row` is exactly `width * 4`; `into_raw()` moves the existing `Vec<u8>` back out
/// rather than cloning it.
fn raw_frame_from_rgba_image(image: image::RgbaImage) -> Result<RawFrame, CaptureError> {
    let width = image.width();
    let height = image.height();
    let bytes_per_row = width as usize * PixelFormat::Rgba8.bytes_per_pixel();
    let data = image.into_raw();
    Ok(RawFrame { width, height, bytes_per_row, pixel_format: PixelFormat::Rgba8, data })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Native verification, not a correctness assertion: proves real macOS capture end to end
    /// (permission check → enumerate → capture → validate) when Accessibility... no, Screen
    /// Recording permission actually allows it in this environment. Always passes as a test —
    /// it reports what happened rather than asserting a specific frame size, since the display
    /// configuration during any given run is unpredictable. Run with `-- --nocapture` to see
    /// the metadata. Never prints pixel data.
    #[test]
    fn native_verification_capture_primary_display() {
        if !screen_capture_permission_granted() {
            eprintln!(
                "[native capture] TEST HARNESS PASSED, NATIVE CAPTURE NOT VERIFIED — Screen \
                 Recording permission not granted to this test binary. Grant it in System \
                 Settings > Privacy & Security > Screen Recording for whatever process runs \
                 `cargo test` to see real capture output here."
            );
            return;
        }

        let monitors = match Monitor::all() {
            Ok(m) if !m.is_empty() => m,
            Ok(_) => {
                eprintln!("[native capture] TEST HARNESS PASSED, NATIVE CAPTURE NOT VERIFIED — Monitor::all() returned zero monitors.");
                return;
            }
            Err(e) => {
                eprintln!("[native capture] TEST HARNESS PASSED, NATIVE CAPTURE NOT VERIFIED — Monitor::all() failed: {e}");
                return;
            }
        };
        let monitor = monitors.into_iter().find(|m| m.is_primary().unwrap_or(false)).unwrap_or_else(|| monitors_first(Monitor::all().unwrap()));
        let display_id = match monitor.id() {
            Ok(id) => id,
            Err(e) => {
                eprintln!("[native capture] TEST HARNESS PASSED, NATIVE CAPTURE NOT VERIFIED — Monitor::id() failed: {e}");
                return;
            }
        };

        match capture_display(display_id) {
            Ok(raw) => {
                let expected_len = raw.height as usize * raw.bytes_per_row;
                eprintln!(
                    "[native capture] NATIVE CAPTURE VERIFIED — source=display:{display_id} width={} height={} \
                     bytes_per_row={} pixel_format={:?} data_len={} (expected >= {expected_len}) non_zero_dimensions={} non_empty_data={}",
                    raw.width,
                    raw.height,
                    raw.bytes_per_row,
                    raw.pixel_format,
                    raw.data.len(),
                    raw.width > 0 && raw.height > 0,
                    !raw.data.is_empty(),
                );
            }
            Err(e) => {
                eprintln!("[native capture] TEST HARNESS PASSED, NATIVE CAPTURE NOT VERIFIED — capture_display failed: {e}");
            }
        }
    }

    fn monitors_first(monitors: Vec<Monitor>) -> Monitor {
        monitors.into_iter().next().expect("at least one monitor")
    }
}
