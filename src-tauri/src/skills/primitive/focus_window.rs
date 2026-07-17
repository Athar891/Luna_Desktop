//! `focus_window` — brings an already-open application to the front. Distinct from `launch_app`
//! in intent (switch to something already open vs. start a new instance) even though both
//! ultimately go through the same `tauri_plugin_opener::open_path` mechanism, which on macOS
//! activates an already-running app rather than relaunching it. Checks first whether the app is
//! already frontmost — a real, cheap early exit `launch_app` has no reason to make.
//!
//! Like `launch_app`, this resolves an application **name** to its real path via
//! `platform::resolve_app_path` rather than requiring the caller to already know it — `app_path`
//! is kept as a deserialization alias for back-compat.

use async_trait::async_trait;
use serde::Deserialize;
use tauri_plugin_opener::OpenerExt;

use crate::platform;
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
                description: "Brings an already-open application (given its name, e.g. \"Safari\") to the front.",
                category: "app_control",
                risk: RiskLevel::Reversible,
                permission: PermissionSpec { category: "computer_control" },
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "app_name": { "type": "string" } },
                    "required": ["app_name"]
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
    #[serde(alias = "app_path")]
    app_name: String,
}

fn app_display_name(app_name: &str) -> String {
    std::path::Path::new(app_name).file_stem().and_then(|s| s.to_str()).unwrap_or(app_name).to_string()
}

/// Cheap frontmost check via `platform::frontmost_app_name()` (a plain NSWorkspace query) — no
/// `ctx.world.snapshot()` needed here, matching `launch_app::verify`'s reasoning: this check has
/// no need for vision/AX data, only "what app is currently frontmost."
fn is_frontmost(expected: &str) -> bool {
    platform::frontmost_app_name().map(|name| name.to_lowercase().contains(expected)).unwrap_or(false)
}

#[async_trait]
impl crate::skills::Skill for FocusWindowSkill {
    fn metadata(&self) -> &SkillMetadata {
        &self.metadata
    }

    /// Fixed `"screen"`, matching `click_element`/`type_text`/`press_key`/`launch_app` — every
    /// other skill under the `computer_control` category. Previously returned the target app's
    /// display name (a per-app scope) that the frontend's single `computer_control` consent flow
    /// can never grant (same bug as `launch_app`, fixed there for the identical reason — see its
    /// own `permission_scope` doc comment).
    fn permission_scope(&self, _input: &SkillInput) -> String {
        "screen".to_string()
    }

    async fn validate(&self, input: &SkillInput, _ctx: &SkillContext) -> Result<(), SkillError> {
        let parsed: FocusWindowInput =
            serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(format!("invalid focus_window input: {e}")))?;
        if parsed.app_name.trim().is_empty() {
            return Err(SkillError::ValidationFailed("app_name must not be empty".into()));
        }
        Ok(())
    }

    async fn execute(&self, input: &SkillInput, ctx: &SkillContext) -> Result<SkillOutcome, SkillError> {
        let start = std::time::Instant::now();
        let parsed: FocusWindowInput = serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(e.to_string()))?;
        let name = app_display_name(&parsed.app_name);

        if is_frontmost(&name.to_lowercase()) {
            return Ok(SkillOutcome::success(format!("{name} was already frontmost")));
        }

        let resolved_path =
            platform::resolve_app_path(&name).ok_or_else(|| SkillError::ExecutionFailed(format!("no application named \"{name}\" is installed")))?;
        ctx.app.opener().open_path(&resolved_path, None::<&str>).map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        tracing::info!(app_name = %name, focus_ms = start.elapsed().as_millis() as u64, "focus_window executed");
        Ok(SkillOutcome::success(format!("Brought {name} to the front")))
    }

    async fn verify(&self, input: &SkillInput, _outcome: &SkillOutcome, _ctx: &SkillContext) -> VerificationResult {
        let start = std::time::Instant::now();
        let Ok(parsed) = serde_json::from_value::<FocusWindowInput>(input.0.clone()) else {
            return VerificationResult::Unverified { reason: "could not re-parse input for verification".into() };
        };
        let expected = app_display_name(&parsed.app_name).to_lowercase();
        for attempt in 0..VERIFY_ATTEMPTS {
            if is_frontmost(&expected) {
                tracing::info!(app_name = %expected, verify_ms = start.elapsed().as_millis() as u64, "focus_window verified");
                return VerificationResult::Verified;
            }
            if attempt + 1 < VERIFY_ATTEMPTS {
                tokio::time::sleep(VERIFY_RETRY_DELAY).await;
            }
        }
        tracing::info!(app_name = %expected, verify_ms = start.elapsed().as_millis() as u64, "focus_window unverified");
        VerificationResult::Unverified { reason: format!("{expected} did not become frontmost within the verification window") }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::Skill;

    #[test]
    fn permission_scope_is_always_screen_regardless_of_target_app() {
        // Same fix, same reason as launch_app's identical regression test — see this method's
        // own doc comment.
        let skill = FocusWindowSkill::default();
        let input = SkillInput(serde_json::json!({ "app_path": "/Applications/Notes.app" }));
        assert_eq!(skill.permission_scope(&input), "screen");
    }

    #[test]
    fn display_name_strips_dot_app_extension() {
        assert_eq!(app_display_name("/Applications/Notes.app"), "Notes");
    }

    #[test]
    fn display_name_passes_through_a_bare_app_name_unchanged() {
        assert_eq!(app_display_name("Notes"), "Notes");
    }

    #[test]
    fn focus_window_input_accepts_app_name() {
        let input: FocusWindowInput = serde_json::from_value(serde_json::json!({ "app_name": "Notes" })).unwrap();
        assert_eq!(input.app_name, "Notes");
    }

    #[test]
    fn focus_window_input_still_accepts_the_old_app_path_shape() {
        let input: FocusWindowInput = serde_json::from_value(serde_json::json!({ "app_path": "/Applications/Notes.app" })).unwrap();
        assert_eq!(input.app_name, "/Applications/Notes.app");
    }
}
