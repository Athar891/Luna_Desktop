//! `type_into_field` — resolves a field by description, clicks it, types text into it, then
//! verifies by re-reading the live AX tree and checking whether any element's value now contains
//! the typed text. Unlike `click_and_type` (whose verification is only as strong as its parts'
//! own `verify`s — and `type_text`'s is `Unverified` by design), this skill genuinely confirms the
//! typed text landed, which is why it's a bespoke `Skill` impl rather than a `CompositeSkill` —
//! the stronger verification needs custom logic the generic conjunction can't express.

use async_trait::async_trait;
use serde::Deserialize;
use uuid::Uuid;

use crate::coordinate_mapping::AxGlobalRect;
use crate::input::{DisplayPoint, MouseButton};
use crate::overlay::HighlightRequest;
use crate::skills::metadata::{PermissionSpec, PlatformSupport, RiskLevel};
use crate::skills::{SkillContext, SkillError, SkillInput, SkillMetadata, SkillOutcome, VerificationResult};
use crate::target_resolver::TargetIntent;

pub struct TypeIntoFieldSkill {
    metadata: SkillMetadata,
}

impl Default for TypeIntoFieldSkill {
    fn default() -> Self {
        Self {
            metadata: SkillMetadata {
                name: "type_into_field",
                description: "Clicks the field matching `description`, types `text` into it, then verifies the field's value actually contains it.",
                category: "ui_actuation",
                risk: RiskLevel::Destructive,
                permission: PermissionSpec { category: "computer_control" },
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "description": { "type": "string" }, "text": { "type": "string" } },
                    "required": ["description", "text"]
                }),
                reversible: false,
                platforms: PlatformSupport::MACOS_ONLY,
                requires_frontmost_app: true,
            },
        }
    }
}

#[derive(Deserialize)]
struct TypeIntoFieldInput {
    description: String,
    text: String,
}

#[async_trait]
impl crate::skills::Skill for TypeIntoFieldSkill {
    fn metadata(&self) -> &SkillMetadata {
        &self.metadata
    }

    fn permission_scope(&self, _input: &SkillInput) -> String {
        "screen".to_string()
    }

    async fn validate(&self, input: &SkillInput, _ctx: &SkillContext) -> Result<(), SkillError> {
        let parsed: TypeIntoFieldInput =
            serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(format!("invalid type_into_field input: {e}")))?;
        TargetIntent::new(parsed.description).map_err(|e| SkillError::ValidationFailed(e.to_string()))?;
        Ok(())
    }

    async fn execute(&self, input: &SkillInput, ctx: &SkillContext) -> Result<SkillOutcome, SkillError> {
        let parsed: TypeIntoFieldInput = serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(e.to_string()))?;
        let intent = TargetIntent::new(parsed.description.clone()).map_err(|e| SkillError::ValidationFailed(e.to_string()))?;

        let snapshot = ctx.world.resolve(&intent).await?;
        let target = snapshot.resolved.clone().expect("WorldModel::resolve guarantees .resolved is Some on success");

        // Highlight — best-effort, same convention as `click_element`.
        if let Ok(rect) = AxGlobalRect::new(target.bounds.x, target.bounds.y, target.bounds.width, target.bounds.height) {
            if let Ok(geometry) = ctx.coordinate_mapper.map_target(rect) {
                let request = HighlightRequest {
                    session_id: format!("skill-type-into-field-{}", Uuid::new_v4()),
                    observation_request_id: 0,
                    source_generation: ctx.world.current_source_generation(),
                    stable_state_id: target.stable_state_id,
                    geometry,
                };
                let _ = ctx.overlay.show(request).await;
            }
        }

        // Re-check currency immediately before acting — same gate `click_element` already applies
        // at this exact point; before 11.5I this skill had no such check at all, so it could click
        // and type into bounds that had gone stale during the overlay-highlight presentation
        // above. `docs/world-model.md` §10.
        ctx.world.assert_current(&snapshot)?;

        let point = DisplayPoint { x: target.bounds.x + target.bounds.width / 2.0, y: target.bounds.y + target.bounds.height / 2.0 };
        ctx.input.click(point, MouseButton::Left).map_err(SkillError::from)?;
        ctx.input.type_text(&parsed.text).map_err(SkillError::from)?;

        let mut outcome = SkillOutcome::success(format!("Typed into \"{}\"", target.text));
        // Lets `LiveStepRunner` populate `DetectionCtx.target_present` generically at
        // `PostExecute` (11.5G) — see `click_element`'s identical wiring.
        outcome.resolved_target_currency = Some(snapshot.currency);
        Ok(outcome)
    }

    async fn verify(&self, input: &SkillInput, _outcome: &SkillOutcome, ctx: &SkillContext) -> VerificationResult {
        let Ok(parsed) = serde_json::from_value::<TypeIntoFieldInput>(input.0.clone()) else {
            return VerificationResult::Unverified { reason: "could not re-parse input for verification".into() };
        };
        match ctx.world.snapshot().await {
            // Scans every current node rather than re-resolving `description` — the field's own
            // displayed value just changed, so re-resolving the same description could now rank
            // differently. Checking "does any current AX value contain the typed text" is the
            // more robust signal.
            Ok(snapshot) => {
                if snapshot.ax_nodes.iter().any(|n| n.value.contains(&parsed.text)) {
                    VerificationResult::Verified
                } else {
                    VerificationResult::Unverified { reason: "no AX element's value contains the typed text".into() }
                }
            }
            Err(_) => VerificationResult::Unverified { reason: "could not re-read the AX tree for verification".into() },
        }
    }
}
