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
            // Phase 12.1E: the browser was just focused (this composite `requires_frontmost_app`
            // and typically runs right after a `launch_app`/`focus_window` step) — its window may
            // still be animating/rendering. Resolving the address/search bar before the screen
            // settles was the confirmed root cause of "app no longer frontmost" / "screen never
            // stabilized" failures. `wait_for_settle_before` is best-effort
            // (`CompositeSkill::execute` still runs this step even if the capture chain isn't
            // active), so this adds no new timeout, just lets the existing wait apply here too.
            wait_for_settle_before: true,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_step_waits_for_settle_before_resolving_the_address_bar() {
        // Phase 12.1E regression test: the confirmed root cause of "app no longer frontmost" /
        // "screen never stabilized" failures was resolving the address/search bar immediately
        // after the browser was focused, before its window had settled. `CompositeSkill`'s fields
        // are private but visible to this descendant module — see this test for the guard against
        // that regression recurring silently.
        let composite = build();
        assert!(composite.steps[0].wait_for_settle_before, "search_in_browser's first step (click_element) must wait for settle");
    }

    #[test]
    fn later_steps_do_not_need_their_own_settle_wait() {
        // Typing into an already-clicked field and pressing Return don't need a fresh settle wait
        // — only the first step's target-resolution is at risk from a freshly-focused window.
        let composite = build();
        assert!(!composite.steps[1].wait_for_settle_before);
        assert!(!composite.steps[2].wait_for_settle_before);
    }
}
