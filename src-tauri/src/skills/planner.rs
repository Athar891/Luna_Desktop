//! Local Ollama planner — reasons over capabilities via `CapabilityRegistry::describe_for_planner`
//! (the closed vocabulary), never over skills directly. Mirrors `workmode::plan`'s shape exactly:
//! brace-depth-aware `extract_json` (small models occasionally hallucinate a second JSON blob
//! after answering correctly — a naive first-`{`-to-last-`}` span would swallow both) and a
//! validate-then-retry-once loop. See `docs/skill-engine.md` §10.
//!
//! Phase 11.5F: also injects a compact, bounded world-state digest (frontmost window identity,
//! salient AX element text/roles, and the World Model's real vision summary) into the prompt —
//! see `WorldSnapshot::digest`/`docs/world-model.md` §7. A snapshot failure (e.g. the capture
//! chain isn't running) degrades to planning with no world context rather than failing the whole
//! call — this is additive prompt context, never a hard requirement. `digest` itself moved to
//! `world::snapshot` in 12B (`docs/intelligent-planner.md` §5) once `skills::intent` needed the
//! identical formatting too.

use serde::Deserialize;

use crate::ollama;
use crate::world::{WorldModel, WorldSnapshot};

use super::capability::{CapabilityInvocation, CapabilityRegistry};
use super::result::SkillError;

