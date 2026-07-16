use super::{CaptureBackend, CaptureError, CaptureSource, RawFrame};

pub fn screen_capture_permission_granted() -> bool {
    false
}

pub fn request_screen_capture_permission() -> bool {
    false
}

#[derive(Debug, Clone)]
pub struct CapturableWindow {
    pub window_id: u32,
    pub pid: u32,
    pub app_name: String,
    pub title: String,
}

pub fn list_capturable_windows() -> Result<Vec<CapturableWindow>, CaptureError> {
    Err(CaptureError::Unsupported("Screen capture isn't available on Windows yet.".into()))
}

pub struct WindowsCaptureBackend;

impl CaptureBackend for WindowsCaptureBackend {
    fn capture(&self, _source: &CaptureSource) -> Result<RawFrame, CaptureError> {
        Err(CaptureError::Unsupported("Screen capture isn't available on Windows yet.".into()))
    }
}
