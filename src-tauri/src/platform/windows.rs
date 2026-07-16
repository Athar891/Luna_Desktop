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
