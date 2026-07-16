//! `reveal_in_finder` — reveals a file/folder in Finder via `tauri_plugin_opener`. Reversible
//! (opens a window; nothing is mutated).

use async_trait::async_trait;
use serde::Deserialize;
use tauri_plugin_opener::OpenerExt;

use crate::commands::actions::expand_tilde;
use crate::skills::metadata::{PermissionSpec, PlatformSupport, RiskLevel};
use crate::skills::{SkillContext, SkillError, SkillInput, SkillMetadata, SkillOutcome, VerificationResult};

pub struct RevealInFinderSkill {
    metadata: SkillMetadata,
}

impl Default for RevealInFinderSkill {
    fn default() -> Self {
        Self {
            metadata: SkillMetadata {
                name: "reveal_in_finder",
                description: "Reveals a file or folder in Finder.",
                category: "file_system",
                risk: RiskLevel::Reversible,
                permission: PermissionSpec { category: "computer_control" },
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"]
                }),
                reversible: true,
                platforms: PlatformSupport::MACOS_ONLY,
                requires_frontmost_app: false,
            },
        }
    }
}

#[derive(Deserialize)]
struct RevealInput {
    path: String,
}

#[async_trait]
impl crate::skills::Skill for RevealInFinderSkill {
    fn metadata(&self) -> &SkillMetadata {
        &self.metadata
    }

    fn permission_scope(&self, input: &SkillInput) -> String {
        serde_json::from_value::<RevealInput>(input.0.clone()).map(|i| i.path).unwrap_or_else(|_| "global".to_string())
    }

    async fn validate(&self, input: &SkillInput, _ctx: &SkillContext) -> Result<(), SkillError> {
        let parsed: RevealInput =
            serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(format!("invalid reveal_in_finder input: {e}")))?;
        let resolved = expand_tilde(&parsed.path);
        if !resolved.exists() {
            return Err(SkillError::PreconditionFailed(format!("path does not exist: {}", resolved.display())));
        }
        Ok(())
    }

    async fn execute(&self, input: &SkillInput, ctx: &SkillContext) -> Result<SkillOutcome, SkillError> {
        let parsed: RevealInput = serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(e.to_string()))?;
        let resolved = expand_tilde(&parsed.path);
        ctx.app.opener().reveal_item_in_dir(&resolved).map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(SkillOutcome::success(format!("Revealed {} in Finder", resolved.display())))
    }

    async fn verify(&self, _input: &SkillInput, _outcome: &SkillOutcome, _ctx: &SkillContext) -> VerificationResult {
        // Finder's window/selection state has no reliably observable AX signal worth chasing for
        // this primitive — honest `Unverified` rather than a fabricated `Verified`.
        VerificationResult::Unverified { reason: "Finder reveal has no reliably observable success signal".into() }
    }
}
