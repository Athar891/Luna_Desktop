//! `focus_window` — brings an already-open application to the front. Distinct from `launch_app`
//! in intent (switch to something already open vs. start a new instance) even though both
//! ultimately go through the same `tauri_plugin_opener::open_path` mechanism, which on macOS
//! activates an already-running app rather than relaunching it. Checks first whether the app is
//! already frontmost — a real, cheap early exit `launch_app` has no reason to make.

use async_trait::async_trait;
use serde::Deserialize;
use tauri_plugin_opener::OpenerExt;

use crate::skills::metadata::{PermissionSpec, PlatformSupport, RiskLevel};
use crate::skills::{SkillContext, SkillError, SkillInput, SkillMetadata, SkillOutcome, VerificationResult};

const VERIFY_ATTEMPTS: u32 = 3;
const VERIFY_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(400);

pub struct FocusWindowSkill {
    metadata: SkillMetadata,
}

impl Default for FocusWindowSkill {
    fn default() -> Self {
        Self {
            metadata: SkillMetadata {
                name: "focus_window",
                description: "Brings an already-open application (given its path) to the front.",
                category: "app_control",
                risk: RiskLevel::Reversible,
                permission: PermissionSpec { category: "computer_control" },
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "app_path": { "type": "string" } },
                    "required": ["app_path"]
                }),
                reversible: true,
                platforms: PlatformSupport::MACOS_ONLY,
                requires_frontmost_app: false,
            },
        }
    }
}

#[derive(Deserialize)]
struct FocusWindowInput {
    app_path: String,
}

fn app_display_name(app_path: &str) -> String {
    std::path::Path::new(app_path).file_stem().and_then(|s| s.to_str()).unwrap_or(app_path).to_string()
}

async fn is_frontmost(ctx: &SkillContext, expected: &str) -> bool {
    ctx.world.snapshot().await.map(|s| s.window.app_name.to_lowercase().contains(expected)).unwrap_or(false)
}

#[async_trait]
impl crate::skills::Skill for FocusWindowSkill {
    fn metadata(&self) -> &SkillMetadata {
        &self.metadata
    }

    fn permission_scope(&self, input: &SkillInput) -> String {
        serde_json::from_value::<FocusWindowInput>(input.0.clone()).map(|i| app_display_name(&i.app_path)).unwrap_or_else(|_| "global".to_string())
    }

    async fn validate(&self, input: &SkillInput, _ctx: &SkillContext) -> Result<(), SkillError> {
        let parsed: FocusWindowInput =
            serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(format!("invalid focus_window input: {e}")))?;
        if parsed.app_path.trim().is_empty() {
            return Err(SkillError::ValidationFailed("app_path must not be empty".into()));
        }
        Ok(())
    }

    async fn execute(&self, input: &SkillInput, ctx: &SkillContext) -> Result<SkillOutcome, SkillError> {
        let parsed: FocusWindowInput = serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(e.to_string()))?;
        let name = app_display_name(&parsed.app_path);

        if is_frontmost(ctx, &name.to_lowercase()).await {
            return Ok(SkillOutcome::success(format!("{name} was already frontmost")));
        }

        ctx.app.opener().open_path(&parsed.app_path, None::<&str>).map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(SkillOutcome::success(format!("Brought {name} to the front")))
    }

    async fn verify(&self, input: &SkillInput, _outcome: &SkillOutcome, ctx: &SkillContext) -> VerificationResult {
        let Ok(parsed) = serde_json::from_value::<FocusWindowInput>(input.0.clone()) else {
            return VerificationResult::Unverified { reason: "could not re-parse input for verification".into() };
        };
        let expected = app_display_name(&parsed.app_path).to_lowercase();
        for attempt in 0..VERIFY_ATTEMPTS {
            if is_frontmost(ctx, &expected).await {
                return VerificationResult::Verified;
            }
            if attempt + 1 < VERIFY_ATTEMPTS {
                tokio::time::sleep(VERIFY_RETRY_DELAY).await;
            }
        }
        VerificationResult::Unverified { reason: format!("{expected} did not become frontmost within the verification window") }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_name_strips_dot_app_extension() {
        assert_eq!(app_display_name("/Applications/Notes.app"), "Notes");
    }
}
