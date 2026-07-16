//! Intent Analyzer (Phase 12A/12B) — decides, before `planner::plan` ever runs, whether a request
//! is concrete enough to plan directly or ambiguous enough to need a clarifying question. See
//! `docs/intelligent-planner.md` §4/§5 for the full design and the reasoning behind every choice
//! below; this comment only summarizes.
//!
//! Purely additive and never a harder failure mode than not existing at all: unlike
//! `planner::plan` (which has no safe fallback and hard-fails after its own retry budget),
//! `analyze_intent` always returns *something* — on repeated invalid model output it degrades to
//! `IntentAnalysis::Clear { goal: request.to_string() }`, i.e. exactly what `planner::plan` would
//! have received before this module existed.
//!
//! 12B: takes a `WorldModel` and injects the same bounded world-state digest
//! (`WorldSnapshot::digest`) `planner::plan` already does, mirroring its exact best-effort
//! discipline — a `world.snapshot()` failure degrades to analyzing intent with no world context
//! rather than failing the whole call, and the one snapshot taken is reused across both attempts
//! of the retry loop rather than re-snapshotting per attempt (re-triggering a real vision call for
//! no benefit).

use serde::Deserialize;

use crate::ollama;
use crate::world::WorldModel;

use super::capability::CapabilityRegistry;

#[derive(Debug, Clone, PartialEq)]
pub enum IntentAnalysis {
    /// A concrete, actionable goal — possibly the model's own normalized restatement of the raw
    /// request, not necessarily the user's literal words. This is what gets handed to
    /// `planner::plan`, not the raw request itself.
    Clear { goal: String },
    /// The request could reasonably be interpreted more than one meaningfully different way given
    /// Luna's actual capabilities. `question` is one short, specific clarifying question — never a
    /// guess.
    NeedsClarification { question: String },
}

#[derive(Debug, Deserialize)]
struct LlmIntentResponse {
    clear: bool,
    #[serde(default)]
    goal: Option<String>,
    #[serde(default)]
    question: Option<String>,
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
         First, decide whether this request is concrete and actionable enough to plan directly, \
         or whether it is ambiguous enough that Luna could reasonably interpret it in more than \
         one meaningfully different way given the capabilities above and, if shown, what's \
         currently on screen. \
         If it is clear, restate it as a single, concrete, unambiguous goal sentence Luna's \
         planner can act on directly — you may expand vague language into something concrete, \
         but do not invent details the user didn't imply. \
         If it is ambiguous, do not guess — instead write ONE short, specific clarifying question \
         that would resolve the ambiguity. \
         Reply with ONLY strict JSON, no other text, in exactly one of these two shapes: \
         {{\"clear\": true, \"goal\": \"...\"}} or {{\"clear\": false, \"question\": \"...\"}}."
    )
}

async fn request_intent(client: &reqwest::Client, model: &str, request: &str, capabilities_json: &serde_json::Value, world_digest: Option<&str>) -> Option<LlmIntentResponse> {
    let prompt = build_prompt(request, capabilities_json, world_digest);
    ollama::generate(client, model, &prompt).await.ok().and_then(|r| ollama::extract_json_object(&r))
}

/// Rejects a response whose declared branch is missing its required text — never partially
/// accepts (e.g. `clear: true` with no `goal`) — mirroring `planner::validate_plan`'s "reject the
/// whole thing, retry once" discipline.
fn validate_intent(parsed: LlmIntentResponse) -> Option<IntentAnalysis> {
    if parsed.clear {
        let goal = parsed.goal?;
        if goal.trim().is_empty() {
            return None;
        }
        Some(IntentAnalysis::Clear { goal })
    } else {
        let question = parsed.question?;
        if question.trim().is_empty() {
            return None;
        }
        Some(IntentAnalysis::NeedsClarification { question })
    }
}

