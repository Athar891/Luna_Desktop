//! Intent Analyzer (Phase 12A/12B) — decides, before `planner::plan` ever runs, whether a request
//! is concrete enough to plan directly or ambiguous enough to need a clarifying question. See
//! `docs/intelligent-planner.md` §4/§5 for the full design and the reasoning behind every choice
//! below; this comment only summarizes.
//!
//! 12B: takes a `WorldModel` and injects the same bounded world-state digest
//! (`WorldSnapshot::digest`) `planner::plan` already does, mirroring its exact best-effort
//! discipline — a `world.snapshot()` failure degrades to analyzing intent with no world context
//! rather than failing the whole call, and the one snapshot taken is reused across both attempts
//! of the retry loop rather than re-snapshotting per attempt (re-triggering a real vision call for
//! no benefit).
//!
//! Phase 12.2 (planner intelligence): two real gaps closed here, both confirmed by direct code
//! reading against the module's own pre-12.2 behavior, not assumed:
//! - **Confidence (12.2A/12.2B).** Pre-12.2, the model's own `clear: true` was trusted absolutely —
//!   real-device testing found ambiguous requests like "clean my Downloads" sometimes coming back
//!   `clear: true` with a guessed goal instead of a clarifying question. `confidence` is a new,
//!   lenient (never blocks parsing on its own — see `parse_confidence`) self-reported signal: a
//!   `clear: true` response whose own `confidence` is `low` is *not* trusted — Rust overrides it to
//!   `Unsupported { code: LowConfidence }` rather than planning on a claim the model itself wasn't
//!   sure of.
//! - **Honest degrade, never a guess (Rule 3).** Pre-12.2, exhausting the retry budget degraded to
//!   `Clear { goal: request.to_string() }` — i.e. "I got no usable signal, so I'll guess this is
//!   clear and plan it directly." That is exactly the kind of guess this phase forbids; it now
//!   degrades to `Unsupported { code: LowConfidence }` instead, matching `LowConfidence`'s other use
//!   above (both are "no trustworthy signal to plan on").
//! - **Ask exactly once (12.2B).** `analyze_intent` takes `already_clarified: bool`. If the caller
//!   is re-submitting a request that already went through one clarification round and the model
//!   *still* says ambiguous, that is converted to `Unsupported { code: AmbiguousIntent }` instead of
//!   asking a second clarifying question — a real, previously-unenforced gap: nothing before this
//!   stopped an indefinite clarification loop if the model kept finding the (clarified) request
//!   ambiguous.
//!
//! Retry policy (12.2D): retries only on `ollama::RequestFailure::Transient`, mirroring
//! `planner::plan`'s identical fix and identical reasoning — see that function's doc comment.

use serde::Deserialize;

use crate::ollama;
use crate::world::WorldModel;

use super::capability::{parse_capability_category, CapabilityCategory, CapabilityRegistry};
use super::result::UnsupportedReasonCode;

pub mod fast_path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntentConfidence {
    High,
    Medium,
    Low,
}

