//! Composite skills: a `CompositeSkill` is itself a `Skill` whose `execute` runs an ordered list
//! of sub-skills through the engine — the mechanism by which "higher-level features emerge from
//! composing simple skills rather than implementing specialized one-off automation" (the Phase 10
//! brief's guiding principle). See `docs/skill-engine.md` §6.2.

mod click_and_type;
mod move_and_reveal;
mod open_app_and_click;
mod search_in_browser;
mod type_into_field;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::metadata::SkillMetadata;
use super::registry::SkillRegistry;
use super::result::{OutcomeStatus, SkillError, SkillInput, SkillOutcome, VerificationResult};
use super::{Skill, SkillContext};

/// One step in a composite: a sub-skill plus a function reshaping the composite's own combined
/// input into that sub-skill's expected input shape. `wait_for_settle_before` lets a composite
/// give the UI a moment to catch up between steps (e.g. after launching an app) without every
/// composite needing to hand-roll the same wait.
pub struct CompositeStep {
    pub skill: Arc<dyn Skill>,
    pub input_mapper: fn(&serde_json::Value) -> serde_json::Value,
    pub wait_for_settle_before: bool,
}

#[derive(Serialize, Deserialize)]
struct RecordedStep {
    skill: String,
    input: serde_json::Value,
    outcome: SkillOutcome,
}

#[derive(Serialize, Deserialize)]
struct CompositeRecord {
    steps: Vec<RecordedStep>,
}

/// A `Skill` built from an ordered list of other skills. Its `risk` is the max risk of its steps
/// (computed once, at construction); its `verify` is the conjunction of every sub-step's own
/// `verify` — no more confident than its least-confident step.
pub struct CompositeSkill {
    metadata: SkillMetadata,
    steps: Vec<CompositeStep>,
}

impl CompositeSkill {
    pub fn new(mut metadata: SkillMetadata, steps: Vec<CompositeStep>) -> Self {
        metadata.risk = steps.iter().map(|s| s.skill.metadata().risk).fold(metadata.risk, |acc, r| acc.max(r));
        Self { metadata, steps }
    }
}

#[async_trait]
impl Skill for CompositeSkill {
    fn metadata(&self) -> &SkillMetadata {
        &self.metadata
    }

    fn permission_scope(&self, input: &SkillInput) -> String {
        // A composite's own permission category is checked by the engine before `validate` runs
        // at all (same as any other skill); each sub-step's *own* category/scope is re-checked
        // independently the moment that sub-step actually runs, inside `execute` below — never
        // trusted from this single top-level scope string.
        self.steps.first().map(|s| s.skill.permission_scope(input)).unwrap_or_else(|| "global".to_string())
    }

    async fn validate(&self, input: &SkillInput, ctx: &SkillContext) -> Result<(), SkillError> {
        // Validate every step up front against the current world — a composite must not start
        // executing step 1 only to discover step 2's precondition already fails.
        for step in &self.steps {
            let step_input = SkillInput((step.input_mapper)(&input.0));
            step.skill.validate(&step_input, ctx).await?;
        }
        Ok(())
    }

    async fn execute(&self, input: &SkillInput, ctx: &SkillContext) -> Result<SkillOutcome, SkillError> {
        let mut recorded = Vec::with_capacity(self.steps.len());
        let mut summaries = Vec::with_capacity(self.steps.len());

        for step in &self.steps {
            if ctx.is_cancelled() {
                return Err(SkillError::Cancelled);
            }
            if step.wait_for_settle_before {
                // Best-effort — a composite step's own `validate`/`execute` still runs even if
                // the shared capture chain isn't active to wait on.
                let _ = ctx.world.wait_for_settle().await;
            }

            let step_input = SkillInput((step.input_mapper)(&input.0));
            // Re-validated immediately before this step's own execution, not just once at the
            // top of this method — the same "never trust an earlier check" discipline every
            // skill's own `validate` already follows.
            step.skill.validate(&step_input, ctx).await?;
            let outcome = step.skill.execute(&step_input, ctx).await?;

            summaries.push(outcome.human_summary.clone());
            recorded.push(RecordedStep { skill: step.skill.metadata().name.to_string(), input: step_input.0, outcome });
        }

        // Propagate the last sub-step's resolved-target currency (if any) up to the composite's
        // own outcome — e.g. `click_and_type`/`search_in_browser` both start with `click_element`,
        // so this is what lets `TargetDisappearedDetector` (11.5G) apply to those composites too,
        // not just to `click_element` run standalone.
        let resolved_target_currency = recorded.iter().rev().find_map(|s| s.outcome.resolved_target_currency);
        let data = serde_json::to_value(CompositeRecord { steps: recorded }).unwrap_or(serde_json::Value::Null);
        Ok(SkillOutcome { status: OutcomeStatus::Success, human_summary: summaries.join(" → "), data, effects: Vec::new(), resolved_target_currency })
    }

