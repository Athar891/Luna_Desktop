//! Bootstrap capability registration: one capability per shipped skill (primitive or composite),
//! each resolving 1:1 to that skill by forwarding `params` unchanged as its `SkillInput`.
//!
//! This is a deliberate bootstrap, not the Capability Layer's end state: with no divergent skills
//! yet (no platform-specific alternative, no fallback), a 1:1 identity mapping is the honest
//! starting point — the seam for a capability to later pick between skills or expand into
//! multiple steps (`docs/skill-engine.md` §5) already exists in `Capability::resolve`, unused
//! only because nothing needs it yet. A capability's descriptor reuses that skill's own
//! `description`/`input_schema` directly, so the planner's vocabulary never drifts out of sync
//! with the skill it names.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

use crate::commands::actions::expand_tilde;
use crate::workmode::{classify, plan, scan};

use super::capability::{Capability, CapabilityDescriptor, CapabilityRegistry, SkillStep};
use super::primitive::launch_app::{app_display_name, is_frontmost};
use crate::world::WorldModel;
use super::registry::SkillRegistry;
use super::result::SkillError;

struct IdentityCapability {
    descriptor: CapabilityDescriptor,
    skill_name: &'static str,
}

#[async_trait]
impl Capability for IdentityCapability {
    fn descriptor(&self) -> &CapabilityDescriptor {
        &self.descriptor
    }

    async fn resolve(&self, params: &serde_json::Value, _world: &WorldModel) -> Result<Vec<SkillStep>, SkillError> {
        Ok(vec![SkillStep::new(self.skill_name, params.clone())])
    }
}

/// Registers one identity capability per skill already in `skills`. Called once at startup from
/// `lib.rs`, after both `primitive::register_all` and `composite::register_all`.
///
/// `launch_app`'s identity registration is immediately overwritten by the more capable
/// `LaunchAppCapability` below (12C) — same `HashMap` key, `CapabilityRegistry::register` is a
/// plain insert, so registering a second capability under an already-used name replaces it. The
/// loop still registers it identically first so this stays true even if `launch_app`'s own
/// `SkillMetadata` (description/`input_schema`) ever changes — `LaunchAppCapability::new` reads
/// that same metadata rather than hardcoding a second copy of it.
pub fn register_all(capabilities: &mut CapabilityRegistry, skills: &SkillRegistry) {
    for metadata in skills.list() {
        capabilities.register(Arc::new(IdentityCapability {
            descriptor: CapabilityDescriptor { name: metadata.name, description: metadata.description, params_schema: metadata.input_schema.clone() },
            skill_name: metadata.name,
        }));
    }
    if let Some(launch_app_metadata) = skills.get("launch_app").map(|s| s.metadata().clone()) {
        capabilities.register(Arc::new(LaunchAppCapability::new(&launch_app_metadata)));
    }
    capabilities.register(Arc::new(OrganizeFolderCapability::new()));
}

#[derive(Deserialize)]
struct LaunchAppParams {
    app_path: String,
}

/// A genuinely divergent capability (12C, `docs/intelligent-planner.md` §7) — unlike every
/// `IdentityCapability` above, `launch_app` gets its own capability so it can check two things
/// `IdentityCapability` structurally cannot (it has no skill-specific knowledge), both expressed
/// through the *existing* `Capability::resolve` contract rather than any new trait surface:
/// **already-satisfied** (an empty `Vec<SkillStep>` — nothing to do) when the target app is
/// already frontmost, and **feasibility** (`Err(SkillError::PreconditionFailed)`, a plan-time
/// rejection with a clear reason) when no application actually exists at `app_path` — rather than
/// only ever discovering that once `tauri_plugin_opener` fails mid-execution.
struct LaunchAppCapability {
    descriptor: CapabilityDescriptor,
}

impl LaunchAppCapability {
    fn new(skill_metadata: &super::metadata::SkillMetadata) -> Self {
        Self { descriptor: CapabilityDescriptor { name: "launch_app", description: skill_metadata.description, params_schema: skill_metadata.input_schema.clone() } }
    }
}

/// The pure decision core of `LaunchAppCapability::resolve`, taking an already-fetched snapshot
/// (`None` on a `world.snapshot()` failure, matching every other best-effort snapshot use in this
/// codebase) rather than a live `WorldModel` — so it's directly unit-testable with a plain
/// `WorldSnapshot` fixture, no fake `ScreenStateDetector`/vision pipeline needed.
fn launch_app_decision(app_path: &str, params: &serde_json::Value, snapshot: Option<&crate::world::WorldSnapshot>) -> Result<Vec<SkillStep>, SkillError> {
    if !std::path::Path::new(app_path).exists() {
        return Err(SkillError::PreconditionFailed(format!("no application exists at \"{app_path}\"")));
    }
    if let Some(snap) = snapshot {
        if is_frontmost(app_path, snap) {
            return Ok(vec![]);
        }
    }
    Ok(vec![SkillStep::new("launch_app", params.clone())])
}

#[async_trait]
impl Capability for LaunchAppCapability {
    fn descriptor(&self) -> &CapabilityDescriptor {
        &self.descriptor
    }

