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
use crate::skills::capability::{CapabilityInvocation, CapabilityRegistry};
use crate::skills::engine::RunSummary;
use crate::skills::intent::{self, IntentAnalysis};
use crate::skills::metrics::{PlannerMetrics, PlannerMetricsSnapshot};
use crate::skills::planner::PlanOutcome;
use crate::skills::result::UnsupportedReasonCode;
use crate::skills::{planner, ResumeDecision, RunMode, SkillEngine, SkillInput, SkillMetadata};

pub struct SkillEngineState(pub Arc<SkillEngine>);

/// Phase 12.3E — local-only planner/intent metrics, managed as their own Tauri state (rather than
/// a new field on `SkillEngine`) so this is purely additive: `SkillEngine`'s own public API is
/// untouched. See `skills::metrics` for what's actually counted and why.
#[derive(Default)]
pub struct PlannerMetricsState(pub Arc<PlannerMetrics>);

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

/// Phase 12.4A — a `click_element`/`press_key`/`type_text` request needs no model reasoning to
/// decide which capability applies or how to fill its params, so it can skip both the intent and
/// planner LLM calls entirely, exactly mirroring `fast_path_launch`'s own shape and safety
/// discipline: the synthesized invocation still flows through the normal `run_plan -> resolve`
/// path, so nothing about execution-time resolution (e.g. `click_element`'s AX element lookup) is
/// skipped, only the reasoning that picked it.
fn fast_path_exec(request: &str, capabilities: &CapabilityRegistry) -> Option<CapabilityInvocation> {
    let invocation = intent::fast_path::recognize_deterministic_action(request)?;
    capabilities.get(&invocation.capability)?;
    Some(invocation)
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
/// Phase 12.3E — a point-in-time read of the local planner/intent counters `skill_plan` maintains.
/// Local only: nothing here is ever sent anywhere, it's purely for on-device diagnostics.
#[tauri::command]
pub fn skill_metrics(state: State<'_, PlannerMetricsState>) -> PlannerMetricsSnapshot {
    state.0.snapshot()
}

#[tauri::command]
pub async fn skill_plan(
    state: State<'_, SkillEngineState>,
    ollama: State<'_, OllamaClientState>,
    metrics: State<'_, PlannerMetricsState>,
    request: String,
    mode: String,
    already_clarified: bool,
) -> Result<SkillPlanOutcome, String> {
    let run_mode = parse_mode(&mode)?;
    // Phase 12.4D — a total wall-clock timer spanning every branch below, so the app-launch
    // (<300ms) and browser-search (<500ms) latency targets are directly checkable against a single
    // log line, rather than having to sum `intent_ms`/`plan_ms`/`goal_verify_ms` by hand.
    let total_start = std::time::Instant::now();

    if let Some(invocation) = fast_path_launch(&request, state.0.capabilities().get("launch_app").is_some()) {
        let run_id = state.0.run_plan(vec![invocation], Some(&request), run_mode).await.map_err(|e| e.to_string())?;
        let total_ms = total_start.elapsed().as_millis() as u64;
        tracing::info!(run_id, total_ms, "skill_plan: fast path (bare app launch), no LLM call");
        return Ok(SkillPlanOutcome::Planned { run_id });
    }

    if let Some(invocation) = fast_path_exec(&request, state.0.capabilities()) {
        metrics.0.record_exec_fast_path_hit();
        let run_id = state.0.run_plan(vec![invocation], Some(&request), run_mode).await.map_err(|e| e.to_string())?;
        let total_ms = total_start.elapsed().as_millis() as u64;
        tracing::info!(run_id, total_ms, "skill_plan: fast path (deterministic action), no LLM call");
        return Ok(SkillPlanOutcome::Planned { run_id });
    }

    let intent_start = std::time::Instant::now();
    let mut used_intent_llm = false;
    let intent_result = match intent::fast_path::recognize(&request) {
        Some(analysis) => {
            metrics.0.record_fast_path_hit();
            match &analysis {
                IntentAnalysis::Clear { goal, categories } => tracing::info!(goal, ?categories, "skill_plan: fast path matched, no intent LLM call"),
                _ => tracing::info!("skill_plan: fast path matched, no intent LLM call"),
            }
            analysis
        }
        None => {
            metrics.0.record_fast_path_miss();
            metrics.0.record_llm_intent_call();
            used_intent_llm = true;
            tracing::info!("skill_plan: fast path skipped, using intent LLM");
            intent::analyze_intent(&request, &ollama.0, DEFAULT_MODEL, state.0.capabilities(), state.0.world(), already_clarified).await
        }
    };
    let intent_ms = intent_start.elapsed().as_millis() as u64;
    if used_intent_llm {
        metrics.0.record_intent_latency_ms(intent_ms);
    }
    match intent_result {
        IntentAnalysis::NeedsClarification { question } => {
            metrics.0.record_clarification();
            let total_ms = total_start.elapsed().as_millis() as u64;
            tracing::info!(intent_ms, total_ms, "skill_plan: needs clarification");
            Ok(SkillPlanOutcome::NeedsClarification { question })
        }
        IntentAnalysis::Unsupported { reason, code } => {
            metrics.0.record_unsupported();
            let total_ms = total_start.elapsed().as_millis() as u64;
            tracing::info!(intent_ms, total_ms, reason, ?code, "skill_plan: unsupported at intent stage");
            Ok(SkillPlanOutcome::Unsupported { reason, code })
        }
        IntentAnalysis::Clear { goal, categories } => {
            if let Some(invocations) = state.0.cached_plan(&goal).await {
                metrics.0.record_planner_success();
                let run_id = state.0.run_plan(invocations, Some(&request), run_mode).await.map_err(|e| e.to_string())?;
                let total_ms = total_start.elapsed().as_millis() as u64;
                tracing::info!(intent_ms, total_ms, run_id, goal, "skill_plan: plan cache hit, no planner LLM call");
                return Ok(SkillPlanOutcome::Planned { run_id });
            }

            let plan_start = std::time::Instant::now();
            let outcome = planner::plan(&goal, &ollama.0, DEFAULT_MODEL, state.0.capabilities(), state.0.world(), &categories).await.map_err(|e| e.to_string())?;
            let plan_ms = plan_start.elapsed().as_millis() as u64;
            metrics.0.record_planner_latency_ms(plan_ms);
            match outcome {
                PlanOutcome::Unsupported { reason, code } => {
                    metrics.0.record_planner_failure();
                    metrics.0.record_unsupported();
                    let total_ms = total_start.elapsed().as_millis() as u64;
                    tracing::info!(intent_ms, plan_ms, total_ms, reason, ?code, "skill_plan: unsupported at planner stage");
                    Ok(SkillPlanOutcome::Unsupported { reason, code })
                }
                PlanOutcome::Steps(invocations) => {
                    metrics.0.record_planner_success();
                    state.0.cache_plan_if_safe(&goal, &invocations).await;
                    let run_id = state.0.run_plan(invocations, Some(&request), run_mode).await.map_err(|e| e.to_string())?;
                    let total_ms = total_start.elapsed().as_millis() as u64;
                    tracing::info!(intent_ms, plan_ms, total_ms, run_id, goal, "skill_plan: planned");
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

    // ==== fast_path_exec (Phase 12.4A) ====

    struct FixedCapability {
        descriptor: crate::skills::capability::CapabilityDescriptor,
    }

    #[async_trait::async_trait]
    impl crate::skills::capability::Capability for FixedCapability {
        fn descriptor(&self) -> &crate::skills::capability::CapabilityDescriptor {
            &self.descriptor
        }
        async fn resolve(&self, params: &serde_json::Value, _world: &crate::world::WorldModel) -> Result<Vec<crate::skills::capability::SkillStep>, crate::skills::result::SkillError> {
            Ok(vec![crate::skills::capability::SkillStep::new(self.descriptor.name, params.clone())])
        }
    }

    fn registry_with(names: &[&'static str]) -> CapabilityRegistry {
        let mut registry = CapabilityRegistry::new();
        for name in names {
            registry.register(std::sync::Arc::new(FixedCapability {
                descriptor: crate::skills::capability::CapabilityDescriptor {
                    name,
                    description: "test capability",
                    params_schema: serde_json::json!({}),
                    category: crate::skills::capability::CapabilityCategory::UiInteraction,
                },
            }));
        }
        registry
    }

    #[test]
    fn fast_path_exec_fires_for_click_press_type_when_capability_is_registered() {
        let registry = registry_with(&["click_element", "press_key", "type_text"]);

        let click = fast_path_exec("click Save", &registry).unwrap();
        assert_eq!(click.capability, "click_element");
        assert_eq!(click.params["description"], "Save");

        let press = fast_path_exec("press Enter", &registry).unwrap();
        assert_eq!(press.capability, "press_key");

        let type_action = fast_path_exec("type hello", &registry).unwrap();
        assert_eq!(type_action.capability, "type_text");
    }

    #[test]
    fn fast_path_exec_does_not_fire_when_the_capability_is_not_registered() {
        // Defensive: even a textually-matching request must not synthesize an invocation for a
        // capability the registry doesn't actually have — same discipline as `fast_path_launch`.
        let registry = registry_with(&[]);
        assert!(fast_path_exec("click Save", &registry).is_none());
    }

    #[test]
    fn fast_path_exec_does_not_fire_for_an_unrelated_request() {
        let registry = registry_with(&["click_element", "press_key", "type_text"]);
        assert!(fast_path_exec("clean my Downloads", &registry).is_none());
        assert!(fast_path_exec("open Finder", &registry).is_none());
        assert!(fast_path_exec("search Google for Rust ownership", &registry).is_none());
    }
}