    async fn verify(&self, _input: &SkillInput, outcome: &SkillOutcome, ctx: &SkillContext) -> VerificationResult {
        let Ok(record) = serde_json::from_value::<CompositeRecord>(outcome.data.clone()) else {
            return VerificationResult::Unverified { reason: "could not decode composite step record".into() };
        };
        let by_name: HashMap<&str, &Arc<dyn Skill>> = self.steps.iter().map(|s| (s.skill.metadata().name, &s.skill)).collect();

        let mut weakest = VerificationResult::Verified;
        for step in &record.steps {
            let Some(skill) = by_name.get(step.skill.as_str()) else {
                return VerificationResult::Unverified { reason: format!("no sub-skill registered for recorded step \"{}\"", step.skill) };
            };
            let result = skill.verify(&SkillInput(step.input.clone()), &step.outcome, ctx).await;
            weakest = match (&weakest, &result) {
                (_, VerificationResult::Failed { .. }) => result,
                (VerificationResult::Failed { .. }, _) => weakest,
                (_, VerificationResult::Unverified { .. }) => result,
                _ => weakest,
            };
        }
        weakest
    }
}

/// Registers every composite skill. Called once at startup from `lib.rs`, after primitives are
/// registered (composites construct their own internal sub-skill instances — stateless structs,
/// cheap to build a second time — rather than depending on registry construction order).
pub fn register_all(registry: &mut SkillRegistry) {
    registry.register(Arc::new(open_app_and_click::build()));
    registry.register(Arc::new(click_and_type::build()));
    registry.register(Arc::new(search_in_browser::build()));
    registry.register(Arc::new(move_and_reveal::build()));
    // Bespoke `Skill` impl, not built from `CompositeStep`s — see its own module docs for why.
    registry.register(Arc::new(type_into_field::TypeIntoFieldSkill::default()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::metadata::{PermissionSpec, PlatformSupport, RiskLevel};
    use crate::skills::result::{SkillOutcome, VerificationResult};

    struct FixedRiskSkill {
        metadata: SkillMetadata,
    }

    #[async_trait]
    impl Skill for FixedRiskSkill {
        fn metadata(&self) -> &SkillMetadata {
            &self.metadata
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

    fn fixed_risk(name: &'static str, risk: RiskLevel) -> Arc<dyn Skill> {
        Arc::new(FixedRiskSkill {
            metadata: SkillMetadata {
                name,
                description: "test",
                category: "test",
                risk,
                permission: PermissionSpec { category: "test" },
                input_schema: serde_json::json!({}),
                reversible: true,
                platforms: PlatformSupport::ALL,
                requires_frontmost_app: false,
            },
        })
    }

    fn base_metadata() -> SkillMetadata {
        SkillMetadata {
            name: "composite_under_test",
            description: "test",
            category: "composite",
            risk: RiskLevel::ReadOnly,
            permission: PermissionSpec { category: "test" },
            input_schema: serde_json::json!({}),
            reversible: true,
            platforms: PlatformSupport::ALL,
            requires_frontmost_app: false,
        }
    }

    fn no_map(_v: &serde_json::Value) -> serde_json::Value {
        serde_json::Value::Null
    }

    #[test]
    fn risk_is_the_max_of_its_steps() {
        let steps = vec![
            CompositeStep { skill: fixed_risk("a", RiskLevel::ReadOnly), input_mapper: no_map, wait_for_settle_before: false },
            CompositeStep { skill: fixed_risk("b", RiskLevel::Destructive), input_mapper: no_map, wait_for_settle_before: false },
            CompositeStep { skill: fixed_risk("c", RiskLevel::Reversible), input_mapper: no_map, wait_for_settle_before: false },
        ];
        let composite = CompositeSkill::new(base_metadata(), steps);
        assert_eq!(composite.metadata().risk, RiskLevel::Destructive);
    }

    #[test]
    fn risk_defaults_to_base_metadata_when_all_steps_are_lower() {
        let mut base = base_metadata();
        base.risk = RiskLevel::Destructive;
        let steps = vec![CompositeStep { skill: fixed_risk("a", RiskLevel::ReadOnly), input_mapper: no_map, wait_for_settle_before: false }];
        let composite = CompositeSkill::new(base, steps);
        assert_eq!(composite.metadata().risk, RiskLevel::Destructive);
    }
}
