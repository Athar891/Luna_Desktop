//! Thin Tauri adapter over `capture`'s macOS Screen Recording permission (TCC) status —
//! deliberately **separate** from `commands::permissions` (Luna's own SQLite-backed in-app
//! consent ledger, an unrelated bookkeeping concern; see the Phase 8B.1 audit report for why
//! conflating the two was the actual root cause of the native Screen Recording prompt never
//! being reachable). Nothing here touches `DbState`.
use serde::Serialize;

/// Coarse, serializable status. A plain `bool` would work too, but a named wire type keeps the
/// contract self-documenting and leaves room for a future third state if CoreGraphics ever
/// exposes one — it currently doesn't: `CGPreflightScreenCaptureAccess`/
/// `CGRequestScreenCaptureAccess` are both plain `bool`, so this is presently an exhaustive
/// two-state mapping, never a fabricated third value.
#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum ScreenCapturePermissionStatus {
    Granted,
    Denied,
}

impl From<bool> for ScreenCapturePermissionStatus {
    fn from(granted: bool) -> Self {
        if granted {
            Self::Granted
        } else {
            Self::Denied
        }
    }
}

/// Read-only status read — safe to call as often as needed, never prompts, never touches Luna's
/// SQLite permission table. Wraps the real `capture::screen_capture_permission_granted`
/// (`CGPreflightScreenCaptureAccess`).
#[tauri::command]
pub fn get_screen_capture_permission_status() -> ScreenCapturePermissionStatus {
    crate::capture::screen_capture_permission_granted().into()
}

/// Triggers the real macOS Screen Recording consent dialog (a no-op that just returns the
/// current status if already granted). This is the **only** call site of
/// `capture::request_screen_capture_permission` in the whole application — it must only ever run
/// in direct response to an explicit user click (see `DebugOverlayPanel.tsx`), never from
/// startup, a capture loop, `CaptureSourceCoordinator`, revalidation, or any other background
/// path (see the Phase 8B.1 audit report for why the native request was previously unreachable
/// at all, which is a distinct problem from this guard).
#[tauri::command]
pub fn request_screen_capture_permission() -> ScreenCapturePermissionStatus {
    crate::capture::request_screen_capture_permission().into()
}

/// Phase 9G: deep-links into System Settings' Privacy & Security pane for the two OS permissions
/// Live Share depends on. `pane` is matched against a **fixed** two-value allow-list — never
/// interpolated into the opened URL/argument, so this can never become an arbitrary-URL/shell
/// primitive regardless of what a caller passes.
#[tauri::command]
pub fn open_privacy_settings(pane: String) -> Result<(), String> {
    let url = match pane.as_str() {
        "screen_recording" => "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
        "microphone" => "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
        other => return Err(format!("unknown privacy pane: {other}")),
    };
    open_url(url)
}

#[cfg(target_os = "macos")]
fn open_url(url: &'static str) -> Result<(), String> {
    // `open <fixed-url>` — no shell involved (`Command` execs the binary directly), and `url` is
    // always one of the two literal constants above, never caller-controlled input.
    std::process::Command::new("open").arg(url).spawn().map(|_| ()).map_err(|e| e.to_string())
}

#[cfg(not(target_os = "macos"))]
fn open_url(_url: &'static str) -> Result<(), String> {
    Err("opening System Settings is only supported on macOS".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_pane_is_rejected_without_touching_the_shell() {
        assert!(open_privacy_settings("not_a_real_pane".into()).is_err());
    }

    /// Deterministic and CI-safe: proves the `bool -> status` mapping itself, independent of the
    /// real native TCC state (which CI cannot control and this test never touches). The native
    /// `CGPreflightScreenCaptureAccess`/`CGRequestScreenCaptureAccess` calls themselves are
    /// manual-verification-only — see `capture::macos`'s own `native_verification_*` tests for
    /// that pattern.
    #[test]
    fn status_maps_true_to_granted_and_false_to_denied() {
        assert_eq!(ScreenCapturePermissionStatus::from(true), ScreenCapturePermissionStatus::Granted);
        assert_eq!(ScreenCapturePermissionStatus::from(false), ScreenCapturePermissionStatus::Denied);
    }

    /// Guards against a future refactor accidentally reintroducing a `DbState`/`State<...>`
    /// parameter here — these commands must remain parameter-free wrappers over the native TCC
    /// read/request, never gaining a dependency on Luna's SQLite permission ledger.
    #[test]
    fn commands_take_no_arguments() {
        fn _assert_status_fn(_f: fn() -> ScreenCapturePermissionStatus) {}
        _assert_status_fn(get_screen_capture_permission_status);
        _assert_status_fn(request_screen_capture_permission);
    }
}
