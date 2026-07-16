//! `open_app_and_click` — launches an app, waits for the screen to settle, then clicks a
//! described element in it. Proves composition across two genuinely different primitives
//! (`launch_app` + `click_element`) — not a re-wrap of either one alone.

use std::sync::Arc;

use crate::skills::metadata::{PermissionSpec, PlatformSupport, RiskLevel};
use crate::skills::primitive::{ClickElementSkill, LaunchAppSkill};
use crate::skills::SkillMetadata;

use super::{CompositeSkill, CompositeStep};

pub fn build() -> CompositeSkill {
    let metadata = SkillMetadata {
        name: "open_app_and_click",
        description: "Opens an app at `app_path`, waits for its UI to settle, then clicks the element matching `description`.",
        category: "composite",
        risk: RiskLevel::ReadOnly, // overwritten by CompositeSkill::new to the max of its steps
        permission: PermissionSpec { category: "computer_control" },
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "app_path": { "type": "string" },
                "description": { "type": "string" }
            },
            "required": ["app_path", "description"]
        }),
        reversible: false,
        platforms: PlatformSupport::MACOS_ONLY,
        requires_frontmost_app: false, // launches an app first — nothing needs to be open yet
    };

    let steps = vec![
        CompositeStep {
            skill: Arc::new(LaunchAppSkill::default()),
            input_mapper: |v| serde_json::json!({ "app_path": v.get("app_path").cloned().unwrap_or(serde_json::Value::Null) }),
            wait_for_settle_before: false,
        },
        CompositeStep {
            skill: Arc::new(ClickElementSkill::default()),
            input_mapper: |v| serde_json::json!({ "description": v.get("description").cloned().unwrap_or(serde_json::Value::Null) }),
            wait_for_settle_before: true,
        },
    ];

    CompositeSkill::new(metadata, steps)
}
