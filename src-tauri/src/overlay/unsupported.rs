use crate::overlay::backend::{NativeHighlightRequest, NativeOverlayBackend, NativeOverlayError};
use std::future::Future;
use std::pin::Pin;

/// Non-macOS placeholder: truthfully reports overlay rendering is not implemented on this
/// platform, rather than fabricating a native window.
pub struct MacosOverlayBackend;

impl MacosOverlayBackend {
    pub fn new(_app: tauri::AppHandle) -> Self {
        Self
    }
}

impl NativeOverlayBackend for MacosOverlayBackend {
    fn show_highlight(&self, _request: NativeHighlightRequest) -> Pin<Box<dyn Future<Output = Result<(), NativeOverlayError>> + Send + '_>> {
        Box::pin(async move { Err(NativeOverlayError::NativeOperationFailed("overlay rendering is not implemented on this platform".into())) })
    }
    fn hide(&self, _generation: u64) -> Pin<Box<dyn Future<Output = Result<(), NativeOverlayError>> + Send + '_>> {
        Box::pin(async move { Ok(()) })
    }
}
