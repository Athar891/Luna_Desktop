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

use super::capability::{Capability, CapabilityCategory, CapabilityDescriptor, CapabilityRegistry, SkillStep};
use super::primitive::launch_app::is_frontmost;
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

/// Static name → `CapabilityCategory` mapping (Phase 12.2C) for every capability
/// `register_all` ever registers — assigned once by direct reasoning about what each capability
/// actually does, not derived from anything at runtime. Kept co-located with `register_all` since
/// it must stay in sync with exactly the set of names that function registers. An unrecognized
/// name (should never happen — every registered capability has an entry here) falls back to
/// `UiInteraction`, the most common/general category, rather than panicking; this is a defensive
/// fallback, not a real code path.
fn category_for(skill_name: &str) -> CapabilityCategory {
    match skill_name {
        "launch_app" | "focus_window" | "open_app_and_click" => CapabilityCategory::Application,
        "observe_ui" | "click_element" | "type_text" | "press_key" | "click_and_type" | "type_into_field" => CapabilityCategory::UiInteraction,
        "move_files" | "reveal_in_finder" | "move_and_reveal" | "organize_folder" => CapabilityCategory::FileOrganization,
        "search_in_browser" => CapabilityCategory::Browser,
        _ => CapabilityCategory::UiInteraction,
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
            descriptor: CapabilityDescriptor {
                name: metadata.name,
                description: metadata.description,
                params_schema: metadata.input_schema.clone(),
                category: category_for(metadata.name),
            },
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
    #[serde(alias = "app_path")]
    app_name: String,
}

/// A genuinely divergent capability (12C, `docs/intelligent-planner.md` §7) — unlike every
/// `IdentityCapability` above, `launch_app` gets its own capability so it can check two things
/// `IdentityCapability` structurally cannot (it has no skill-specific knowledge), both expressed
/// through the *existing* `Capability::resolve` contract rather than any new trait surface:
/// **already-satisfied** (an empty `Vec<SkillStep>` — nothing to do) when the target app is
/// already frontmost, and **feasibility** (`Err(SkillError::PreconditionFailed)`, a plan-time
/// rejection with a clear reason) when no application named `app_name` is actually installed —
/// resolved via `platform::resolve_app_path` (macOS LaunchServices), rather than only ever
/// discovering that once `tauri_plugin_opener` fails mid-execution. This also used to be a plain
/// `Path::exists()` check on a literal path the planner LLM had to invent itself — which is why
/// "Open Finder"/"Open Safari" failed even though the app was genuinely installed: the model
/// guessed a plausible-looking path in the wrong folder, so nothing ever existed at it.
struct LaunchAppCapability {
    descriptor: CapabilityDescriptor,
}

impl LaunchAppCapability {
    fn new(skill_metadata: &super::metadata::SkillMetadata) -> Self {
        Self {
            descriptor: CapabilityDescriptor {
                name: "launch_app",
                description: skill_metadata.description,
                params_schema: skill_metadata.input_schema.clone(),
                category: category_for("launch_app"),
            },
        }
    }
}

/// The pure decision core of `LaunchAppCapability::resolve`, taking an already-resolved path
/// (`None` when `platform::resolve_app_path` couldn't find `app_name`) and an already-fetched
/// snapshot (`None` on a `world.snapshot()` failure, matching every other best-effort snapshot use
/// in this codebase) rather than live dependencies — so it's directly unit-testable with plain
/// fixtures, no real LaunchServices call or fake `ScreenStateDetector`/vision pipeline needed.
fn launch_app_decision(
    app_name: &str,
    params: &serde_json::Value,
    resolved_path: Option<&str>,
    snapshot: Option<&crate::world::WorldSnapshot>,
) -> Result<Vec<SkillStep>, SkillError> {
    if resolved_path.is_none() {
        return Err(SkillError::PreconditionFailed(format!("no application named \"{app_name}\" is installed")));
    }
    if let Some(snap) = snapshot {
        if is_frontmost(app_name, snap) {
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
        let resolved_path = crate::platform::resolve_app_path(&parsed.app_name);
        let snapshot = world.snapshot().await.ok();
        launch_app_decision(&parsed.app_name, params, resolved_path.as_deref(), snapshot.as_deref())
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
                category: category_for("organize_folder"),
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

    #[test]
    fn launch_app_decision_rejects_an_unresolved_app_name() {
        // `resolved_path: None` is what `platform::resolve_app_path` returns for a name no
        // application is installed under — the real-world case that used to be misdiagnosed as a
        // bad literal path (see this function's own doc comment).
        let result = launch_app_decision("NoSuchApp", &serde_json::json!({}), None, None);
        assert!(matches!(result, Err(SkillError::PreconditionFailed(_))));
    }

    #[test]
    fn launch_app_decision_is_already_satisfied_when_the_app_is_already_frontmost() {
        let snapshot = fixture_snapshot("Safari");
        let result = launch_app_decision("Safari", &serde_json::json!({"app_name": "Safari"}), Some("/Applications/Safari.app"), Some(&snapshot)).unwrap();
        assert!(result.is_empty(), "expected no steps when the target app is already frontmost");
    }

    #[test]
    fn launch_app_decision_produces_a_step_when_the_app_is_not_frontmost() {
        let snapshot = fixture_snapshot("SomeOtherApp");
        let result = launch_app_decision("Safari", &serde_json::json!({"app_name": "Safari"}), Some("/Applications/Safari.app"), Some(&snapshot)).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].skill, "launch_app");
    }

    #[test]
    fn launch_app_decision_produces_a_step_when_no_snapshot_is_available() {
        let result = launch_app_decision("Safari", &serde_json::json!({"app_name": "Safari"}), Some("/Applications/Safari.app"), None).unwrap();
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn launch_app_params_accepts_app_name() {
        let parsed: LaunchAppParams = serde_json::from_value(serde_json::json!({ "app_name": "Safari" })).unwrap();
        assert_eq!(parsed.app_name, "Safari");
    }

    #[test]
    fn launch_app_params_still_accepts_the_old_app_path_shape() {
        let parsed: LaunchAppParams = serde_json::from_value(serde_json::json!({ "app_path": "/Applications/Safari.app" })).unwrap();
        assert_eq!(parsed.app_name, "/Applications/Safari.app");
    }

    // ==== category_for (Phase 12.2C) ====

    #[test]
    fn category_for_covers_every_capability_register_all_registers() {
        // Every name `register_all` (this file) ever registers must have a real, deliberate
        // category — this guards against a future capability silently falling through to the
        // defensive `UiInteraction` fallback just because it was never added here.
        let expected = [
            ("launch_app", CapabilityCategory::Application),
            ("focus_window", CapabilityCategory::Application),
            ("open_app_and_click", CapabilityCategory::Application),
            ("observe_ui", CapabilityCategory::UiInteraction),
            ("click_element", CapabilityCategory::UiInteraction),
            ("type_text", CapabilityCategory::UiInteraction),
            ("press_key", CapabilityCategory::UiInteraction),
            ("click_and_type", CapabilityCategory::UiInteraction),
            ("type_into_field", CapabilityCategory::UiInteraction),
            ("move_files", CapabilityCategory::FileOrganization),
            ("reveal_in_finder", CapabilityCategory::FileOrganization),
            ("move_and_reveal", CapabilityCategory::FileOrganization),
            ("organize_folder", CapabilityCategory::FileOrganization),
            ("search_in_browser", CapabilityCategory::Browser),
        ];
        for (name, category) in expected {
            assert_eq!(category_for(name), category, "unexpected category for \"{name}\"");
        }
    }

    #[test]
    fn category_for_falls_back_to_ui_interaction_for_an_unrecognized_name() {
        assert_eq!(category_for("some_future_capability"), CapabilityCategory::UiInteraction);
    }

    // ==== Phase 12.3F planner regression: the real, fully-registered vocabulary must actually
    // respect the categories `intent::fast_path` (and the intent LLM) hand the planner — otherwise
    // "Search Google for X" fast-pathing to `categories: [Browser]` would be pointless if the
    // filtered vocabulary the planner LLM actually sees didn't contain `search_in_browser`. ====

    fn real_registry() -> CapabilityRegistry {
        let mut skill_registry = SkillRegistry::new();
        crate::skills::primitive::register_all(&mut skill_registry);
        crate::skills::composite::register_all(&mut skill_registry);
        let mut capabilities = CapabilityRegistry::new();
        register_all(&mut capabilities, &skill_registry);
        capabilities
    }

    fn capability_names(described: &serde_json::Value) -> Vec<String> {
        described["capabilities"]
            .as_array()
            .expect("describe_for_planner_filtered always returns a `capabilities` array")
            .iter()
            .map(|c| c["name"].as_str().expect("every descriptor has a name").to_string())
            .collect()
    }

    #[test]
    fn browser_category_filter_on_the_real_registry_includes_search_in_browser_and_excludes_launch_app() {
        let capabilities = real_registry();
        let names = capability_names(&capabilities.describe_for_planner_filtered(&[CapabilityCategory::Browser]));
        assert!(names.iter().any(|n| n == "search_in_browser"), "expected search_in_browser, got {names:?}");
        assert!(!names.iter().any(|n| n == "launch_app"), "launch_app should not appear under a Browser-only filter, got {names:?}");
    }

    #[test]
    fn application_category_filter_on_the_real_registry_includes_launch_app_and_excludes_search_in_browser() {
        let capabilities = real_registry();
        let names = capability_names(&capabilities.describe_for_planner_filtered(&[CapabilityCategory::Application]));
        assert!(names.iter().any(|n| n == "launch_app"), "expected launch_app, got {names:?}");
        assert!(!names.iter().any(|n| n == "search_in_browser"), "search_in_browser should not appear under an Application-only filter, got {names:?}");
    }

    #[test]
    fn ui_interaction_category_filter_on_the_real_registry_includes_click_press_and_type() {
        let capabilities = real_registry();
        let names = capability_names(&capabilities.describe_for_planner_filtered(&[CapabilityCategory::UiInteraction]));
        for expected in ["click_element", "press_key", "type_text"] {
            assert!(names.iter().any(|n| n == expected), "expected {expected}, got {names:?}");
        }
    }
}