    async fn resolve(&self, params: &serde_json::Value, world: &WorldModel) -> Result<Vec<SkillStep>, SkillError> {
        let parsed: LaunchAppParams = serde_json::from_value(params.clone()).map_err(|e| SkillError::ValidationFailed(format!("invalid launch_app params: {e}")))?;
        let snapshot = world.snapshot().await.ok();
        launch_app_decision(&parsed.app_path, params, snapshot.as_deref())
    }
}

#[derive(Deserialize)]
struct OrganizeFolderParams {
    root: String,
    request: String,
}

/// A genuinely divergent capability (unlike every `IdentityCapability` above): reuses
/// `workmode::{scan, classify, plan}` wholesale — the exact same, already-audited scan → classify
/// → plan pipeline `workmode_plan` drives — to decide *how many* `move_files` steps this
/// invocation expands into, and what each one moves. Nothing here reimplements that pipeline;
/// this capability only translates its `PlannedOp` output into `SkillStep`s (dropping `mkdir` ops,
/// since `move_files::execute` already creates its destination's parent directory itself).
struct OrganizeFolderCapability {
    descriptor: CapabilityDescriptor,
    ollama_client: reqwest::Client,
    model: &'static str,
}

impl OrganizeFolderCapability {
    fn new() -> Self {
        Self {
            descriptor: CapabilityDescriptor {
                name: "organize_folder",
                description: "Organizes files inside `root` into category subfolders, per the free-text `request`.",
                params_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "root": { "type": "string" }, "request": { "type": "string" } },
                    "required": ["root", "request"]
                }),
            },
            ollama_client: reqwest::Client::new(),
            model: crate::commands::chat::DEFAULT_MODEL,
        }
    }
}

#[async_trait]
impl Capability for OrganizeFolderCapability {
    fn descriptor(&self) -> &CapabilityDescriptor {
        &self.descriptor
    }

    async fn resolve(&self, params: &serde_json::Value, _world: &WorldModel) -> Result<Vec<SkillStep>, SkillError> {
        let parsed: OrganizeFolderParams =
            serde_json::from_value(params.clone()).map_err(|e| SkillError::ValidationFailed(format!("invalid organize_folder params: {e}")))?;
        let root_path = expand_tilde(&parsed.root);

        let files = scan::scan(&root_path).map_err(SkillError::PreconditionFailed)?;
        let classified = classify::classify(&self.ollama_client, self.model, &files).await;
        let generated = plan::plan(&self.ollama_client, self.model, &root_path, &parsed.request, &classified).await;

        Ok(generated
            .ops
            .iter()
            .filter(|op| op.kind == "move")
            .filter_map(|op| {
                let src = op.src.clone()?;
                Some(SkillStep::new("move_files", serde_json::json!({ "root": parsed.root, "src": src, "dst": op.dst })))
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::GuidableWindow;
    use crate::vision::{VisionAnalysis, VisionObservation};
    use crate::world::{ObservationCurrency, WorldSnapshot};
    use std::time::Instant;

    fn fixture_snapshot(frontmost_app_name: &str) -> WorldSnapshot {
        WorldSnapshot {
            snapshot_id: 1,
            currency: ObservationCurrency { capture_generation: 1, stable_state_id: 1 },
            frame_sequence: 1,
            captured_at: Instant::now(),
            last_confirmed_at: Instant::now(),
            window: GuidableWindow { pid: 1, app_name: frontmost_app_name.into(), window_title: "Untitled".into() },
            ax_nodes: Arc::new(vec![]),
            vision: Arc::new(VisionAnalysis { request_id: 1, stable_state_id: 1, frame_sequence: 1, summary: "ok".into(), observations: vec![VisionObservation { description: "ok".into() }] }),
            resolved: None,
        }
    }

    /// Any real, guaranteed-to-exist path — the test binary itself — for the "app exists" cases,
    /// so this test never depends on a specific `/Applications` install being present in CI/sandboxes.
    fn existing_path() -> String {
        std::env::current_exe().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn launch_app_decision_rejects_a_nonexistent_app_path() {
        let result = launch_app_decision("/no/such/path/NoSuchApp.app", &serde_json::json!({}), None);
        assert!(matches!(result, Err(SkillError::PreconditionFailed(_))));
    }

    #[test]
    fn launch_app_decision_is_already_satisfied_when_the_app_is_already_frontmost() {
        let path = existing_path();
        let display_name = app_display_name(&path);
        let snapshot = fixture_snapshot(&display_name);
        let result = launch_app_decision(&path, &serde_json::json!({"app_path": path}), Some(&snapshot)).unwrap();
        assert!(result.is_empty(), "expected no steps when the target app is already frontmost");
    }

    #[test]
    fn launch_app_decision_produces_a_step_when_the_app_is_not_frontmost() {
        let path = existing_path();
        let snapshot = fixture_snapshot("SomeOtherApp");
        let result = launch_app_decision(&path, &serde_json::json!({"app_path": path}), Some(&snapshot)).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].skill, "launch_app");
    }

    #[test]
    fn launch_app_decision_produces_a_step_when_no_snapshot_is_available() {
        let path = existing_path();
        let result = launch_app_decision(&path, &serde_json::json!({"app_path": path}), None).unwrap();
        assert_eq!(result.len(), 1);
    }
}
