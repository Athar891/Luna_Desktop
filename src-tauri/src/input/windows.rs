//! Windows actuation stub — mirrors every `MacosInputSynthesizer` signature but implements
//! nothing yet, matching `platform::windows`'s own precedent for this codebase's
//! `trait + macos-real + windows-unsupported-stub` convention.

use super::{DisplayPoint, InputError, InputSynthesizer, Key, MouseButton, Modifiers};

#[derive(Default)]
pub struct MacosInputSynthesizer;

impl MacosInputSynthesizer {
    pub fn new() -> Self {
        Self
    }
}

impl InputSynthesizer for MacosInputSynthesizer {
    fn move_cursor(&self, _p: DisplayPoint) -> Result<(), InputError> {
        Err(InputError::PlatformUnsupported)
    }

    fn click(&self, _p: DisplayPoint, _button: MouseButton) -> Result<(), InputError> {
        Err(InputError::PlatformUnsupported)
    }

    fn type_text(&self, _text: &str) -> Result<(), InputError> {
        Err(InputError::PlatformUnsupported)
    }

    fn key(&self, _key: Key, _modifiers: Modifiers) -> Result<(), InputError> {
        Err(InputError::PlatformUnsupported)
    }
}