/// Analyzes `request` for clarity, validate-then-retry-once like `planner::plan`, but — unlike
/// `planner::plan` — never fails: exhausting both attempts degrades to `Clear { goal: request }`,
/// today's exact pre-12A behavior. See the module doc comment for why, and for the 12B world-digest
/// injection this now also does.
pub async fn analyze_intent(request: &str, ollama_client: &reqwest::Client, model: &str, capabilities: &CapabilityRegistry, world: &WorldModel) -> IntentAnalysis {
    let capabilities_json = capabilities.describe_for_planner();
    let snapshot = world.snapshot().await.ok();
    let digest = snapshot.as_deref().map(crate::world::WorldSnapshot::digest);
    for _attempt in 0..2 {
        if let Some(parsed) = request_intent(ollama_client, model, request, &capabilities_json, digest.as_deref()).await {
            if let Some(analysis) = validate_intent(parsed) {
                return analysis;
            }
        }
    }
    IntentAnalysis::Clear { goal: request.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_prompt_includes_the_request_and_capabilities() {
        let prompt = build_prompt("clean my Downloads", &serde_json::json!({"capabilities": []}), None);
        assert!(prompt.contains("clean my Downloads"));
        assert!(prompt.contains("capabilities"));
        assert!(prompt.contains("clarifying question"));
    }

    #[test]
    fn build_prompt_injects_the_world_digest_when_present() {
        let prompt = build_prompt("close this", &serde_json::json!({}), Some("Frontmost window: \"Settings\""));
        assert!(prompt.contains("currently visible on screen"));
        assert!(prompt.contains("Settings"));
    }

    #[test]
    fn build_prompt_omits_the_context_clause_when_no_digest_is_available() {
        let prompt = build_prompt("close this", &serde_json::json!({}), None);
        assert!(!prompt.contains("currently visible on screen"));
    }

    #[test]
    fn validate_intent_accepts_a_clear_response_with_a_goal() {
        let parsed = LlmIntentResponse { clear: true, goal: Some("Open Safari".into()), question: None };
        assert_eq!(validate_intent(parsed), Some(IntentAnalysis::Clear { goal: "Open Safari".into() }));
    }

    #[test]
    fn validate_intent_accepts_an_unclear_response_with_a_question() {
        let parsed = LlmIntentResponse { clear: false, goal: None, question: Some("Which folder do you mean?".into()) };
        assert_eq!(validate_intent(parsed), Some(IntentAnalysis::NeedsClarification { question: "Which folder do you mean?".into() }));
    }

    #[test]
    fn validate_intent_rejects_clear_with_a_missing_goal() {
        let parsed = LlmIntentResponse { clear: true, goal: None, question: None };
        assert_eq!(validate_intent(parsed), None);
    }

    #[test]
    fn validate_intent_rejects_clear_with_an_empty_goal() {
        let parsed = LlmIntentResponse { clear: true, goal: Some("   ".into()), question: None };
        assert_eq!(validate_intent(parsed), None);
    }

    #[test]
    fn validate_intent_rejects_unclear_with_a_missing_question() {
        let parsed = LlmIntentResponse { clear: false, goal: None, question: None };
        assert_eq!(validate_intent(parsed), None);
    }

    #[test]
    fn validate_intent_rejects_unclear_with_an_empty_question() {
        let parsed = LlmIntentResponse { clear: false, goal: None, question: Some("".into()) };
        assert_eq!(validate_intent(parsed), None);
    }

    // `analyze_intent`'s own live-Ollama call path is deliberately not unit-tested here, matching
    // `planner::plan`'s own established convention (`docs/intelligent-planner.md` §3) — a real
    // network call to a possibly-running local Ollama instance would be non-deterministic (it
    // might actually succeed on a dev machine with `phi3:mini` installed), not a reliable proof of
    // the degrade path. The degrade behavior itself — exhausting the retry loop falls through to
    // `Clear { goal: request }` — is exercised purely structurally: `validate_intent` returning
    // `None` on both attempts is exactly the condition `analyze_intent`'s loop falls through on,
    // and that path is covered by the `validate_intent_rejects_*` tests above.
}
