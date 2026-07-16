//! Primitive skills: no sub-skill dependencies, each touching exactly one system boundary (an AX
//! read, one filesystem move, one click, one app launch). See `docs/skill-engine.md` §6.2.

mod click_element;
mod focus_window;
/// `pub(crate)`, not private — `skills::capabilities::LaunchAppCapability` (12C) reuses
/// `launch_app::{app_display_name, is_frontmost}` directly rather than duplicating them.
pub(crate) mod launch_app;
mod move_files;
mod observe_ui;
mod press_key;
mod reveal_in_finder;
mod type_text;

use std::sync::Arc;

use super::registry::SkillRegistry;

// Re-exported so `skills::composite` can reuse these stateless structs directly as composite
// steps rather than depending on registry construction order.
pub use click_element::ClickElementSkill;
pub use focus_window::FocusWindowSkill;
pub use launch_app::LaunchAppSkill;
pub use move_files::MoveFilesSkill;
pub use observe_ui::ObserveUiSkill;
pub use press_key::PressKeySkill;
pub use reveal_in_finder::RevealInFinderSkill;
pub use type_text::TypeTextSkill;

/// Registers every primitive skill. Called once at startup from `lib.rs`.
pub fn register_all(registry: &mut SkillRegistry) {
    registry.register(Arc::new(observe_ui::ObserveUiSkill::default()));
    registry.register(Arc::new(launch_app::LaunchAppSkill::default()));
    registry.register(Arc::new(focus_window::FocusWindowSkill::default()));
    registry.register(Arc::new(reveal_in_finder::RevealInFinderSkill::default()));
    registry.register(Arc::new(move_files::MoveFilesSkill::default()));
    registry.register(Arc::new(click_element::ClickElementSkill::default()));
    registry.register(Arc::new(type_text::TypeTextSkill::default()));
    registry.register(Arc::new(press_key::PressKeySkill::default()));
}
