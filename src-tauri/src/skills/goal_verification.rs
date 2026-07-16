//! Goal Completion Verification (12H) — a holistic, LLM-mediated check of whether the user's
//! original request looks satisfied by the post-execution world. Distinct from, and layered on
//! top of, `Skill::verify()`'s existing per-step verification (`skills/mod.rs:62-63`) — a run can
//! have every step individually `verified` while the overall goal is still visibly wrong (or vice
//! versa), and nothing before this asked that broader question. See
//! `docs/intelligent-planner.md` §11.
//!
//! Advisory only: never blocks, never changes a run's actual `status`, and degrades to `None`
//! ("couldn't confirm either way") on any failure — a snapshot failure, a malformed/unreachable
//! model response after one retry — mirroring `skills::intent::analyze_intent`'s own degrade
//! discipline (12A). Unlike `analyze_intent`, there is no safe non-`None` fallback here: this
//! check's entire point is comparing against real screen content, so with no snapshot there is
//! nothing honest to report.

use serde::{Deserialize, Serialize};

use crate::ollama;
use crate::world::WorldModel;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoalVerification {
    pub achieved: bool,
    pub reason: String,
}

#[derive(Debug, Deserialize)]
struct LlmGoalVerification {
    achieved: bool,
    #[serde(default)]
    reason: Option<String>,
}

fn build_prompt(request: &str, world_digest: &str) -> String {
    format!(
        "A user asked Luna to do the following: \"{request}\". Luna's skill engine just finished \
         executing a plan for this request. Here is what is now visible on screen: {world_digest} \
         Based only on what's actually visible, does it look like the request was accomplished? \
         Reply with ONLY strict JSON, no other text, in exactly this shape: \
         {{\"achieved\": true, \"reason\": \"...\"}} or {{\"achieved\": false, \"reason\": \"...\"}}."
    )
}

fn validate(parsed: LlmGoalVerification) -> Option<GoalVerification> {
    let reason = parsed.reason?;
    if reason.trim().is_empty() {
        return None;
    }
    Some(GoalVerification { achieved: parsed.achieved, reason })
}

/// One `world.snapshot()` attempt (not retried — a snapshot failure means there is nothing to
/// honestly verify against), then validate-then-retry-once on the model call, same shape as
/// `skills::planner::plan`/`skills::intent::analyze_intent`.
pub async fn verify_goal_completion(request: &str, ollama_client: &reqwest::Client, model: &str, world: &WorldModel) -> Option<GoalVerification> {
    let snapshot = world.snapshot().await.ok()?;
    let digest = snapshot.digest();
    for _attempt in 0..2 {
        if let Ok(raw) = ollama::generate(ollama_client, model, &build_prompt(request, &digest)).await {
            if let Some(parsed) = ollama::extract_json_object::<LlmGoalVerification>(&raw) {
                if let Some(result) = validate(parsed) {
                    return Some(result);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_prompt_includes_the_request_and_the_world_digest() {
        let prompt = build_prompt("open Safari", "Frontmost window: \"Safari\"");
        assert!(prompt.contains("open Safari"));
        assert!(prompt.contains("Frontmost window"));
        assert!(prompt.contains("Reply with ONLY strict JSON"));
    }

    #[test]
    fn validate_accepts_an_achieved_response_with_a_reason() {
        let parsed = LlmGoalVerification { achieved: true, reason: Some("Safari is now frontmost".into()) };
        assert_eq!(validate(parsed), Some(GoalVerification { achieved: true, reason: "Safari is now frontmost".into() }));
    }

    #[test]
    fn validate_accepts_a_not_achieved_response_with_a_reason() {
        let parsed = LlmGoalVerification { achieved: false, reason: Some("Safari is not visible".into()) };
        assert_eq!(validate(parsed), Some(GoalVerification { achieved: false, reason: "Safari is not visible".into() }));
    }

    #[test]
    fn validate_rejects_a_missing_reason() {
        let parsed = LlmGoalVerification { achieved: true, reason: None };
        assert_eq!(validate(parsed), None);
    }

    #[test]
    fn validate_rejects_an_empty_reason() {
        let parsed = LlmGoalVerification { achieved: true, reason: Some("   ".into()) };
        assert_eq!(validate(parsed), None);
    }

    // `verify_goal_completion`'s own live-Ollama call path is deliberately not unit-tested here,
    // matching `analyze_intent`/`planner::plan`'s established convention — see their own test
    // modules' identical note.
}
