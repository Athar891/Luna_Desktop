//! Tauri command surface for the Skill Engine. See `docs/skill-engine.md` §7.2.
//!
//! Deliberately *not* gated by a single top-level `permissions::is_granted` check the way
//! `workmode_scan`/`workmode_plan`/`workmode_execute` all gate on one shared `"workmode"`
//! category — the Skill Engine spans many skills with different `(category, scope)` pairs, so
//! there is no single category to check here. The precise, per-skill gate already happens inside
//! `SkillEngine::run`'s `try_step` (re-checked immediately before every execution attempt, never
//! trusted from planning time), which is the correct place for it.

use std::sync::Arc;

use serde::Serialize;
use tauri::State;

use crate::commands::chat::{OllamaClientState, DEFAULT_MODEL};
use crate::skills::capability::CapabilityInvocation;
use crate::skills::engine::RunSummary;
use crate::skills::intent::{self, IntentAnalysis};
use crate::skills::planner::PlanOutcome;
use crate::skills::result::UnsupportedReasonCode;
use crate::skills::{planner, ResumeDecision, RunMode, SkillEngine, SkillInput, SkillMetadata};

pub struct SkillEngineState(pub Arc<SkillEngine>);

fn parse_mode(mode: &str) -> Result<RunMode, String> {
    match mode {
        "auto" => Ok(RunMode::Auto),
        "preview" => Ok(RunMode::Preview),
        other => Err(format!("invalid mode: {other} (expected 'auto' or 'preview')")),
    }
}

/// Discovery — every registered skill's metadata.
#[tauri::command]
pub fn skill_list(state: State<'_, SkillEngineState>) -> Vec<SkillMetadata> {
    state.0.registry().list()
}

#[tauri::command]
pub fn skill_describe(state: State<'_, SkillEngineState>, name: String) -> Result<SkillMetadata, String> {
    state.0.registry().get(&name).map(|s| s.metadata().clone()).ok_or_else(|| format!("unknown skill: {name}"))
}

/// What `skill_plan` returns — either a journaled run, (12A) a clarifying question, or (Phase
/// 12.1) an honest declaration that no capability can satisfy the request — the frontend should
/// surface either of the latter two instead of guessing. `serde(tag = "kind")` gives the frontend
/// a discriminated union it can switch on directly (`src/lib/ipc.ts`'s `SkillPlanOutcome`).
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SkillPlanOutcome {
    Planned { run_id: i64 },
    NeedsClarification { question: String },
    /// Phase 12.1: mirrors `NeedsClarification` — no run is ever journaled on this branch either.
    /// Distinct from a clarifying question: this means Luna's capabilities genuinely don't cover
    /// the request (e.g. deleting a file), not that the request was ambiguous. `code` (Phase
    /// 12.2J) is machine-readable, for the frontend to branch on without parsing `reason`'s prose.
    Unsupported { reason: String, code: UnsupportedReasonCode },
}

/// Phase 12.2F — a bare "open/launch/start &lt;app&gt;" request never needs an LLM call at all.
/// Extracted as a pure function (taking the same narrow, already-tested
/// `planner::bare_launch_app_name` heuristic plus whether `launch_app` is even registered) purely
/// so the *decision* is directly unit-testable without a live `SkillEngine`. Returns the single
/// `launch_app` invocation to run — the caller still sends it through the normal `run_plan →
/// resolve` path, so `LaunchAppCapability`'s feasibility/already-frontmost check always runs fresh;
/// this only skips intent analysis and the planner LLM call, never the safety checks.
fn fast_path_launch(request: &str, launch_app_registered: bool) -> Option<CapabilityInvocation> {
    if !launch_app_registered {
        return None;
    }
    let app_name = planner::bare_launch_app_name(request)?;
    Some(CapabilityInvocation { capability: "launch_app".to_string(), params: serde_json::json!({ "app_name": app_name }) })
}

