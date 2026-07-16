//! `observe_ui` — the frontmost window's AX tree, read-only. The simplest possible primitive:
//! one responsibility, no actuation, no permission beyond AX trust.

use async_trait::async_trait;
use serde::Serialize;

use crate::skills::metadata::{PermissionSpec, PlatformSupport, RiskLevel};
use crate::skills::{SkillContext, SkillError, SkillInput, SkillMetadata, SkillOutcome, VerificationResult};

pub struct ObserveUiSkill {
    metadata: SkillMetadata,
}

impl Default for ObserveUiSkill {
    fn default() -> Self {
        Self {
            metadata: SkillMetadata {
                name: "observe_ui",
                description: "Reads the frontmost window's accessible UI tree (read-only).",
                category: "perception",
                risk: RiskLevel::ReadOnly,
                permission: PermissionSpec { category: "computer_control" },
                input_schema: serde_json::json!({ "type": "object", "properties": {} }),
                reversible: true,
                platforms: PlatformSupport::MACOS_ONLY,
                requires_frontmost_app: true,
            },
        }
    }
}

#[derive(Serialize)]
struct ObserveUiData {
    app_name: String,
    window_title: String,
    node_count: usize,
}

#[async_trait]
impl crate::skills::Skill for ObserveUiSkill {
    fn metadata(&self) -> &SkillMetadata {
        &self.metadata
    }

    fn permission_scope(&self, _input: &SkillInput) -> String {
        "screen".to_string()
    }

    async fn validate(&self, _input: &SkillInput, _ctx: &SkillContext) -> Result<(), SkillError> {
        Ok(())
    }

    async fn execute(&self, _input: &SkillInput, ctx: &SkillContext) -> Result<SkillOutcome, SkillError> {
        let snapshot = ctx.world.snapshot().await?;
        let data = ObserveUiData {
            app_name: snapshot.window.app_name.clone(),
            window_title: snapshot.window.window_title.clone(),
            node_count: snapshot.ax_nodes.len(),
        };
        let human_summary = format!("Read {} accessible elements from \"{}\" ({})", data.node_count, data.window_title, data.app_name);
        let mut outcome = SkillOutcome::success(human_summary);
        outcome.data = serde_json::to_value(&data).unwrap_or(serde_json::Value::Null);
        Ok(outcome)
    }

    async fn verify(&self, _input: &SkillInput, outcome: &SkillOutcome, _ctx: &SkillContext) -> VerificationResult {
        if outcome.data.is_null() {
            VerificationResult::Unverified { reason: "no snapshot data captured".into() }
        } else {
            VerificationResult::Verified
        }
    }
}
