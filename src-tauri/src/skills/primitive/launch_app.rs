//! `launch_app` — opens an application by path via the existing `tauri_plugin_opener` (already
//! registered in `lib.rs`). Reversible: the user can quit the app; nothing is destroyed.

use async_trait::async_trait;
use serde::Deserialize;
use tauri_plugin_opener::OpenerExt;

use crate::skills::metadata::{PermissionSpec, PlatformSupport, RiskLevel};
use crate::skills::{SkillContext, SkillError, SkillInput, SkillMetadata, SkillOutcome, VerificationResult};
use crate::world::WorldSnapshot;

/// How many best-effort frontmost-app checks `verify` makes before giving up as `Unverified` —
/// app launch timing varies and this is a best-effort check, not a hard requirement.
const VERIFY_ATTEMPTS: u32 = 3;
const VERIFY_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(400);

pub struct LaunchAppSkill {
    metadata: SkillMetadata,
}

impl Default for LaunchAppSkill {
    fn default() -> Self {
        Self {
            metadata: SkillMetadata {
                name: "launch_app",
                description: "Opens an application at the given path (e.g. \"/System/Applications/System Settings.app\").",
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
struct LaunchAppInput {
    app_path: String,
}

pub(crate) fn app_display_name(app_path: &str) -> String {
    std::path::Path::new(app_path).file_stem().and_then(|s| s.to_str()).unwrap_or(app_path).to_string()
}

/// Whether `snapshot`'s frontmost window already belongs to the app at `app_path` — the same
/// comparison `verify` below uses for its own success condition, also reused by
/// `capabilities::LaunchAppCapability::resolve` (12C, `docs/intelligent-planner.md` §7) to check
/// "already satisfied" *before* planning a launch, not just after acting.
pub(crate) fn is_frontmost(app_path: &str, snapshot: &WorldSnapshot) -> bool {
    snapshot.window.app_name.to_lowercase().contains(&app_display_name(app_path).to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_name_strips_dot_app_extension() {
        assert_eq!(app_display_name("/System/Applications/Safari.app"), "Safari");
    }

    #[test]
    fn display_name_handles_multi_word_app_names() {
        assert_eq!(app_display_name("/System/Applications/System Settings.app"), "System Settings");
    }

    #[test]
    fn display_name_falls_back_to_the_whole_string_when_unparseable() {
        assert_eq!(app_display_name(""), "");
    }
}

#[async_trait]
impl crate::skills::Skill for LaunchAppSkill {
    fn metadata(&self) -> &SkillMetadata {
        &self.metadata
    }

    fn permission_scope(&self, input: &SkillInput) -> String {
        serde_json::from_value::<LaunchAppInput>(input.0.clone()).map(|i| app_display_name(&i.app_path)).unwrap_or_else(|_| "global".to_string())
    }

    async fn validate(&self, input: &SkillInput, _ctx: &SkillContext) -> Result<(), SkillError> {
        let parsed: LaunchAppInput =
            serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(format!("invalid launch_app input: {e}")))?;
        if parsed.app_path.trim().is_empty() {
            return Err(SkillError::ValidationFailed("app_path must not be empty".into()));
        }
        Ok(())
    }

    async fn execute(&self, input: &SkillInput, ctx: &SkillContext) -> Result<SkillOutcome, SkillError> {
        let parsed: LaunchAppInput = serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(e.to_string()))?;
        ctx.app.opener().open_path(&parsed.app_path, None::<&str>).map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(SkillOutcome::success(format!("Opened {}", app_display_name(&parsed.app_path))))
    }

    async fn verify(&self, input: &SkillInput, _outcome: &SkillOutcome, ctx: &SkillContext) -> VerificationResult {
        let Ok(parsed) = serde_json::from_value::<LaunchAppInput>(input.0.clone()) else {
            return VerificationResult::Unverified { reason: "could not re-parse input for verification".into() };
        };
        for attempt in 0..VERIFY_ATTEMPTS {
            if let Ok(snapshot) = ctx.world.snapshot().await {
                if is_frontmost(&parsed.app_path, &snapshot) {
                    return VerificationResult::Verified;
                }
            }
            if attempt + 1 < VERIFY_ATTEMPTS {
                tokio::time::sleep(VERIFY_RETRY_DELAY).await;
            }
        }
        VerificationResult::Unverified { reason: format!("{} did not become frontmost within the verification window", app_display_name(&parsed.app_path)) }
    }
}
