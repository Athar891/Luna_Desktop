//! The Capability Layer — semantic indirection between the planner and the engine. See
//! `docs/skill-engine.md` §5.
//!
//! The planner reasons over *capabilities* (stable, semantic contracts) and never over skill
//! implementations directly. A capability resolves, at execution time, into one or more concrete
//! `SkillStep`s — so a skill can be swapped, a capability can pick a platform-specific or
//! fallback skill, and the planner's contract never changes shape as the skill library grows.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;

use super::result::{SkillError, SkillInput};
use crate::world::WorldModel;

/// One concrete unit of engine work — what a `Capability::resolve` call produces and what
/// `SkillEngine` actually executes. Never seen by the planner.
#[derive(Debug, Clone)]
pub struct SkillStep {
    pub skill: String,
    pub input: SkillInput,
}

impl SkillStep {
    pub fn new(skill: impl Into<String>, input: serde_json::Value) -> Self {
        Self { skill: skill.into(), input: SkillInput(input) }
    }
}

/// One planner-emitted instruction — a capability name plus schema-validated semantic
/// parameters. This is the *only* shape the planner ever produces (`docs/skill-engine.md` §10).
#[derive(Debug, Clone, serde::Deserialize, Serialize)]
pub struct CapabilityInvocation {
    pub capability: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// Static description of one capability — what the planner is actually shown. Deliberately
/// carries no reference to any skill name; that mapping lives only inside `Capability::resolve`.
#[derive(Debug, Clone, Serialize)]
pub struct CapabilityDescriptor {
    pub name: &'static str,
    pub description: &'static str,
    pub params_schema: serde_json::Value,
}

/// Minimal JSON Schema validation for the exact subset every `params_schema` in this codebase
/// actually uses (verified by direct inspection of all of them, 12D,
/// `docs/intelligent-planner.md` §6): a top-level `"type": "object"` schema, per-field `type`
/// (`string`/`number`/`integer`/`boolean`/`object`/`array`/`null`), per-field `enum`, and
/// `required`. Deliberately **not** a general JSON Schema validator (no nested schemas, no
/// `oneOf`/`minLength`/pattern/etc.) — pulling in a full JSON Schema crate for features nothing in
/// this codebase's `params_schema`s use would be speculative. `Ok(())` for a schema this can't
/// meaningfully interpret (e.g. `{}` or a non-object `type`), matching every existing capability's
/// actual behavior *before* 12D closed this gap: never rejecting on a shape this function doesn't
/// understand, only on ones it does.
pub fn validate_against_schema(params: &serde_json::Value, schema: &serde_json::Value) -> Result<(), String> {
    let Some(schema_obj) = schema.as_object() else {
        return Ok(());
    };
    if schema_obj.get("type").and_then(|t| t.as_str()) != Some("object") {
        return Ok(());
    }
    let Some(params_obj) = params.as_object() else {
        return Err("params must be a JSON object".into());
    };
    if let Some(required) = schema_obj.get("required").and_then(|r| r.as_array()) {
        for field in required {
            if let Some(name) = field.as_str() {
                if !params_obj.contains_key(name) {
                    return Err(format!("missing required field \"{name}\""));
                }
            }
        }
    }
    if let Some(properties) = schema_obj.get("properties").and_then(|p| p.as_object()) {
        for (name, value) in params_obj {
            let Some(field_schema) = properties.get(name) else {
                continue; // unknown fields are tolerated, not rejected
            };
            if let Some(expected_type) = field_schema.get("type").and_then(|t| t.as_str()) {
                if !json_value_matches_type(value, expected_type) {
                    return Err(format!("field \"{name}\" should be of type {expected_type}"));
                }
            }
            if let Some(allowed) = field_schema.get("enum").and_then(|e| e.as_array()) {
                if !allowed.contains(value) {
                    return Err(format!("field \"{name}\" is not one of the schema's allowed values"));
                }
            }
        }
    }
    Ok(())
}

fn json_value_matches_type(value: &serde_json::Value, expected_type: &str) -> bool {
    match expected_type {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "null" => value.is_null(),
        _ => true, // an unrecognized type keyword is never grounds to reject
    }
}

#[async_trait]
pub trait Capability: Send + Sync {
    fn descriptor(&self) -> &CapabilityDescriptor;

    /// Resolve one invocation into concrete skill steps. May consult live observation to choose
    /// a platform-specific or fallback skill, or expand into a short deterministic sequence.
    async fn resolve(&self, params: &serde_json::Value, world: &WorldModel) -> Result<Vec<SkillStep>, SkillError>;
}

/// The closed vocabulary the planner is shown. Skills are an implementation detail one layer
/// beneath this registry — the planner never sees `SkillRegistry` at all.
#[derive(Default)]
pub struct CapabilityRegistry {
    capabilities: HashMap<String, Arc<dyn Capability>>,
}

impl CapabilityRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, capability: Arc<dyn Capability>) {
        self.capabilities.insert(capability.descriptor().name.to_string(), capability);
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Capability>> {
        self.capabilities.get(name)
    }