/// Lenient, never-fails parse of the model's free-text confidence self-report: trims/lowercases
/// before matching, and any unrecognized or absent value is `None` — treated identically to "the
/// model didn't provide a confidence signal," i.e. proceed normally, never blocking on this
/// optional field the way a stricter `#[derive(Deserialize)]` enum would (which would fail parsing
/// the *entire* response over something as small as an unexpected string, exactly what Phase 12.2
/// exists to make the pipeline more resilient against, not more fragile).
fn parse_confidence(raw: Option<&str>) -> Option<IntentConfidence> {
    match raw?.trim().to_lowercase().as_str() {
        "high" => Some(IntentConfidence::High),
        "medium" => Some(IntentConfidence::Medium),
        "low" => Some(IntentConfidence::Low),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum IntentAnalysis {
    /// A concrete, actionable goal — possibly the model's own normalized restatement of the raw
    /// request, not necessarily the user's literal words. This is what gets handed to
    /// `planner::plan`, not the raw request itself. `categories` (Phase 12.2C) is the same
    /// response's own self-reported guess at which capability categories are relevant — empty when
    /// the model didn't confidently pick one, which `CapabilityRegistry::describe_for_planner_
    /// filtered` treats as "show the full vocabulary" (fail open, never a hidden capability).
    Clear { goal: String, categories: Vec<CapabilityCategory> },
    /// The request could reasonably be interpreted more than one meaningfully different way given
    /// Luna's actual capabilities. `question` is one short, specific clarifying question — never a
    /// guess.
    NeedsClarification { question: String },
    /// Phase 12.2: an honest refusal at the intent stage itself, before `planner::plan` is ever
    /// called — see the module doc comment for the two paths that reach this.
    Unsupported { reason: String, code: UnsupportedReasonCode },
}

#[derive(Debug, Default, Deserialize)]
struct LlmIntentResponse {
    #[serde(default)]
    clear: bool,
    #[serde(default)]
    goal: Option<String>,
    #[serde(default)]
    question: Option<String>,
    /// Raw string, not a strict enum — see `parse_confidence` for why leniency here matters.
    #[serde(default)]
    confidence: Option<String>,
    /// Raw strings, not strict enums — same leniency discipline as `confidence`
    /// (`parse_capability_category` skips anything unrecognized rather than failing the whole
    /// response). Phase 12.2C.
    #[serde(default)]
    categories: Vec<String>,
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
         Also rate your own confidence as \"high\", \"medium\", or \"low\": a request like \"open \
         Safari\" is high confidence; a request like \"clean my Downloads\" that could reasonably \
         mean organizing files, deleting temporary files, or removing duplicates is low confidence \
         even if you can restate a goal for it — rate honestly, do not inflate confidence just \
         because you produced an answer. \
         If it is clear, also list which of these categories the request needs, as a JSON array \
         (only include a category if you are genuinely confident it applies; when unsure, leave \
         the array empty rather than guessing): \"application\" (opening or switching to an app), \
         \"ui_interaction\" (clicking, typing, or reading what's on screen), \"file_organization\" \
         (files or folders), \"browser\" (searching in a browser). \
         Reply with ONLY strict JSON, no other text, in exactly one of these two shapes: \
         {{\"clear\": true, \"goal\": \"...\", \"confidence\": \"high\"|\"medium\"|\"low\", \
         \"categories\": [\"...\"]}} or {{\"clear\": false, \"question\": \"...\"}}."
    )
}

async fn request_intent(client: &reqwest::Client, model: &str, request: &str, capabilities_json: &serde_json::Value, world_digest: Option<&str>) -> Result<LlmIntentResponse, ollama::RequestFailure> {
    let prompt = build_prompt(request, capabilities_json, world_digest);
    ollama::generate_json(client, model, &prompt).await
}

/// Rejects a response whose declared branch is missing its required text — never partially
/// accepts (e.g. `clear: true` with no `goal`) — mirroring `planner::validate_plan`'s "reject the
/// whole thing, retry once" discipline. A `clear: true` response self-reporting `low` confidence is
/// accepted as *parseable* but converted to `Unsupported` here rather than trusted as `Clear` — see
/// the module doc comment.
fn validate_intent(parsed: LlmIntentResponse) -> Option<IntentAnalysis> {
    if parsed.clear {
        let goal = parsed.goal?;
        if goal.trim().is_empty() {
            return None;
        }
        if parse_confidence(parsed.confidence.as_deref()) == Some(IntentConfidence::Low) {
            return Some(IntentAnalysis::Unsupported {
                reason: format!("Not confident enough about what \"{goal}\" means to act on it without more detail."),
                code: UnsupportedReasonCode::LowConfidence,
            });
        }
        let categories = parsed.categories.iter().filter_map(|c| parse_capability_category(c)).collect();
        Some(IntentAnalysis::Clear { goal, categories })
    } else {
        let question = parsed.question?;
        if question.trim().is_empty() {
            return None;
        }
        Some(IntentAnalysis::NeedsClarification { question })
    }
}

/// The "ask exactly one clarification" policy (12.2B), pulled out as a pure function so it's
/// directly unit-testable without a live Ollama call: a freshly-validated `NeedsClarification` is
/// converted to `Unsupported { code: AmbiguousIntent }` when `already_clarified` is `true` — i.e.
/// this request already went through one clarification round and the model *still* finds it
/// ambiguous. Every other analysis passes through unchanged.
fn apply_ask_once_policy(analysis: IntentAnalysis, already_clarified: bool) -> IntentAnalysis {
    match analysis {
        IntentAnalysis::NeedsClarification { .. } if already_clarified => IntentAnalysis::Unsupported {
            reason: "That's still not clear enough, even after asking once.".to_string(),
            code: UnsupportedReasonCode::AmbiguousIntent,
        },
        other => other,
    }
}

/// Analyzes `request` for clarity. See the module doc comment for the 12.2 changes to both the
/// retry policy and the exhausted-retries degrade path; `already_clarified` (12.2B) converts a
/// second consecutive ambiguity finding into an honest refusal instead of asking again.
pub async fn analyze_intent(request: &str, ollama_client: &reqwest::Client, model: &str, capabilities: &CapabilityRegistry, world: &WorldModel, already_clarified: bool) -> IntentAnalysis {
    let capabilities_json = capabilities.describe_for_planner();
    let snapshot = world.snapshot().await.ok();
    let digest = snapshot.as_deref().map(crate::world::WorldSnapshot::digest);
    for attempt in 0..2 {
        let parsed = match request_intent(ollama_client, model, request, &capabilities_json, digest.as_deref()).await {
            Ok(parsed) => parsed,
            Err(failure) if failure.is_retryable() => {
                tracing::info!(attempt, ?failure, "intent: transient request failure, retrying");
                continue;
            }
            Err(failure) => {
                tracing::info!(attempt, ?failure, "intent: request failure is deterministic, not retrying");
                break;
            }
        };
        // Captured before `validate_intent` consumes `parsed` — Phase 12.3D observability: the
        // model's self-reported confidence is otherwise only ever read once, inside
        // `validate_intent`'s low-confidence override, and then dropped.
        let confidence = parsed.confidence.clone();
        let Some(analysis) = validate_intent(parsed) else {
            tracing::info!(attempt, ?confidence, "intent: rejected attempt — deterministic, not retrying");
            break;
        };
        let analysis = apply_ask_once_policy(analysis, already_clarified);
        match &analysis {
            IntentAnalysis::Clear { goal, categories } => tracing::info!(attempt, ?confidence, goal, ?categories, "intent: clear"),
            IntentAnalysis::NeedsClarification { .. } => tracing::info!(attempt, ?confidence, "intent: needs clarification"),
            IntentAnalysis::Unsupported { reason, code } => tracing::info!(attempt, ?confidence, reason, ?code, "intent: refusing rather than guessing"),
        }
        return analysis;
    }
    tracing::info!("intent: degraded to Unsupported{{code: LowConfidence}} after exhausting retries");
    IntentAnalysis::Unsupported {
        reason: "Could not confidently understand this request.".to_string(),
        code: UnsupportedReasonCode::LowConfidence,
    }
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
        let parsed = LlmIntentResponse { clear: true, goal: Some("Open Safari".into()), ..Default::default() };
        assert_eq!(validate_intent(parsed), Some(IntentAnalysis::Clear { goal: "Open Safari".into(), categories: vec![] }));
    }

    #[test]
    fn validate_intent_accepts_an_unclear_response_with_a_question() {
        let parsed = LlmIntentResponse { clear: false, question: Some("Which folder do you mean?".into()), ..Default::default() };
        assert_eq!(validate_intent(parsed), Some(IntentAnalysis::NeedsClarification { question: "Which folder do you mean?".into() }));
    }

    #[test]
    fn validate_intent_rejects_clear_with_a_missing_goal() {
        let parsed = LlmIntentResponse { clear: true, ..Default::default() };
        assert_eq!(validate_intent(parsed), None);
    }

    #[test]
    fn validate_intent_rejects_clear_with_an_empty_goal() {
        let parsed = LlmIntentResponse { clear: true, goal: Some("   ".into()), ..Default::default() };
        assert_eq!(validate_intent(parsed), None);
    }

    #[test]
    fn validate_intent_rejects_unclear_with_a_missing_question() {
        let parsed = LlmIntentResponse { clear: false, ..Default::default() };
        assert_eq!(validate_intent(parsed), None);
    }

    #[test]
    fn validate_intent_rejects_unclear_with_an_empty_question() {
        let parsed = LlmIntentResponse { clear: false, question: Some("".into()), ..Default::default() };
        assert_eq!(validate_intent(parsed), None);
    }

    // ==== Phase 12.2A/12.2B: confidence, honest refusal instead of guessing ====

    #[test]
    fn parse_confidence_is_case_and_whitespace_insensitive() {
        assert_eq!(parse_confidence(Some(" High ")), Some(IntentConfidence::High));
        assert_eq!(parse_confidence(Some("MEDIUM")), Some(IntentConfidence::Medium));
        assert_eq!(parse_confidence(Some("low")), Some(IntentConfidence::Low));
    }

    #[test]
    fn parse_confidence_returns_none_for_absent_or_unrecognized_values() {
        assert_eq!(parse_confidence(None), None);
        assert_eq!(parse_confidence(Some("very sure")), None);
        assert_eq!(parse_confidence(Some("")), None);
    }

    #[test]
    fn validate_intent_accepts_a_clear_response_with_high_or_medium_confidence() {
        let high = LlmIntentResponse { clear: true, goal: Some("Open Safari".into()), confidence: Some("high".into()), ..Default::default() };
        assert_eq!(validate_intent(high), Some(IntentAnalysis::Clear { goal: "Open Safari".into(), categories: vec![] }));
        let medium = LlmIntentResponse { clear: true, goal: Some("Open Safari".into()), confidence: Some("medium".into()), ..Default::default() };
        assert_eq!(validate_intent(medium), Some(IntentAnalysis::Clear { goal: "Open Safari".into(), categories: vec![] }));
    }

    #[test]
    fn validate_intent_accepts_a_clear_response_with_no_confidence_reported_at_all() {
        // Missing confidence is never treated as a refusal signal — it's optional, backward-
        // compatible context, not a required field a model must supply.
        let parsed = LlmIntentResponse { clear: true, goal: Some("Open Safari".into()), confidence: None, ..Default::default() };
        assert_eq!(validate_intent(parsed), Some(IntentAnalysis::Clear { goal: "Open Safari".into(), categories: vec![] }));
    }

    #[test]
    fn validate_intent_converts_a_low_confidence_clear_response_into_unsupported() {
        // The real Phase 12.2 fix: the model's own `clear: true` is not trusted absolutely anymore
        // when it self-reports low confidence — this is what closes the "Clean Downloads" gap.
        let parsed = LlmIntentResponse { clear: true, goal: Some("clean the downloads folder".into()), confidence: Some("low".into()), ..Default::default() };
        assert_eq!(
            validate_intent(parsed),
            Some(IntentAnalysis::Unsupported {
                reason: "Not confident enough about what \"clean the downloads folder\" means to act on it without more detail.".into(),
                code: UnsupportedReasonCode::LowConfidence,
            })
        );
    }

    #[test]
    fn validate_intent_unrecognized_confidence_string_does_not_trigger_a_refusal() {
        // An unrecognized confidence value degrades to "no signal" (parse_confidence returns
        // None), not to a hard rejection of the whole response — the model still gets a normal
        // Clear outcome rather than the entire attempt being wasted over one garbled field.
        let parsed = LlmIntentResponse { clear: true, goal: Some("Open Safari".into()), confidence: Some("sort of sure".into()), ..Default::default() };
        assert_eq!(validate_intent(parsed), Some(IntentAnalysis::Clear { goal: "Open Safari".into(), categories: vec![] }));
    }

    // ==== Phase 12.2C: category self-report on the Clear branch ====

    #[test]
    fn validate_intent_parses_recognized_categories() {
        let parsed = LlmIntentResponse { clear: true, goal: Some("Open Safari".into()), categories: vec!["application".into()], ..Default::default() };
        assert_eq!(validate_intent(parsed), Some(IntentAnalysis::Clear { goal: "Open Safari".into(), categories: vec![CapabilityCategory::Application] }));
    }

    #[test]
    fn validate_intent_silently_drops_unrecognized_categories_rather_than_failing() {
        // Same leniency discipline as confidence: a garbled/invented category name is dropped, not
        // treated as grounds to reject the whole response.
        let parsed = LlmIntentResponse { clear: true, goal: Some("Open Safari".into()), categories: vec!["application".into(), "not_a_real_category".into()], ..Default::default() };
        assert_eq!(validate_intent(parsed), Some(IntentAnalysis::Clear { goal: "Open Safari".into(), categories: vec![CapabilityCategory::Application] }));
    }

    #[test]
    fn validate_intent_defaults_to_no_categories_when_absent() {
        let parsed = LlmIntentResponse { clear: true, goal: Some("Open Safari".into()), ..Default::default() };
        assert_eq!(validate_intent(parsed), Some(IntentAnalysis::Clear { goal: "Open Safari".into(), categories: vec![] }));
    }

    // ==== Phase 12.2B: ask exactly one clarification ====

    #[test]
    fn apply_ask_once_policy_passes_clarification_through_on_the_first_round() {
        let analysis = IntentAnalysis::NeedsClarification { question: "Which folder?".into() };
        assert_eq!(apply_ask_once_policy(analysis.clone(), false), analysis);
    }

    #[test]
    fn apply_ask_once_policy_refuses_a_second_consecutive_ambiguity_finding() {
        let analysis = IntentAnalysis::NeedsClarification { question: "Which folder?".into() };
        assert_eq!(
            apply_ask_once_policy(analysis, true),
            IntentAnalysis::Unsupported {
                reason: "That's still not clear enough, even after asking once.".into(),
                code: UnsupportedReasonCode::AmbiguousIntent,
            }
        );
    }

    #[test]
    fn apply_ask_once_policy_leaves_clear_and_unsupported_untouched_regardless_of_already_clarified() {
        let clear = IntentAnalysis::Clear { goal: "Open Safari".into(), categories: vec![] };
        assert_eq!(apply_ask_once_policy(clear.clone(), true), clear);
        let unsupported = IntentAnalysis::Unsupported { reason: "x".into(), code: UnsupportedReasonCode::NoCapability };
        assert_eq!(apply_ask_once_policy(unsupported.clone(), true), unsupported);
    }

    // `analyze_intent`'s own live-Ollama call path is deliberately not unit-tested here, matching
    // `planner::plan`'s own established convention (`docs/intelligent-planner.md` §3) — a real
    // network call to a possibly-running local Ollama instance would be non-deterministic (it
    // might actually succeed on a dev machine with `phi3:mini` installed), not a reliable proof of
    // the degrade path. The degrade behavior itself (Phase 12.2: exhausting the retry loop now
    // falls through to `Unsupported { code: LowConfidence }`, never a guessed `Clear`) is exercised
    // purely structurally: `validate_intent` returning `None` on both attempts is exactly the
    // condition `analyze_intent`'s loop falls through on, and that path is covered by the
    // `validate_intent_rejects_*` tests above; the ask-once conversion itself is covered directly
    // by the `apply_ask_once_policy_*` tests just above, without needing a live call either.
}
