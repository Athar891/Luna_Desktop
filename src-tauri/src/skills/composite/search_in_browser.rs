//! `search_in_browser` — clicks a described address/search bar, types a query into it, then
//! presses Return. The browser-flavored composite proof: three different primitives
//! (`click_element` + `type_text` + `press_key`) sequenced into the single most common
//! browser-actuation pattern.

use std::sync::Arc;

use crate::skills::metadata::{PermissionSpec, PlatformSupport, RiskLevel};
use crate::skills::primitive::{ClickElementSkill, PressKeySkill, TypeTextSkill};
use crate::skills::SkillMetadata;

use super::{CompositeSkill, CompositeStep};

pub fn build() -> CompositeSkill {
    let metadata = SkillMetadata {
        name: "search_in_browser",
        description: "Clicks the element matching `description` (typically an address or search bar), types `query` into it, then presses Return.",
        category: "composite",
        risk: RiskLevel::ReadOnly, // overwritten by CompositeSkill::new to the max of its steps
        permission: PermissionSpec { category: "computer_control" },
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "description": { "type": "string" },
                "query": { "type": "string" }
            },
            "required": ["description", "query"]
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
            input_mapper: |v| serde_json::json!({ "text": v.get("query").cloned().unwrap_or(serde_json::Value::Null) }),
            wait_for_settle_before: false,
        },
        CompositeStep {
            skill: Arc::new(PressKeySkill::default()),
            input_mapper: |_v| serde_json::json!({ "key": "return" }),
            wait_for_settle_before: false,
        },
    ];

    CompositeSkill::new(metadata, steps)
}
