//! Local Ollama planner — reasons over capabilities via `CapabilityRegistry::describe_for_planner`
//! (the closed vocabulary), never over skills directly. Mirrors `workmode::plan`'s shape exactly:
//! brace-depth-aware `extract_json` (small models occasionally hallucinate a second JSON blob
//! after answering correctly — a naive first-`{`-to-last-`}` span would swallow both). See
//! `docs/skill-engine.md` §10. Since Phase 12.2D the retry budget is spent only on a genuine
//! transient request failure, never on a parsed-but-invalid response — see `plan`'s own doc comment.
//!
//! Phase 11.5F: also injects a compact, bounded world-state digest (frontmost window identity,
//! salient AX element text/roles, and the World Model's real vision summary) into the prompt —
//! see `WorldSnapshot::digest`/`docs/world-model.md` §7. A snapshot failure (e.g. the capture
//! chain isn't running) degrades to planning with no world context rather than failing the whole
//! call — this is additive prompt context, never a hard requirement. `digest` itself moved to
//! `world::snapshot` in 12B (`docs/intelligent-planner.md` §5) once `skills::intent` needed the
//! identical formatting too.
//!
//! Phase 12.1 (stabilization): real-device testing found the planner substituting an unrelated
//! capability — typically `launch_app` — for requests no registered capability actually covers
//! (e.g. "Clean my Downloads" → opening System Settings, "Delete LunaTest" → opening Safari).
//! Root cause, confirmed by direct code reading, not assumed: there was no capability *ranking* to
//! fix (capability selection has always been 100% delegated to the model — see
//! `docs/intelligent-planner.md`), and no channel for the model to honestly say "nothing in the
//! list fits." An unmatched request either hallucinated a capability name (rejected by
//! `validate_plan`, hard-failing after one retry with an opaque "could not produce a valid plan")
//! or landed on a real-but-wrong one (which passed validation and executed). `PlanOutcome::
//! Unsupported` below is the fix: a first-class, validated "no capability fits" outcome the model
//! can reach instead of substituting — not a new capability, a new planner control-flow outcome,
//! mirroring `skills::intent::IntentAnalysis::NeedsClarification`'s own shape.

use serde::Deserialize;

use crate::ollama;
use crate::world::{WorldModel, WorldSnapshot};

use super::capability::{CapabilityInvocation, CapabilityRegistry};
use super::result::{SkillError, UnsupportedReasonCode};

#[derive(Debug, Deserialize)]
struct LlmStep {
    capability: String,
    #[serde(default)]
    params: serde_json::Value,
}

#[derive(Debug, Default, Deserialize)]
struct LlmPlan {
    #[serde(default)]
    steps: Vec<LlmStep>,
    /// Phase 12.1: the model's explicit declaration that no capability in the vocabulary it was
    /// shown can satisfy the request. Defaults to `false` so a plan-shaped response (the
    /// pre-12.1 wire shape) still parses unchanged.
    #[serde(default)]
    unsupported: bool,
    /// Required when `unsupported` is `true` — a short, human-readable reason (e.g. "Luna has no
    /// capability to delete files or folders yet"). `None`/empty is treated as an invalid
    /// response by `validate_plan`, same discipline as every other malformed-response case.
    #[serde(default)]
    reason: Option<String>,
}

