use super::topology::{DisplayTopology, DisplayTopologyError, DisplayTopologyProvider};

/// Non-macOS placeholder: truthfully reports no display topology is available on this platform,
/// rather than fabricating one.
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
        Err(DisplayTopologyError::NativeFailure("display topology is not implemented on this platform".into()))
    }
}
