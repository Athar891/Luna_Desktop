//! `launch_app` — resolves an application **name** (e.g. "Safari", "Finder") to its real, absolute
//! `.app` path via `platform::resolve_app_path` (macOS LaunchServices), then opens it via the
//! existing `tauri_plugin_opener` (already registered in `lib.rs`). Reversible: the user can quit
//! the app; nothing is destroyed.
//!
//! Previously this skill took a literal `app_path` that the planner LLM had to invent itself —
//! since nothing resolved names to paths, the model's only strategy was guessing
//! `/System/Applications/<Name>.app`, which is wrong for any app installed elsewhere (Finder lives
//! in `/System/Library/CoreServices`, Safari in `/Applications`). Resolving by name here removes
//! that guesswork entirely; `app_path` is still accepted as a deserialization alias so any
//! in-flight plan with an old-shape param still parses.

use async_trait::async_trait;
use serde::Deserialize;
use tauri_plugin_opener::OpenerExt;

use crate::platform;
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
                description: "Opens an application, given its name (e.g. \"Safari\", \"Finder\", \"System Settings\") — never a filesystem path.",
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
struct LaunchAppInput {
    // `alias = "app_path"`: back-compat for any in-flight/cached plan still using the pre-
    // resolution param shape — `app_display_name` below normalizes either a bare name or a full
    // path down to the same display name, so a stale full path still resolves correctly.
    #[serde(alias = "app_path")]
    app_name: String,
}

pub(crate) fn app_display_name(app_name: &str) -> String {
    std::path::Path::new(app_name).file_stem().and_then(|s| s.to_str()).unwrap_or(app_name).to_string()
}

/// Whether `snapshot`'s frontmost window already belongs to `app_name` — the same comparison
/// `verify` below uses for its own success condition, also reused by
/// `capabilities::LaunchAppCapability::resolve` (12C, `docs/intelligent-planner.md` §7) to check
/// "already satisfied" *before* planning a launch, not just after acting.
pub(crate) fn is_frontmost(app_name: &str, snapshot: &WorldSnapshot) -> bool {
    snapshot.window.app_name.to_lowercase().contains(&app_display_name(app_name).to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::Skill;

    #[test]
    fn permission_scope_is_always_screen_regardless_of_target_app() {
        // Verification-fixes regression test: this used to return the app's display name (a
        // per-app scope no consent flow can ever grant), which made every real launch_app call
        // fail with PermissionDenied — see this method's own doc comment.
        let skill = LaunchAppSkill::default();
        let input = SkillInput(serde_json::json!({ "app_path": "/System/Applications/Calculator.app" }));
        assert_eq!(skill.permission_scope(&input), "screen");
    }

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

    #[test]
    fn display_name_passes_through_a_bare_app_name_unchanged() {
        // The common case now: the planner is expected to pass a name, not a path.
        assert_eq!(app_display_name("Safari"), "Safari");
    }

    #[test]
    fn launch_app_input_accepts_app_name() {
        let input: LaunchAppInput = serde_json::from_value(serde_json::json!({ "app_name": "Safari" })).unwrap();
        assert_eq!(input.app_name, "Safari");
    }

    #[test]
    fn launch_app_input_still_accepts_the_old_app_path_shape() {
        // Back-compat regression test: an in-flight plan built against the pre-resolution schema
        // must still parse, not hard-fail with a deserialization error.
        let input: LaunchAppInput = serde_json::from_value(serde_json::json!({ "app_path": "/Applications/Safari.app" })).unwrap();
        assert_eq!(input.app_name, "/Applications/Safari.app");
    }
}

#[async_trait]
impl crate::skills::Skill for LaunchAppSkill {
    fn metadata(&self) -> &SkillMetadata {
        &self.metadata
    }

    /// Fixed `"screen"`, matching `click_element`/`type_text`/`press_key` — every other skill
    /// under the `computer_control` category. Previously returned the target app's display name
    /// (a per-app scope), which the frontend's single `computer_control` consent flow
    /// (`skillStore.ts`, always requests scope `"screen"`) can never grant: `is_granted`
    /// (`commands/permissions.rs`) is a strict `(category, scope)` match with no wildcard/
    /// hierarchy, so a per-app scope here was permanently unsatisfiable — every `launch_app`
    /// call failed with `PermissionDenied` regardless of what the user had consented to. Fixed by
    /// aligning with the one scope that's actually grantable, not by bypassing the check.
    fn permission_scope(&self, _input: &SkillInput) -> String {
        "screen".to_string()
    }

    async fn validate(&self, input: &SkillInput, _ctx: &SkillContext) -> Result<(), SkillError> {
        let parsed: LaunchAppInput =
            serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(format!("invalid launch_app input: {e}")))?;
        if parsed.app_name.trim().is_empty() {
            return Err(SkillError::ValidationFailed("app_name must not be empty".into()));
        }
        Ok(())
    }

    async fn execute(&self, input: &SkillInput, ctx: &SkillContext) -> Result<SkillOutcome, SkillError> {
        let start = std::time::Instant::now();
        let parsed: LaunchAppInput = serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(e.to_string()))?;
        let display_name = app_display_name(&parsed.app_name);
        let resolved_path = platform::resolve_app_path(&display_name)
            .ok_or_else(|| SkillError::ExecutionFailed(format!("no application named \"{display_name}\" is installed")))?;
        ctx.app.opener().open_path(&resolved_path, None::<&str>).map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        tracing::info!(app_name = %display_name, launch_ms = start.elapsed().as_millis() as u64, "launch_app executed");
        Ok(SkillOutcome::success(format!("Opened {display_name}")))
    }

    /// Uses the cheap `platform::frontmost_app_name()` (a plain NSWorkspace query) rather than a
    /// full `ctx.world.snapshot()` — the latter can block for seconds on the World Model's
    /// stable-wait plus trigger a vision call, which was the single biggest latency contributor on
    /// this hot path for a plain "open X" that needs no on-screen understanding at all.
    async fn verify(&self, input: &SkillInput, _outcome: &SkillOutcome, _ctx: &SkillContext) -> VerificationResult {
        let start = std::time::Instant::now();
        let Ok(parsed) = serde_json::from_value::<LaunchAppInput>(input.0.clone()) else {
            return VerificationResult::Unverified { reason: "could not re-parse input for verification".into() };
        };
        let expected = app_display_name(&parsed.app_name).to_lowercase();
        for attempt in 0..VERIFY_ATTEMPTS {
            if let Some(frontmost) = platform::frontmost_app_name() {
                if frontmost.to_lowercase().contains(&expected) {
                    tracing::info!(app_name = %expected, verify_ms = start.elapsed().as_millis() as u64, "launch_app verified");
                    return VerificationResult::Verified;
                }
            }
            if attempt + 1 < VERIFY_ATTEMPTS {
                tokio::time::sleep(VERIFY_RETRY_DELAY).await;
            }
        }
        tracing::info!(app_name = %expected, verify_ms = start.elapsed().as_millis() as u64, "launch_app unverified");
        VerificationResult::Unverified { reason: format!("{expected} did not become frontmost within the verification window") }
    }
}