/// What `plan()` decides, in place of the pre-12.1 bare `Vec<CapabilityInvocation>`: either a
/// concrete sequence of invocations, or an honest declaration that nothing in the closed
/// vocabulary can satisfy the request. `skill_plan`/`replan` branch on this the same way they
/// already branch on `IntentAnalysis`.
#[derive(Debug, Clone, PartialEq)]
pub enum PlanOutcome {
    Steps(Vec<CapabilityInvocation>),
    /// Phase 12.2J: always carries `code: UnsupportedReasonCode::NoCapability` — the planner only
    /// ever refuses because nothing in its closed vocabulary fits the request. The other two codes
    /// (`AmbiguousIntent`/`LowConfidence`) are produced one stage earlier, by
    /// `skills::intent::IntentAnalysis::Unsupported`, and never reach the planner at all.
    Unsupported { reason: String, code: UnsupportedReasonCode },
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
         Produce the SHORTEST plan that satisfies the request — never add a step that isn't \
         strictly necessary. To open or switch to an application, emit exactly ONE `launch_app` \
         step and nothing else; do NOT add observation or click steps unless the request \
         explicitly requires interacting with something on screen. \
         Use ONLY capability names from the list above, and supply `params` matching each \
         capability's own `params_schema`. Never invent a capability name. \
         If none of the listed capabilities can accomplish what the request actually asks for, \
         you MUST say so honestly instead of guessing — do NOT substitute an unrelated \
         capability (for example, do not open or switch to an application just because a request \
         mentions files, folders, or something else the listed capabilities cannot do). In that \
         case reply with {{\"unsupported\": true, \"reason\": \"...\"}}, where the reason briefly \
         explains what Luna cannot do yet. \
         Otherwise, reply with ONLY strict JSON, no other text, in exactly this shape: \
         {{\"steps\": [{{\"capability\": \"name\", \"params\": {{...}}}}, ...]}}"
    )
}

async fn request_plan(client: &reqwest::Client, model: &str, request: &str, capabilities_json: &serde_json::Value, world_digest: Option<&str>) -> Result<LlmPlan, ollama::RequestFailure> {
    let prompt = build_prompt(request, capabilities_json, world_digest);
    ollama::generate_json(client, model, &prompt).await
}

/// Validates the model's response into a `PlanOutcome`, or rejects it outright (returning the
/// rejection reason, both for the retry loop in `plan` and for diagnostics — Phase 12.1H). Never
/// partially accepts a plan.
///
/// - `unsupported: true` with a non-empty `reason` is accepted immediately as
///   `PlanOutcome::Unsupported` — a legitimate, first-class outcome (Phase 12.1), not a failure to
///   retry past. `unsupported: true` with a missing/empty reason is rejected (malformed) exactly
///   like every other invalid shape below, mirroring `intent::validate_intent`'s "never partially
///   accept a branch" discipline.
/// - Otherwise, rejects the whole plan if any step names a capability the registry doesn't have,
///   if any step's `params` fail that capability's own `params_schema` (12D,
///   `docs/intelligent-planner.md` §6 — real enforcement, closing the gap `docs/skill-engine.md`
///   previously claimed already existed but didn't), or if the plan is empty — narrows the
///   model's authority to "which capabilities, in which order, with what schema-valid params,"
///   exactly as `workmode::plan` narrows it to "which categories." Coordinates, file paths, and
///   key sequences never appear in `params` because no capability's `params_schema` asks for them
///   (`docs/skill-engine.md` §9's LLM authority containment).
fn validate_plan(intent: LlmPlan, capabilities: &CapabilityRegistry) -> Result<PlanOutcome, String> {
    if intent.unsupported {
        return match intent.reason {
            Some(reason) if !reason.trim().is_empty() => Ok(PlanOutcome::Unsupported { reason, code: UnsupportedReasonCode::NoCapability }),
            _ => Err("model declared the request unsupported but gave no reason".into()),
        };
    }
    if intent.steps.is_empty() {
        return Err("plan had no steps".into());
    }
    let mut invocations = Vec::with_capacity(intent.steps.len());
    for step in intent.steps {
        let Some(capability) = capabilities.get(&step.capability) else {
            return Err(format!("unknown capability \"{}\"", step.capability));
        };
        if let Err(reason) = super::capability::validate_against_schema(&step.params, &capability.descriptor().params_schema) {
            return Err(format!("params for \"{}\" failed schema validation: {reason}", step.capability));
        }
        invocations.push(CapabilityInvocation { capability: step.capability, params: step.params });
    }
    Ok(PlanOutcome::Steps(invocations))
}

/// Best-effort, deliberately narrow heuristic for "this request is nothing more than
/// 'open/launch/start &lt;app&gt;'" — used only as the last-resort fallback in `plan` below, when the
/// model has already failed to produce a valid plan twice. Not a general NLU pass: a handful of
/// common verbs, case-insensitive, requiring the rest of the request to be non-empty. Broader
/// requests the model can't plan still hard-fail exactly as before this fallback existed.
pub(crate) fn bare_launch_app_name(request: &str) -> Option<String> {
    const PREFIXES: [&str; 3] = ["open ", "launch ", "start "];
    let trimmed = request.trim();
    let lower = trimmed.to_lowercase();
    for prefix in PREFIXES {
        if lower.starts_with(prefix) {
            // `prefix` is pure ASCII, so its byte length is identical in `trimmed` regardless of
            // whatever casing/unicode follows — safe to index `trimmed` (not `lower`) by it.
            let app_name = trimmed[prefix.len()..].trim();
            if !app_name.is_empty() {
                return Some(app_name.to_string());
            }
        }
    }
    None
}

/// Plans a natural-language request into a `PlanOutcome` — either a sequence of
/// `CapabilityInvocation`s or an honest `Unsupported` declaration (Phase 12.1). A validly-parsed
/// `Unsupported` response is returned immediately on the first attempt it appears, exactly like a
/// validly-parsed `Steps` plan — it is a legitimate outcome, not something to retry past. The one
/// deliberate exception to "no safe default" is a bare "open/launch/start &lt;app&gt;" request (see
/// `bare_launch_app_name`): rather than surfacing a hard planner failure for the simplest possible
/// request, this degrades to a single `launch_app` invocation, mirroring
/// `intent::analyze_intent`'s own never-hard-fail discipline — just narrower, since unlike intent
/// analysis there genuinely is no safe default for most other requests.
///
/// Phase 12.2D: retries only on `ollama::RequestFailure::Transient` (a real network/Ollama-level
/// error from `generate()` itself) — never on `Unparseable` or on a `validate_plan` rejection.
/// Confirmed by direct reasoning about Phase 12.1's own determinism fix: with `temperature: 0` and a
/// fixed seed, retrying the *identical* prompt (nothing changes between attempts — same `request`,
/// same `capabilities_json`, same world digest) reliably reproduces the *identical* response, so a
/// retry can only plausibly help when the request itself failed at the transport level, never when
/// it succeeded and merely didn't parse or validate. This roughly halves worst-case planning
/// latency on the common failure path (one real LLM call instead of two) without ever skipping a
/// retry that could have changed the outcome.
///
/// Phase 11.5F: takes one `world.snapshot()` up front (best-effort — a failure here degrades to
/// planning with no world-state context, never a hard error) and reuses the same digest across
/// both attempts of the retry loop, rather than re-snapshotting (and re-triggering a real vision
/// call) per attempt.
///
/// Phase 12.2C: `categories` narrows the capability vocabulary shown to the model via
/// `CapabilityRegistry::describe_for_planner_filtered` — pass `&[]` (e.g. from `replan`, which has
/// no intent-derived categories to work with) to show the full, unfiltered vocabulary, exactly
/// today's pre-12.2 behavior.
pub async fn plan(request: &str, ollama_client: &reqwest::Client, model: &str, capabilities: &CapabilityRegistry, world: &WorldModel, categories: &[super::capability::CapabilityCategory]) -> Result<PlanOutcome, SkillError> {
    tracing::info!(?categories, "planner: filtering capability vocabulary");
    let capabilities_json = capabilities.describe_for_planner_filtered(categories);
    let snapshot = world.snapshot().await.ok();
    let digest = snapshot.as_deref().map(WorldSnapshot::digest);
    for attempt in 0..2 {
        let intent = match request_plan(ollama_client, model, request, &capabilities_json, digest.as_deref()).await {
            Ok(intent) => intent,
            Err(failure) if failure.is_retryable() => {
                tracing::info!(attempt, ?failure, "planner: transient request failure, retrying");
                continue;
            }
            Err(failure) => {
                tracing::info!(attempt, ?failure, "planner: request failure is deterministic, not retrying");
                break;
            }
        };
        match validate_plan(intent, capabilities) {
            Ok(outcome) => {
                match &outcome {
                    PlanOutcome::Steps(invocations) => {
                        let capabilities: Vec<&str> = invocations.iter().map(|i| i.capability.as_str()).collect();
                        tracing::info!(attempt, ?capabilities, "planner: produced a valid plan");
                    }
                    PlanOutcome::Unsupported { reason, code } => {
                        tracing::info!(attempt, reason, ?code, "planner: declared the request unsupported");
                    }
                }
                return Ok(outcome);
            }
            Err(reason) => {
                tracing::info!(attempt, reason, "planner: rejected attempt — deterministic, not retrying");
                break;
            }
        }
    }
    if capabilities.get("launch_app").is_some() {
        if let Some(app_name) = bare_launch_app_name(request) {
            tracing::info!(app_name, "planner: falling back to bare_launch_app_name after exhausting retries");
            return Ok(PlanOutcome::Steps(vec![CapabilityInvocation { capability: "launch_app".to_string(), params: serde_json::json!({ "app_name": app_name }) }]));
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
    fn build_prompt_instructs_the_shortest_plan_for_launches() {
        let prompt = build_prompt("open Finder", &serde_json::json!({}), None);
        assert!(prompt.contains("SHORTEST plan"));
        assert!(prompt.contains("exactly ONE `launch_app` step"));
    }

    #[test]
    fn bare_launch_app_name_extracts_the_app_from_open() {
        assert_eq!(bare_launch_app_name("open Finder").as_deref(), Some("Finder"));
    }

    #[test]
    fn bare_launch_app_name_extracts_the_app_from_launch_and_start() {
        assert_eq!(bare_launch_app_name("Launch Safari").as_deref(), Some("Safari"));
        assert_eq!(bare_launch_app_name("start System Settings").as_deref(), Some("System Settings"));
    }

    #[test]
    fn bare_launch_app_name_is_case_insensitive_on_the_verb_only() {
        assert_eq!(bare_launch_app_name("OPEN Calculator").as_deref(), Some("Calculator"));
    }

    #[test]
    fn bare_launch_app_name_returns_none_for_a_verb_with_no_app() {
        assert_eq!(bare_launch_app_name("open"), None);
        assert_eq!(bare_launch_app_name("open   "), None);
    }

    #[test]
    fn bare_launch_app_name_returns_none_for_unrelated_requests() {
        assert_eq!(bare_launch_app_name("organize my Downloads folder"), None);
        assert_eq!(bare_launch_app_name("click the Save button"), None);
    }

    #[test]
    fn build_prompt_omits_the_context_clause_when_no_digest_is_available() {
        let prompt = build_prompt("open settings", &serde_json::json!({}), None);
        assert!(!prompt.contains("currently visible on screen"));
    }

    // Phase 12.2D's retry-only-on-transient-failure policy is tested once, centrally, on
    // `ollama::RequestFailure::is_retryable` itself (`ollama::tests::transient_failure_is_retryable`/
    // `unparseable_failure_is_not_retryable`) — not duplicated here, since `plan`'s loop consumes
    // that shared method rather than its own copy of the decision.

    #[test]
    fn extract_json_ignores_a_hallucinated_second_block() {
        let text = r#"```json
{"steps": [{"capability": "activate_ui_element", "params": {"description": "Save"}}]}
```
Here's a trickier example: {"steps": [{"capability": "something_else"}]}"#;
        let plan = ollama::extract_json_object::<LlmPlan>(text).unwrap();
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].capability, "activate_ui_element");
    }

    #[test]
    fn extract_json_ignores_braces_inside_string_values() {
        let text = r#"{"steps": [{"capability": "activate_ui_element", "params": {"description": "click { here }"}}]}"#;
        let plan = ollama::extract_json_object::<LlmPlan>(text).unwrap();
        assert_eq!(plan.steps[0].params["description"], "click { here }");
    }

    #[test]
    fn extract_json_returns_none_for_non_json_text() {
        assert!(ollama::extract_json_object::<LlmPlan>("I cannot help with that.").is_none());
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
        registry.register(std::sync::Arc::new(NoopCapability(super::super::capability::CapabilityDescriptor {
            name,
            description: "test",
            params_schema,
            category: super::super::capability::CapabilityCategory::UiInteraction,
        })));
        registry
    }

    #[test]
    fn validate_plan_rejects_unknown_capability() {
        let registry = registry_with("known_capability");
        let intent = LlmPlan { steps: vec![LlmStep { capability: "unknown_capability".into(), params: serde_json::Value::Null }], ..Default::default() };
        assert!(validate_plan(intent, &registry).is_err());
    }

    #[test]
    fn validate_plan_accepts_known_capabilities_in_order() {
        let registry = registry_with("known_capability");
        let intent = LlmPlan {
            steps: vec![LlmStep { capability: "known_capability".into(), params: serde_json::json!({"x": 1}) }],
            ..Default::default()
        };
        let outcome = validate_plan(intent, &registry).unwrap();
        let PlanOutcome::Steps(invocations) = outcome else { panic!("expected Steps, got {outcome:?}") };
        assert_eq!(invocations.len(), 1);
        assert_eq!(invocations[0].capability, "known_capability");
    }

    #[test]
    fn validate_plan_rejects_empty_steps() {
        let registry = registry_with("known_capability");
        assert!(validate_plan(LlmPlan::default(), &registry).is_err());
    }

    #[test]
    fn validate_plan_rejects_params_that_fail_the_capabilitys_own_schema() {
        // 12D: previously `validate_plan` only ever checked the capability *name* — this proves
        // it now also rejects malformed `params`, not just an unknown capability.
        let schema = serde_json::json!({ "type": "object", "properties": { "description": { "type": "string" } }, "required": ["description"] });
        let registry = registry_with_schema("known_capability", schema);
        let intent = LlmPlan { steps: vec![LlmStep { capability: "known_capability".into(), params: serde_json::json!({"description": 123}) }], ..Default::default() };
        assert!(validate_plan(intent, &registry).is_err());
    }

    #[test]
    fn validate_plan_accepts_params_that_satisfy_the_capabilitys_own_schema() {
        let schema = serde_json::json!({ "type": "object", "properties": { "description": { "type": "string" } }, "required": ["description"] });
        let registry = registry_with_schema("known_capability", schema);
        let intent = LlmPlan { steps: vec![LlmStep { capability: "known_capability".into(), params: serde_json::json!({"description": "Save"}) }], ..Default::default() };
        assert!(validate_plan(intent, &registry).is_ok());
    }

    // ==== Phase 12.1: PlanOutcome::Unsupported — the graceful-refusal channel ====

    #[test]
    fn validate_plan_accepts_a_well_formed_unsupported_declaration() {
        let registry = registry_with("known_capability");
        let intent = LlmPlan { unsupported: true, reason: Some("Luna has no capability to delete files or folders yet".into()), ..Default::default() };
        let outcome = validate_plan(intent, &registry).unwrap();
        assert_eq!(
            outcome,
            PlanOutcome::Unsupported { reason: "Luna has no capability to delete files or folders yet".into(), code: UnsupportedReasonCode::NoCapability }
        );
    }

    #[test]
    fn validate_plan_rejects_unsupported_with_a_missing_reason() {
        let registry = registry_with("known_capability");
        let intent = LlmPlan { unsupported: true, reason: None, ..Default::default() };
        assert!(validate_plan(intent, &registry).is_err());
    }

    #[test]
    fn validate_plan_rejects_unsupported_with_an_empty_reason() {
        let registry = registry_with("known_capability");
        let intent = LlmPlan { unsupported: true, reason: Some("   ".into()), ..Default::default() };
        assert!(validate_plan(intent, &registry).is_err());
    }

    #[test]
    fn validate_plan_ignores_unsupported_flag_when_false_even_with_steps_present() {
        // The pre-12.1 wire shape (`unsupported` absent, defaults to `false`) must still validate
        // as a normal plan — this is the backward-compatibility guarantee for `#[serde(default)]`.
        let registry = registry_with("known_capability");
        let intent = LlmPlan { steps: vec![LlmStep { capability: "known_capability".into(), params: serde_json::json!({}) }], unsupported: false, reason: None };
        assert!(matches!(validate_plan(intent, &registry), Ok(PlanOutcome::Steps(_))));
    }

    #[test]
    fn extract_json_parses_an_unsupported_response() {
        let text = r#"{"unsupported": true, "reason": "Luna cannot delete files yet"}"#;
        let plan = ollama::extract_json_object::<LlmPlan>(text).unwrap();
        assert!(plan.unsupported);
        assert_eq!(plan.reason.as_deref(), Some("Luna cannot delete files yet"));
        assert!(plan.steps.is_empty());
    }

    #[test]
    fn build_prompt_instructs_against_substituting_an_unrelated_capability() {
        let prompt = build_prompt("delete LunaTest", &serde_json::json!({}), None);
        assert!(prompt.contains("do NOT substitute"));
        assert!(prompt.contains("unsupported"));
    }
}
