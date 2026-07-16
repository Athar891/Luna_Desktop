//! `type_text` — types unicode text into whatever currently has keyboard focus, via
//! `InputSynthesizer::type_text`. Does not itself resolve/click a field — composite skills
//! (`skills::composite`) sequence `click_element` before this one when a specific field needs
//! focusing first.

use async_trait::async_trait;
use serde::Deserialize;

use crate::skills::metadata::{PermissionSpec, PlatformSupport, RiskLevel};
use crate::skills::{SkillContext, SkillError, SkillInput, SkillMetadata, SkillOutcome, VerificationResult};

pub struct TypeTextSkill {
    metadata: SkillMetadata,
}

impl Default for TypeTextSkill {
    fn default() -> Self {
        Self {
            metadata: SkillMetadata {
                name: "type_text",
                description: "Types the given text into whatever currently has keyboard focus.",
                category: "ui_actuation",
                risk: RiskLevel::Destructive,
                permission: PermissionSpec { category: "computer_control" },
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "text": { "type": "string" } },
                    "required": ["text"]
                }),
                reversible: false,
                platforms: PlatformSupport::MACOS_ONLY,
                requires_frontmost_app: false,
            },
        }
    }
}

#[derive(Deserialize)]
struct TypeTextInput {
    text: String,
}

#[async_trait]
impl crate::skills::Skill for TypeTextSkill {
    fn metadata(&self) -> &SkillMetadata {
        &self.metadata
    }

    fn permission_scope(&self, _input: &SkillInput) -> String {
        "screen".to_string()
    }

    async fn validate(&self, input: &SkillInput, _ctx: &SkillContext) -> Result<(), SkillError> {
        let parsed: TypeTextInput =
            serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(format!("invalid type_text input: {e}")))?;
        if parsed.text.is_empty() {
            return Err(SkillError::ValidationFailed("text must not be empty".into()));
        }
        Ok(())
    }

    async fn execute(&self, input: &SkillInput, ctx: &SkillContext) -> Result<SkillOutcome, SkillError> {
        let parsed: TypeTextInput = serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(e.to_string()))?;
        ctx.input.type_text(&parsed.text).map_err(SkillError::from)?;
        Ok(SkillOutcome::success(format!("Typed {} character(s)", parsed.text.chars().count())))
    }

    async fn verify(&self, _input: &SkillInput, _outcome: &SkillOutcome, _ctx: &SkillContext) -> VerificationResult {
        // No targeted-field AX read exists yet to confirm the text landed in the right place —
        // honest `Unverified` rather than a fabricated `Verified`. A future phase that adds a
        // "read the focused field's AX value" primitive can tighten this.
        VerificationResult::Unverified { reason: "no targeted AX read exists yet to confirm where the text landed".into() }
    }
}
