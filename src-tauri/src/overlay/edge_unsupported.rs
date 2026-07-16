use crate::overlay::edge_backend::{NativeEdgeOverlayBackend, NativeEdgeOverlayError, NativeEdgeRequest};
use std::future::Future;
use std::pin::Pin;

/// Non-macOS placeholder: truthfully reports edge-overlay rendering is not implemented on this
/// platform, rather than fabricating a native window.
pub struct MacosEdgeOverlayBackend;

impl MacosEdgeOverlayBackend {
    pub fn new(_app: tauri::AppHandle) -> Self {
        Self
    }
}

impl NativeEdgeOverlayBackend for MacosEdgeOverlayBackend {
    fn show(&self, _request: NativeEdgeRequest) -> Pin<Box<dyn Future<Output = Result<(), NativeEdgeOverlayError>> + Send + '_>> {
        Box::pin(async move { Err(NativeEdgeOverlayError::NativeOperationFailed("edge overlay rendering is not implemented on this platform".into())) })
    }
    fn hide(&self) -> Pin<Box<dyn Future<Output = Result<(), NativeEdgeOverlayError>> + Send + '_>> {
        Box::pin(async move { Ok(()) })
    }
}
