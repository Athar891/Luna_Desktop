//! Real macOS input synthesis via `CGEvent` (Quartz Event Services), reached through the
//! already-pinned `objc2-core-graphics` dependency (`Cargo.toml`'s `CGEvent`/`CGEventTypes`/
//! `CGRemoteOperation` features). Every call requires AX trust — the same `platform::ax_trusted()`
//! gate that already unlocks synthetic input on macOS — checked before any event is posted.
//!
//! `type_text` uses the standard macOS arbitrary-unicode typing trick: a keyboard event's virtual
//! keycode is irrelevant once `CGEvent::keyboard_set_unicode_string` sets its unicode payload —
//! this is how every macOS input-synthesis tool types characters with no direct keycode (accented
//! letters, emoji, non-Latin scripts), rather than requiring a full keycode table.

use std::ffi::c_ulong;

use objc2_core_foundation::CGPoint;
use objc2_core_graphics::{CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGKeyCode, CGMouseButton};

use crate::platform;

use super::{DisplayPoint, InputError, InputSynthesizer, Key, MouseButton, Modifiers};

#[derive(Default)]
pub struct MacosInputSynthesizer;

impl MacosInputSynthesizer {
    pub fn new() -> Self {
        Self
    }

    fn require_trust(&self) -> Result<(), InputError> {
        if platform::ax_trusted() {
            Ok(())
        } else {
            Err(InputError::AxTrustRequired)
        }
    }
}

fn to_cg_point(p: DisplayPoint) -> CGPoint {
    CGPoint::new(p.x, p.y)
}

fn to_cg_mouse_button(button: MouseButton) -> CGMouseButton {
    match button {
        MouseButton::Left => CGMouseButton::Left,
        MouseButton::Right => CGMouseButton::Right,
    }
}

fn mouse_event_types(button: MouseButton) -> (CGEventType, CGEventType) {
    match button {
        MouseButton::Left => (CGEventType::LeftMouseDown, CGEventType::LeftMouseUp),
        MouseButton::Right => (CGEventType::RightMouseDown, CGEventType::RightMouseUp),
    }
}

fn modifiers_to_flags(modifiers: Modifiers) -> CGEventFlags {
    let mut flags = CGEventFlags::empty();
    if modifiers.command {
        flags |= CGEventFlags::MaskCommand;
    }
    if modifiers.shift {
        flags |= CGEventFlags::MaskShift;
    }
    if modifiers.option {
        flags |= CGEventFlags::MaskAlternate;
    }
    if modifiers.control {
        flags |= CGEventFlags::MaskControl;
    }
    flags
}

/// Standard macOS virtual keycodes (Carbon `Events.h`'s well-known constants — there is no public
/// Rust binding for these; every macOS input-synthesis tool hardcodes the same table).
fn key_to_keycode(key: Key) -> CGKeyCode {
    match key {
        Key::Return => 0x24,
        Key::Tab => 0x30,
        Key::Escape => 0x35,
        Key::Backspace => 0x33,
        Key::Delete => 0x75,
        Key::ArrowLeft => 0x7B,
        Key::ArrowRight => 0x7C,
        Key::ArrowDown => 0x7D,
        Key::ArrowUp => 0x7E,
    }
}

impl InputSynthesizer for MacosInputSynthesizer {
    fn move_cursor(&self, p: DisplayPoint) -> Result<(), InputError> {
        self.require_trust()?;
        let event = CGEvent::new_mouse_event(None, CGEventType::MouseMoved, to_cg_point(p), CGMouseButton::Left)
            .ok_or_else(|| InputError::Failed("failed to create a mouse-moved event".into()))?;
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
        Ok(())
    }

    fn click(&self, p: DisplayPoint, button: MouseButton) -> Result<(), InputError> {
        self.require_trust()?;
        let point = to_cg_point(p);
        let cg_button = to_cg_mouse_button(button);
        let (down_type, up_type) = mouse_event_types(button);

        let down = CGEvent::new_mouse_event(None, down_type, point, cg_button)
            .ok_or_else(|| InputError::Failed("failed to create a mouse-down event".into()))?;
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&down));

        let up = CGEvent::new_mouse_event(None, up_type, point, cg_button)
            .ok_or_else(|| InputError::Failed("failed to create a mouse-up event".into()))?;
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&up));
        Ok(())
    }

    fn type_text(&self, text: &str) -> Result<(), InputError> {
        self.require_trust()?;
        let utf16: Vec<u16> = text.encode_utf16().collect();

        let down = CGEvent::new_keyboard_event(None, 0, true).ok_or_else(|| InputError::Failed("failed to create a keyboard-down event".into()))?;
        // Safety: `down` is a live, just-created `CGEvent`; `utf16` outlives this call and its
        // length exactly matches the buffer passed.
        unsafe {
            CGEvent::keyboard_set_unicode_string(Some(&down), utf16.len() as c_ulong, utf16.as_ptr());
        }
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&down));

        let up = CGEvent::new_keyboard_event(None, 0, false).ok_or_else(|| InputError::Failed("failed to create a keyboard-up event".into()))?;
        // Safety: same as above.
        unsafe {
            CGEvent::keyboard_set_unicode_string(Some(&up), utf16.len() as c_ulong, utf16.as_ptr());
        }
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&up));
        Ok(())
    }

    fn key(&self, key: Key, modifiers: Modifiers) -> Result<(), InputError> {
        self.require_trust()?;
        let keycode = key_to_keycode(key);
        let flags = modifiers_to_flags(modifiers);

        let down =
            CGEvent::new_keyboard_event(None, keycode, true).ok_or_else(|| InputError::Failed("failed to create a keyboard-down event".into()))?;
        CGEvent::set_flags(Some(&down), flags);
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&down));

        let up =
            CGEvent::new_keyboard_event(None, keycode, false).ok_or_else(|| InputError::Failed("failed to create a keyboard-up event".into()))?;
        CGEvent::set_flags(Some(&up), flags);
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&up));
        Ok(())
    }
}