    /// The CLOSED VOCABULARY offered to the local Ollama planner (10E) — capability descriptors
    /// only, never skill names or implementation details. This contract stays stable as the
    /// skill library grows from a handful of skills to hundreds.
    pub fn describe_for_planner(&self) -> serde_json::Value {
        let descriptors: Vec<&CapabilityDescriptor> = self.capabilities.values().map(|c| c.descriptor()).collect();
        serde_json::json!({ "capabilities": descriptors })
    }

    pub async fn resolve(&self, invocation: &CapabilityInvocation, world: &WorldModel) -> Result<Vec<SkillStep>, SkillError> {
        let capability =
            self.get(&invocation.capability).ok_or_else(|| SkillError::Unknown(format!("unknown capability: {}", invocation.capability)))?;
        capability.resolve(&invocation.params, world).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedCapability {
        descriptor: CapabilityDescriptor,
        skill: &'static str,
    }

    #[async_trait]
    impl Capability for FixedCapability {
        fn descriptor(&self) -> &CapabilityDescriptor {
            &self.descriptor
        }
        async fn resolve(&self, params: &serde_json::Value, _world: &WorldModel) -> Result<Vec<SkillStep>, SkillError> {
            Ok(vec![SkillStep::new(self.skill, params.clone())])
        }
    }

    fn descriptor(name: &'static str) -> CapabilityDescriptor {
        CapabilityDescriptor { name, description: "test capability", params_schema: serde_json::json!({}) }
    }

    #[test]
    fn register_and_get_round_trips() {
        let mut registry = CapabilityRegistry::new();
        registry.register(Arc::new(FixedCapability { descriptor: descriptor("activate_ui_element"), skill: "click_element" }));
        assert!(registry.get("activate_ui_element").is_some());
        assert!(registry.get("does_not_exist").is_none());
    }

    #[test]
    fn describe_for_planner_never_leaks_skill_names() {
        let mut registry = CapabilityRegistry::new();
        registry.register(Arc::new(FixedCapability { descriptor: descriptor("activate_ui_element"), skill: "click_element" }));
        let described = registry.describe_for_planner();
        let rendered = described.to_string();
        assert!(rendered.contains("activate_ui_element"));
        // The closed vocabulary must never mention the concrete skill a capability resolves to —
        // that mapping is an implementation detail one layer beneath the planner's view.
        assert!(!rendered.contains("click_element"));
    }

    // ==== validate_against_schema (12D) ====

    fn click_element_schema() -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": { "description": { "type": "string" } },
            "required": ["description"]
        })
    }

    fn press_key_schema() -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "key": { "type": "string", "enum": ["return", "tab", "escape"] },
                "shift": { "type": "boolean" }
            },
            "required": ["key"]
        })
    }

    #[test]
    fn validate_against_schema_accepts_matching_params() {
        assert!(validate_against_schema(&serde_json::json!({"description": "Save"}), &click_element_schema()).is_ok());
    }

    #[test]
    fn validate_against_schema_rejects_a_missing_required_field() {
        assert!(validate_against_schema(&serde_json::json!({}), &click_element_schema()).is_err());
    }

    #[test]
    fn validate_against_schema_rejects_a_wrong_field_type() {
        assert!(validate_against_schema(&serde_json::json!({"description": 123}), &click_element_schema()).is_err());
    }

    #[test]
    fn validate_against_schema_rejects_a_value_outside_the_declared_enum() {
        assert!(validate_against_schema(&serde_json::json!({"key": "not-a-real-key"}), &press_key_schema()).is_err());
    }

    #[test]
    fn validate_against_schema_accepts_a_value_inside_the_declared_enum() {
        assert!(validate_against_schema(&serde_json::json!({"key": "return"}), &press_key_schema()).is_ok());
    }

    #[test]
    fn validate_against_schema_tolerates_unknown_fields() {
        assert!(validate_against_schema(&serde_json::json!({"description": "Save", "extra": "ignored"}), &click_element_schema()).is_ok());
    }

    #[test]
    fn validate_against_schema_tolerates_missing_optional_fields() {
        assert!(validate_against_schema(&serde_json::json!({"key": "return"}), &press_key_schema()).is_ok());
    }

    #[test]
    fn validate_against_schema_accepts_anything_against_an_empty_schema() {
        assert!(validate_against_schema(&serde_json::json!({"anything": "goes"}), &serde_json::json!({})).is_ok());
    }

    #[test]
    fn validate_against_schema_rejects_non_object_params_when_schema_requires_an_object() {
        assert!(validate_against_schema(&serde_json::json!("not an object"), &click_element_schema()).is_err());
    }
}