/// Intent Analysis (12A/12B, `docs/intelligent-planner.md` §4/§5) runs first — informed by the
/// same live `WorldModel` snapshot `planner::plan` itself takes — and an ambiguous request
/// short-circuits here with no run ever journaled (`state.0.run_plan` — the only thing that
/// creates a `skill_runs` row — is simply never reached on that branch). A clear request is
/// planned using the model's own normalized `goal`, not the raw `request` — but `run_plan` is
/// still journaled with the raw `request`, since that's what 11H's `replan` later reads verbatim
/// to build its augmented failure prompt (`skills/engine.rs`'s `replan`); only the *planning* call
/// itself benefits from the normalized goal.
///
/// Phase 12.2: `already_clarified` should be `true` only when the frontend is re-submitting a
/// request that already went through one clarification round (`skillStore.ts`'s
/// `answerClarification`) — see `intent::analyze_intent`'s own doc comment for what this enforces.
/// Also short-circuits via the fast path (12.2F, no LLM call at all) and the plan cache (12.2H, no
/// planner LLM call) before ever reaching the full intent → plan pipeline.
#[tauri::command]
pub async fn skill_plan(
    state: State<'_, SkillEngineState>,
    ollama: State<'_, OllamaClientState>,
    request: String,
    mode: String,
    already_clarified: bool,
) -> Result<SkillPlanOutcome, String> {
    let run_mode = parse_mode(&mode)?;

    if let Some(invocation) = fast_path_launch(&request, state.0.capabilities().get("launch_app").is_some()) {
        let run_id = state.0.run_plan(vec![invocation], Some(&request), run_mode).await.map_err(|e| e.to_string())?;
        tracing::info!(run_id, "skill_plan: fast path (bare app launch), no LLM call");
        return Ok(SkillPlanOutcome::Planned { run_id });
    }

    let intent_start = std::time::Instant::now();
    let intent_result = intent::analyze_intent(&request, &ollama.0, DEFAULT_MODEL, state.0.capabilities(), state.0.world(), already_clarified).await;
    let intent_ms = intent_start.elapsed().as_millis() as u64;
    match intent_result {
        IntentAnalysis::NeedsClarification { question } => {
            tracing::info!(intent_ms, "skill_plan: needs clarification");
            Ok(SkillPlanOutcome::NeedsClarification { question })
        }
        IntentAnalysis::Unsupported { reason, code } => {
            tracing::info!(intent_ms, reason, ?code, "skill_plan: unsupported at intent stage");
            Ok(SkillPlanOutcome::Unsupported { reason, code })
        }
        IntentAnalysis::Clear { goal, categories } => {
            if let Some(invocations) = state.0.cached_plan(&goal).await {
                let run_id = state.0.run_plan(invocations, Some(&request), run_mode).await.map_err(|e| e.to_string())?;
                tracing::info!(intent_ms, run_id, "skill_plan: plan cache hit, no planner LLM call");
                return Ok(SkillPlanOutcome::Planned { run_id });
            }

            let plan_start = std::time::Instant::now();
            let outcome = planner::plan(&goal, &ollama.0, DEFAULT_MODEL, state.0.capabilities(), state.0.world(), &categories).await.map_err(|e| e.to_string())?;
            let plan_ms = plan_start.elapsed().as_millis() as u64;
            match outcome {
                PlanOutcome::Unsupported { reason, code } => {
                    tracing::info!(intent_ms, plan_ms, reason, ?code, "skill_plan: unsupported at planner stage");
                    Ok(SkillPlanOutcome::Unsupported { reason, code })
                }
                PlanOutcome::Steps(invocations) => {
                    state.0.cache_plan_if_safe(&goal, &invocations).await;
                    let run_id = state.0.run_plan(invocations, Some(&request), run_mode).await.map_err(|e| e.to_string())?;
                    tracing::info!(intent_ms, plan_ms, run_id, "skill_plan: planned");
                    Ok(SkillPlanOutcome::Planned { run_id })
                }
            }
        }
    }
}

/// Runs (or, in Preview Mode, only journals) a single named skill directly — bypasses the
/// planner/Capability Layer entirely, for direct invocation (UI affordances, tests).
#[tauri::command]
pub async fn skill_run(state: State<'_, SkillEngineState>, name: String, input_json: serde_json::Value, mode: String) -> Result<i64, String> {
    let run_mode = parse_mode(&mode)?;
    state.0.run_single(&name, SkillInput(input_json), None, run_mode).await.map_err(|e| e.to_string())
}

/// Executes an already-journaled run (a Preview Mode plan the user has approved, or a
/// single-skill plan journaled but not yet run).
#[tauri::command]
pub async fn skill_run_plan(state: State<'_, SkillEngineState>, run_id: i64) -> Result<RunSummary, String> {
    state.0.run(run_id).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn skill_cancel(state: State<'_, SkillEngineState>, run_id: i64) -> Result<bool, String> {
    Ok(state.0.cancel(run_id).await)
}

#[tauri::command]
pub fn skill_get_run(state: State<'_, SkillEngineState>, run_id: i64) -> Result<RunSummary, String> {
    state.0.get_run(run_id).map_err(|e| e.to_string())
}

/// Resumes a run paused `awaiting_user` — the only way out of that state (`docs/skill-runtime-
/// reliability.md` §5.2). `decision` is `"continue"` (retry the paused step and carry on),
/// `"cancel"`, `"fail"`, or `"replan"` (11H — only valid when the paused step passed the guard;
/// re-checked server-side regardless of what the caller believes).
#[tauri::command]
pub async fn skill_resume(state: State<'_, SkillEngineState>, run_id: i64, decision: String) -> Result<RunSummary, String> {
    let decision = match decision.as_str() {
        "continue" => ResumeDecision::Continue,
        "cancel" => ResumeDecision::Cancel,
        "fail" => ResumeDecision::Fail,
        "replan" => ResumeDecision::Replan,
        other => return Err(format!("invalid decision: {other} (expected 'continue', 'cancel', 'fail', or 'replan')")),
    };
    state.0.resume(run_id, decision).await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ==== fast_path_launch (Phase 12.2F) ====

    #[test]
    fn fast_path_launch_fires_for_a_bare_open_request_when_launch_app_is_registered() {
        let invocation = fast_path_launch("open Finder", true).unwrap();
        assert_eq!(invocation.capability, "launch_app");
        assert_eq!(invocation.params["app_name"], "Finder");
    }

    #[test]
    fn fast_path_launch_does_not_fire_for_an_unrelated_request() {
        assert!(fast_path_launch("clean my Downloads", true).is_none());
    }

    #[test]
    fn fast_path_launch_does_not_fire_when_launch_app_is_not_registered() {
        // Defensive: even a textually-matching request must not synthesize an invocation for a
        // capability the registry doesn't actually have.
        assert!(fast_path_launch("open Finder", false).is_none());
    }
}
