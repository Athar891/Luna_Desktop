use super::{GuidableWindow, UiNode};

pub fn ax_trusted() -> bool {
    false
}

pub fn request_ax_trust() -> bool {
    false
}

pub fn list_guidable_windows() -> Result<Vec<GuidableWindow>, String> {
    Err("Screen Guidance Mode isn't available on Windows yet.".into())
}

pub fn read_window_summary(_pid: i32, _window_title: &str) -> Result<String, String> {
    Err("Screen Guidance Mode isn't available on Windows yet.".into())
}

pub fn read_focused_window_of_frontmost_app() -> Result<(GuidableWindow, String), String> {
    Err("Screen Guidance Mode isn't available on Windows yet.".into())
}

pub fn read_window_tree(_pid: i32, _window_title: &str) -> Result<Vec<UiNode>, String> {
    Err("Screen Guidance Mode isn't available on Windows yet.".into())
}

/// Mirrors `macos::AxWindowLookupError` so `live_share::voice_session` can match on it
/// platform-independently.
#[derive(Debug, Clone, PartialEq)]
pub enum AxWindowLookupError {
    PermissionUnavailable,
    PinnedWindowUnavailable,
    ReadError(String),
}

pub fn read_window_tree_for_pid(_pid: i32) -> Result<Vec<UiNode>, AxWindowLookupError> {
    Err(AxWindowLookupError::ReadError("Screen Guidance Mode isn't available on Windows yet.".into()))
}

pub fn read_focused_window_tree_of_frontmost_app() -> Result<(GuidableWindow, Vec<UiNode>), String> {
    Err("Screen Guidance Mode isn't available on Windows yet.".into())
}

/// No Windows resolver yet — `launch_app`/`focus_window` on this platform fall back to treating
/// whatever string they're given as already launchable (see call sites), matching this module's
/// existing "not yet available" posture for every other platform-specific feature here.
pub fn resolve_app_path(_name: &str) -> Option<String> {
    None
}

/// No Windows implementation yet — mirrors `resolve_app_path` above.
pub fn frontmost_app_name() -> Option<String> {
    None
}
