//! `click_and_type` — clicks a described element (typically a text field), then types text into
//! it. The other proof composite: two different primitives (`click_element` + `type_text`)
//! sequenced into the single most common UI-actuation pattern ("click the field, then type").

use std::sync::Arc;

use crate::skills::metadata::{PermissionSpec, PlatformSupport, RiskLevel};
use crate::skills::primitive::{ClickElementSkill, TypeTextSkill};
use crate::skills::SkillMetadata;

use super::{CompositeSkill, CompositeStep};

pub fn build() -> CompositeSkill {
    let metadata = SkillMetadata {
        name: "click_and_type",
        description: "Clicks the element matching `description`, then types `text` into it.",
        category: "composite",
        risk: RiskLevel::ReadOnly, // overwritten by CompositeSkill::new to the max of its steps
        permission: PermissionSpec { category: "computer_control" },
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "description": { "type": "string" },
                "text": { "type": "string" }
            },
            "required": ["description", "text"]
        }),
        reversible: false,
        platforms: PlatformSupport::MACOS_ONLY,
        requires_frontmost_app: true, // first step is click_element, which needs an existing window
    };

    let steps = vec![
        CompositeStep {
            skill: Arc::new(ClickElementSkill::default()),
            input_mapper: |v| serde_json::json!({ "description": v.get("description").cloned().unwrap_or(serde_json::Value::Null) }),
            wait_for_settle_before: false,
        },
        CompositeStep {
            skill: Arc::new(TypeTextSkill::default()),
            input_mapper: |v| serde_json::json!({ "text": v.get("text").cloned().unwrap_or(serde_json::Value::Null) }),
            wait_for_settle_before: false,
        },
    ];

    CompositeSkill::new(metadata, steps)
}