#[derive(Debug, Deserialize)]
struct LlmStep {
    capability: String,
    #[serde(default)]
    params: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct LlmPlan {
    #[serde(default)]
    steps: Vec<LlmStep>,
}

/// Thin wrapper over the shared `ollama::extract_json_object` — see that function's doc comment
/// for the brace-depth-aware extraction technique itself (moved there in 12A so
/// `workmode::plan`, this module, and `skills::intent` share one implementation instead of each
/// duplicating it byte-for-byte).
fn extract_json(text: &str) -> Option<LlmPlan> {
    ollama::extract_json_object(text)
}

fn build_prompt(request: &str, capabilities_json: &serde_json::Value, world_digest: Option<&str>) -> String {
    let context_clause = match world_digest {
        Some(digest) if !digest.trim().is_empty() => format!("Here is what is currently visible on screen: {digest} "),
        _ => String::new(),
    };
    format!(
        "A user wants Luna to perform a computer task. Their request: \"{request}\". \
         {context_clause}\
         These are the ONLY capabilities Luna can use, described as JSON: {capabilities_json}. \
         Decide the ordered sequence of capability invocations needed to satisfy the request. \
         Use ONLY capability names from the list above, and supply `params` matching each \
         capability's own `params_schema`. Never invent a capability name. \
         Reply with ONLY strict JSON, no other text, in exactly this shape: \
         {{\"steps\": [{{\"capability\": \"name\", \"params\": {{...}}}}, ...]}}"
    )
}

async fn request_plan(client: &reqwest::Client, model: &str, request: &str, capabilities_json: &serde_json::Value, world_digest: Option<&str>) -> Option<LlmPlan> {
    let prompt = build_prompt(request, capabilities_json, world_digest);
    ollama::generate(client, model, &prompt).await.ok().and_then(|r| extract_json(&r))
}

/// Rejects the whole plan (never partially accepts it) if any step names a capability the
/// registry doesn't have, if any step's `params` fail that capability's own `params_schema`
/// (12D, `docs/intelligent-planner.md` §6 — real enforcement, closing the gap `docs/skill-engine.
/// md` previously claimed already existed but didn't), or if the plan is empty — narrows the
/// model's authority to "which capabilities, in which order, with what schema-valid params,"
/// exactly as `workmode::plan` narrows it to "which categories." Coordinates, file paths, and key
/// sequences never appear in `params` because no capability's `params_schema` asks for them
/// (`docs/skill-engine.md` §9's LLM authority containment).
fn validate_plan(intent: LlmPlan, capabilities: &CapabilityRegistry) -> Option<Vec<CapabilityInvocation>> {
    if intent.steps.is_empty() {
        return None;
    }
    let mut invocations = Vec::with_capacity(intent.steps.len());
    for step in intent.steps {
        let capability = capabilities.get(&step.capability)?;
        if super::capability::validate_against_schema(&step.params, &capability.descriptor().params_schema).is_err() {
            return None;
        }
        invocations.push(CapabilityInvocation { capability: step.capability, params: step.params });
    }
    Some(invocations)
}

/// Plans a natural-language request into a sequence of `CapabilityInvocation`s. Validate-then-
/// retry-once, same as `workmode::plan`: a malformed or hallucinated-capability response is
/// retried once before giving up — never silently defaulting to "do something," since (unlike
/// workmode's all-categories fallback) there is no safe default computer action to fall back to.
///
/// Phase 11.5F: takes one `world.snapshot()` up front (best-effort — a failure here degrades to
/// planning with no world-state context, never a hard error) and reuses the same digest across
/// both attempts of the retry loop, rather than re-snapshotting (and re-triggering a real vision
/// call) per attempt.
pub async fn plan(request: &str, ollama_client: &reqwest::Client, model: &str, capabilities: &CapabilityRegistry, world: &WorldModel) -> Result<Vec<CapabilityInvocation>, SkillError> {
    let capabilities_json = capabilities.describe_for_planner();
    let snapshot = world.snapshot().await.ok();
    let digest = snapshot.as_deref().map(WorldSnapshot::digest);
    for _attempt in 0..2 {
        if let Some(intent) = request_plan(ollama_client, model, request, &capabilities_json, digest.as_deref()).await {
            if let Some(invocations) = validate_plan(intent, capabilities) {
                return Ok(invocations);
            }
        }
    }
    Err(SkillError::ExecutionFailed("planner could not produce a valid plan after retrying once".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // `WorldSnapshot::digest`'s own formatting is centrally tested once in `world::snapshot::
    // tests` (12B) — `digest_includes_window_identity_and_vision_summary`,
    // `digest_lists_salient_elements_and_skips_empty_ones`, `digest_is_bounded_to_max_elements` —
    // not duplicated here. `build_prompt` below only needs a plain `Option<&str>`, so its own
    // tests don't need a real `WorldSnapshot` fixture at all.

    #[test]
    fn build_prompt_injects_the_world_digest_when_present() {
        let prompt = build_prompt("open settings", &serde_json::json!({}), Some("Frontmost window: \"Settings\""));
        assert!(prompt.contains("currently visible on screen"));
        assert!(prompt.contains("Settings"));
    }

    #[test]
    fn build_prompt_omits_the_context_clause_when_no_digest_is_available() {
        let prompt = build_prompt("open settings", &serde_json::json!({}), None);
        assert!(!prompt.contains("currently visible on screen"));
    }

    #[test]
    fn extract_json_ignores_a_hallucinated_second_block() {
        let text = r#"```json
{"steps": [{"capability": "activate_ui_element", "params": {"description": "Save"}}]}
```
Here's a trickier example: {"steps": [{"capability": "something_else"}]}"#;
        let plan = extract_json(text).unwrap();
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].capability, "activate_ui_element");
    }

    #[test]
    fn extract_json_ignores_braces_inside_string_values() {
        let text = r#"{"steps": [{"capability": "activate_ui_element", "params": {"description": "click { here }"}}]}"#;
        let plan = extract_json(text).unwrap();
        assert_eq!(plan.steps[0].params["description"], "click { here }");
    }

    #[test]
    fn extract_json_returns_none_for_non_json_text() {
        assert!(extract_json("I cannot help with that.").is_none());
    }

    struct NoopCapability(super::super::capability::CapabilityDescriptor);

    #[async_trait::async_trait]
    impl super::super::capability::Capability for NoopCapability {
        fn descriptor(&self) -> &super::super::capability::CapabilityDescriptor {
            &self.0
        }
        async fn resolve(
            &self,
            _params: &serde_json::Value,
            _world: &crate::world::WorldModel,
        ) -> Result<Vec<super::super::capability::SkillStep>, SkillError> {
            Ok(vec![])
        }
    }

    fn registry_with(name: &'static str) -> CapabilityRegistry {
        registry_with_schema(name, serde_json::json!({}))
    }

    fn registry_with_schema(name: &'static str, params_schema: serde_json::Value) -> CapabilityRegistry {
        let mut registry = CapabilityRegistry::new();
        registry.register(std::sync::Arc::new(NoopCapability(super::super::capability::CapabilityDescriptor { name, description: "test", params_schema })));
        registry
    }

    #[test]
    fn validate_plan_rejects_unknown_capability() {
        let registry = registry_with("known_capability");
        let intent = LlmPlan { steps: vec![LlmStep { capability: "unknown_capability".into(), params: serde_json::Value::Null }] };
        assert!(validate_plan(intent, &registry).is_none());
    }

    #[test]
    fn validate_plan_accepts_known_capabilities_in_order() {
        let registry = registry_with("known_capability");
        let intent = LlmPlan {
            steps: vec![LlmStep { capability: "known_capability".into(), params: serde_json::json!({"x": 1}) }],
        };
        let invocations = validate_plan(intent, &registry).unwrap();
        assert_eq!(invocations.len(), 1);
        assert_eq!(invocations[0].capability, "known_capability");
    }

    #[test]
    fn validate_plan_rejects_empty_steps() {
        let registry = registry_with("known_capability");
        assert!(validate_plan(LlmPlan { steps: vec![] }, &registry).is_none());
    }

    #[test]
    fn validate_plan_rejects_params_that_fail_the_capabilitys_own_schema() {
        // 12D: previously `validate_plan` only ever checked the capability *name* — this proves
        // it now also rejects malformed `params`, not just an unknown capability.
        let schema = serde_json::json!({ "type": "object", "properties": { "description": { "type": "string" } }, "required": ["description"] });
        let registry = registry_with_schema("known_capability", schema);
        let intent = LlmPlan { steps: vec![LlmStep { capability: "known_capability".into(), params: serde_json::json!({"description": 123}) }] };
        assert!(validate_plan(intent, &registry).is_none());
    }

    #[test]
    fn validate_plan_accepts_params_that_satisfy_the_capabilitys_own_schema() {
        let schema = serde_json::json!({ "type": "object", "properties": { "description": { "type": "string" } }, "required": ["description"] });
        let registry = registry_with_schema("known_capability", schema);
        let intent = LlmPlan { steps: vec![LlmStep { capability: "known_capability".into(), params: serde_json::json!({"description": "Save"}) }] };
        assert!(validate_plan(intent, &registry).is_some());
    }
}
