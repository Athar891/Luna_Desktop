//! `SkillRegistry` — discovery and lookup for concrete skills. This is *not* what the planner
//! sees (that's `CapabilityRegistry::describe_for_planner`); it is an implementation detail one
//! layer beneath the Capability Layer. See `docs/skill-engine.md` §6.1.

use std::collections::HashMap;
use std::sync::Arc;

use super::metadata::SkillMetadata;
use super::Skill;

/// Skills are registered at startup inside `.setup()`, alongside every other piece of managed
/// state — no dynamic loading, no codegen, no plugin discovery, matching the codebase's existing
/// all-manual, compile-time `generate_handler!` convention.
#[derive(Default)]
pub struct SkillRegistry {
    skills: HashMap<String, Arc<dyn Skill>>,
}

impl SkillRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, skill: Arc<dyn Skill>) {
        self.skills.insert(skill.metadata().name.to_string(), skill);
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Skill>> {
        self.skills.get(name)
    }

    /// Discovery — used by UI, debugging, and docs generation.
    pub fn list(&self) -> Vec<SkillMetadata> {
        self.skills.values().map(|s| s.metadata().clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::context::SkillContext;
    use crate::skills::metadata::{PermissionSpec, PlatformSupport, RiskLevel};
    use crate::skills::result::{SkillError, SkillInput, SkillOutcome, VerificationResult};
    use crate::skills::Skill;
    use async_trait::async_trait;

    struct NoopSkill(SkillMetadata);

    #[async_trait]
    impl Skill for NoopSkill {
        fn metadata(&self) -> &SkillMetadata {
            &self.0
        }
        async fn validate(&self, _input: &SkillInput, _ctx: &SkillContext) -> Result<(), SkillError> {
            Ok(())
        }
        async fn execute(&self, _input: &SkillInput, _ctx: &SkillContext) -> Result<SkillOutcome, SkillError> {
            Ok(SkillOutcome::success("noop"))
        }
        async fn verify(&self, _input: &SkillInput, _outcome: &SkillOutcome, _ctx: &SkillContext) -> VerificationResult {
            VerificationResult::Verified
        }
    }

    fn meta(name: &'static str) -> SkillMetadata {
        SkillMetadata {
            name,
            description: "test skill",
            category: "test",
            risk: RiskLevel::ReadOnly,
            permission: PermissionSpec { category: "test" },
            input_schema: serde_json::json!({}),
            reversible: true,
            platforms: PlatformSupport::ALL,
            requires_frontmost_app: false,
        }
    }

    #[test]
    fn register_and_get_round_trips() {
        let mut registry = SkillRegistry::new();
        registry.register(Arc::new(NoopSkill(meta("noop"))));
        assert!(registry.get("noop").is_some());
        assert!(registry.get("does_not_exist").is_none());
    }

    #[test]
    fn list_reflects_every_registered_skill() {
        let mut registry = SkillRegistry::new();
        registry.register(Arc::new(NoopSkill(meta("a"))));
        registry.register(Arc::new(NoopSkill(meta("b"))));
        let names: Vec<&str> = registry.list().iter().map(|m| m.name).collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"a"));
        assert!(names.contains(&"b"));
    }

    #[test]
    fn registering_same_name_twice_replaces_the_first() {
        let mut registry = SkillRegistry::new();
        registry.register(Arc::new(NoopSkill(meta("dup"))));
        registry.register(Arc::new(NoopSkill(meta("dup"))));
        assert_eq!(registry.list().len(), 1);
    }
}
