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
use crate::skills::engine::RunSummary;
use crate::skills::intent::{self, IntentAnalysis};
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

/// What `skill_plan` returns — either a journaled run, or (12A) a clarifying question the
/// frontend should surface instead of guessing. `serde(tag = "kind")` gives the frontend a
/// discriminated union it can switch on directly (`src/lib/ipc.ts`'s `SkillPlanOutcome`).
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SkillPlanOutcome {
    Planned { run_id: i64 },
    NeedsClarification { question: String },
}

/// Intent Analysis (12A/12B, `docs/intelligent-planner.md` §4/§5) runs first — informed by the
/// same live `WorldModel` snapshot `planner::plan` itself takes — and an ambiguous request
/// short-circuits here with no run ever journaled (`state.0.run_plan` — the only thing that
/// creates a `skill_runs` row — is simply never reached on that branch). A clear request is
/// planned using the model's own normalized `goal`, not the raw `request` — but `run_plan` is
/// still journaled with the raw `request`, since that's what 11H's `replan` later reads verbatim
/// to build its augmented failure prompt (`skills/engine.rs`'s `replan`); only the *planning* call
/// itself benefits from the normalized goal.
#[tauri::command]
pub async fn skill_plan(
    state: State<'_, SkillEngineState>,
    ollama: State<'_, OllamaClientState>,
    request: String,
    mode: String,
) -> Result<SkillPlanOutcome, String> {
    let run_mode = parse_mode(&mode)?;
    match intent::analyze_intent(&request, &ollama.0, DEFAULT_MODEL, state.0.capabilities(), state.0.world()).await {
        IntentAnalysis::NeedsClarification { question } => Ok(SkillPlanOutcome::NeedsClarification { question }),
        IntentAnalysis::Clear { goal } => {
            let invocations = planner::plan(&goal, &ollama.0, DEFAULT_MODEL, state.0.capabilities(), state.0.world()).await.map_err(|e| e.to_string())?;
            let run_id = state.0.run_plan(invocations, Some(&request), run_mode).await.map_err(|e| e.to_string())?;
            Ok(SkillPlanOutcome::Planned { run_id })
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
