//! Net-new actuation layer: mouse/keyboard synthesis. Nothing in the codebase clicked or typed
//! before Phase 10 — `platform` reads the accessibility tree, `overlay` draws highlights, and
//! both explicitly disclaim ever touching input. See `docs/skill-engine.md` §11.
//!
//! Follows the same `trait + macos-real + <os>-unsupported-stub` shape already used by
//! `capture::CaptureBackend`, `overlay::NativeOverlayBackend`, and
//! `coordinate_mapping::DisplayTopologyProvider`.
//!
//! `dead_code`/`unused_imports` allowed for the same reason `skills` carries the same allow at
//! its own introduction: `NullInputSynthesizer` is still what's wired into `lib.rs` until Phase
//! 10C's primitive skills are registered and actually call through this trait.
#![allow(dead_code, unused_imports)]

#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(target_os = "macos"))]
mod windows;

#[cfg(target_os = "macos")]
pub use macos::MacosInputSynthesizer;
#[cfg(not(target_os = "macos"))]
pub use windows::MacosInputSynthesizer;

/// A point in the same **global** coordinate space `platform::BoundingBox`/AX and `CGEvent`
/// mouse APIs both already share (points, not pixels; origin at the primary display's top-left) —
/// confirmed against Apple's own `CGEvent` docs ("mouseCursorPosition: the position of the mouse
/// cursor in global coordinates"), the identical space `BoundingBox`'s own doc comment describes.
/// Built directly from a `ResolvedTarget.bounds` center, never from
/// `coordinate_mapping::OverlayGeometry::target_local_bounds` — that type is **per-display-local**
/// (built for positioning the highlight *window*, a different consumer with a different
/// coordinate need) and would silently click the wrong location on any non-primary display if
/// used here instead.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayPoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
}

/// A minimal, platform-neutral key vocabulary — extended only as real skills need more keys
/// (per the phase brief's "one responsibility, extend only when needed" discipline).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Return,
    Tab,
    Escape,
    Backspace,
    Delete,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub command: bool,
    pub shift: bool,
    pub option: bool,
    pub control: bool,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum InputError {
    #[error("unsupported on this platform")]
    PlatformUnsupported,
    #[error("accessibility trust required for synthetic input")]
    AxTrustRequired,
    #[error("input synthesis failed: {0}")]
    Failed(String),
}

/// Synthesizes mouse/keyboard input. Every method requires AX trust on macOS (the same
/// `platform::ax_trusted()` gate that already unlocks synthetic input) — an untrusted call
/// returns `InputError::AxTrustRequired`, never a silent no-op.
pub trait InputSynthesizer: Send + Sync {
    fn move_cursor(&self, p: DisplayPoint) -> Result<(), InputError>;
    fn click(&self, p: DisplayPoint, button: MouseButton) -> Result<(), InputError>;
    fn type_text(&self, text: &str) -> Result<(), InputError>;
    fn key(&self, key: Key, modifiers: Modifiers) -> Result<(), InputError>;
}

/// Placeholder `InputSynthesizer` wired in `lib.rs` until Phase 10C adds a real macOS backend
/// (`CGEventPost` via `objc2-core-graphics`) and a Windows unsupported stub. Every method returns
/// `PlatformUnsupported` — never a silent no-op — so a skill that tries to actuate before 10C
/// lands fails loudly and unambiguously rather than appearing to succeed.
pub struct NullInputSynthesizer;

impl InputSynthesizer for NullInputSynthesizer {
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

/// One recorded call to a `FakeInputSynthesizer` — for tests to assert against.
#[derive(Debug, Clone, PartialEq)]
pub enum RecordedInput {
    MoveCursor(DisplayPoint),
    Click(DisplayPoint, MouseButton),
    TypeText(String),
    Key(Key, Modifiers),
}

/// Test double: records every call, produces zero real OS effect, never fails. The test double
/// for every `skills::` unit test that needs to assert an actuating skill did (or didn't) try to
/// synthesize input — real backends are exercised only by the 10I end-to-end real-Mac pass.
#[derive(Default)]
pub struct FakeInputSynthesizer {
    pub calls: std::sync::Mutex<Vec<RecordedInput>>,
}

impl FakeInputSynthesizer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn calls(&self) -> Vec<RecordedInput> {
        self.calls.lock().expect("FakeInputSynthesizer mutex poisoned").clone()
    }
}

impl InputSynthesizer for FakeInputSynthesizer {
    fn move_cursor(&self, p: DisplayPoint) -> Result<(), InputError> {
        self.calls.lock().expect("FakeInputSynthesizer mutex poisoned").push(RecordedInput::MoveCursor(p));
        Ok(())
    }

    fn click(&self, p: DisplayPoint, button: MouseButton) -> Result<(), InputError> {
        self.calls.lock().expect("FakeInputSynthesizer mutex poisoned").push(RecordedInput::Click(p, button));
        Ok(())
    }

    fn type_text(&self, text: &str) -> Result<(), InputError> {
        self.calls.lock().expect("FakeInputSynthesizer mutex poisoned").push(RecordedInput::TypeText(text.to_string()));
        Ok(())
    }

    fn key(&self, key: Key, modifiers: Modifiers) -> Result<(), InputError> {
        self.calls.lock().expect("FakeInputSynthesizer mutex poisoned").push(RecordedInput::Key(key, modifiers));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_records_every_call_kind() {
        let fake = FakeInputSynthesizer::new();
        fake.move_cursor(DisplayPoint { x: 1.0, y: 2.0 }).unwrap();
        fake.click(DisplayPoint { x: 3.0, y: 4.0 }, MouseButton::Left).unwrap();
        fake.type_text("hello").unwrap();
        fake.key(Key::Return, Modifiers::default()).unwrap();
        assert_eq!(fake.calls().len(), 4);
    }

    #[test]
    fn null_synthesizer_always_reports_unsupported() {
        let null = NullInputSynthesizer;
        assert!(matches!(null.move_cursor(DisplayPoint { x: 0.0, y: 0.0 }), Err(InputError::PlatformUnsupported)));
        assert!(matches!(null.click(DisplayPoint { x: 0.0, y: 0.0 }, MouseButton::Left), Err(InputError::PlatformUnsupported)));
        assert!(matches!(null.type_text("x"), Err(InputError::PlatformUnsupported)));
        assert!(matches!(null.key(Key::Tab, Modifiers::default()), Err(InputError::PlatformUnsupported)));
    }
}
