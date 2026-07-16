//! `press_key` — presses a single named key (with optional modifiers) via
//! `InputSynthesizer::key`. The keyboard counterpart to `click_element`'s mouse action; kept
//! separate from `type_text` (which sends unicode text) since a key press is a distinct action
//! with its own vocabulary (Return, Tab, arrow keys, ...).

use async_trait::async_trait;
use serde::Deserialize;

use crate::input::{Key, Modifiers};
use crate::skills::metadata::{PermissionSpec, PlatformSupport, RiskLevel};
use crate::skills::{SkillContext, SkillError, SkillInput, SkillMetadata, SkillOutcome, VerificationResult};

pub struct PressKeySkill {
    metadata: SkillMetadata,
}

impl Default for PressKeySkill {
    fn default() -> Self {
        Self {
            metadata: SkillMetadata {
                name: "press_key",
                description: "Presses a single key (return, tab, escape, backspace, delete, or an arrow key), with optional modifiers.",
                category: "ui_actuation",
                risk: RiskLevel::Destructive,
                permission: PermissionSpec { category: "computer_control" },
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "key": { "type": "string", "enum": ["return", "tab", "escape", "backspace", "delete", "up", "down", "left", "right"] },
                        "command": { "type": "boolean" },
                        "shift": { "type": "boolean" },
                        "option": { "type": "boolean" },
                        "control": { "type": "boolean" }
                    },
                    "required": ["key"]
                }),
                reversible: false,
                platforms: PlatformSupport::MACOS_ONLY,
                requires_frontmost_app: false,
            },
        }
    }
}

#[derive(Deserialize)]
struct PressKeyInput {
    key: String,
    #[serde(default)]
    command: bool,
    #[serde(default)]
    shift: bool,
    #[serde(default)]
    option: bool,
    #[serde(default)]
    control: bool,
}

fn parse_key(name: &str) -> Result<Key, SkillError> {
    match name {
        "return" => Ok(Key::Return),
        "tab" => Ok(Key::Tab),
        "escape" => Ok(Key::Escape),
        "backspace" => Ok(Key::Backspace),
        "delete" => Ok(Key::Delete),
        "up" => Ok(Key::ArrowUp),
        "down" => Ok(Key::ArrowDown),
        "left" => Ok(Key::ArrowLeft),
        "right" => Ok(Key::ArrowRight),
        other => Err(SkillError::ValidationFailed(format!("unknown key: {other}"))),
    }
}

#[async_trait]
impl crate::skills::Skill for PressKeySkill {
    fn metadata(&self) -> &SkillMetadata {
        &self.metadata
    }

    fn permission_scope(&self, _input: &SkillInput) -> String {
        "screen".to_string()
    }

    async fn validate(&self, input: &SkillInput, _ctx: &SkillContext) -> Result<(), SkillError> {
        let parsed: PressKeyInput =
            serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(format!("invalid press_key input: {e}")))?;
        parse_key(&parsed.key)?;
        Ok(())
    }

    async fn execute(&self, input: &SkillInput, ctx: &SkillContext) -> Result<SkillOutcome, SkillError> {
        let parsed: PressKeyInput = serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(e.to_string()))?;
        let key = parse_key(&parsed.key)?;
        let modifiers = Modifiers { command: parsed.command, shift: parsed.shift, option: parsed.option, control: parsed.control };
        ctx.input.key(key, modifiers).map_err(SkillError::from)?;
        Ok(SkillOutcome::success(format!("Pressed {}", parsed.key)))
    }

    async fn verify(&self, _input: &SkillInput, _outcome: &SkillOutcome, _ctx: &SkillContext) -> VerificationResult {
        // Same honest limitation as `type_text`: no targeted AX read exists yet to confirm the
        // key's effect (e.g. that Return actually submitted a form).
        VerificationResult::Unverified { reason: "no targeted AX read exists yet to confirm the key press's effect".into() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_documented_key_name() {
        for name in ["return", "tab", "escape", "backspace", "delete", "up", "down", "left", "right"] {
            assert!(parse_key(name).is_ok(), "expected {name} to parse");
        }
    }

    #[test]
    fn rejects_unknown_key_names() {
        assert!(parse_key("f13").is_err());
    }
}
