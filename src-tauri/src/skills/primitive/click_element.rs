//! `click_element` — resolves a natural-language description to a real AX element, highlights it,
//! then clicks its center. The one primitive that exercises the full perception→action chain:
//! `WorldModel::resolve` → `CoordinateMapper::map_target` (for the highlight only — **not** the
//! click point, see `input::DisplayPoint`'s doc comment for why those are different coordinate
//! spaces) → `OverlayManager::show` → `InputSynthesizer::click`.
//!
//! Ambiguous/low-confidence resolution surfaces as `SkillError::TargetAmbiguous`/`TargetNotFound`
//! — the engine's default recovery policy turns those into `RecoveryAction::AskUser` rather than
//! a silent wrong click (`docs/skill-engine.md` §8).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::coordinate_mapping::AxGlobalRect;
use crate::input::{DisplayPoint, MouseButton};
use crate::overlay::HighlightRequest;
use crate::skills::metadata::{PermissionSpec, PlatformSupport, RiskLevel};
use crate::skills::{SkillContext, SkillError, SkillInput, SkillMetadata, SkillOutcome, VerificationResult};
use crate::target_resolver::TargetIntent;

pub struct ClickElementSkill {
    metadata: SkillMetadata,
}

impl Default for ClickElementSkill {
    fn default() -> Self {
        Self {
            metadata: SkillMetadata {
                name: "click_element",
                description: "Clicks the on-screen element whose literal visible label matches `description`.",
                category: "ui_actuation",
                risk: RiskLevel::Destructive,
                permission: PermissionSpec { category: "computer_control" },
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "description": { "type": "string" } },
                    "required": ["description"]
                }),
                reversible: false,
                platforms: PlatformSupport::MACOS_ONLY,
                requires_frontmost_app: true,
            },
        }
    }
}

#[derive(Deserialize)]
struct ClickElementInput {
    description: String,
}

#[derive(Serialize)]
struct ClickElementData {
    role: String,
    text: String,
    confidence: f64,
    overlay_presented: bool,
}

#[async_trait]
impl crate::skills::Skill for ClickElementSkill {
    fn metadata(&self) -> &SkillMetadata {
        &self.metadata
    }

    fn permission_scope(&self, _input: &SkillInput) -> String {
        "screen".to_string()
    }

    async fn validate(&self, input: &SkillInput, _ctx: &SkillContext) -> Result<(), SkillError> {
        let parsed: ClickElementInput =
            serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(format!("invalid click_element input: {e}")))?;
        TargetIntent::new(parsed.description).map_err(|e| SkillError::ValidationFailed(e.to_string()))?;
        Ok(())
    }

    async fn execute(&self, input: &SkillInput, ctx: &SkillContext) -> Result<SkillOutcome, SkillError> {
        let parsed: ClickElementInput = serde_json::from_value(input.0.clone()).map_err(|e| SkillError::ValidationFailed(e.to_string()))?;
        let intent = TargetIntent::new(parsed.description.clone()).map_err(|e| SkillError::ValidationFailed(e.to_string()))?;

        // `resolve()` itself is already a currency-bound `WorldSnapshot` — no separate
        // "settle at resolve time" call is needed, unlike the pre-World-Model version of this
        // skill (Phase 10F), whose `resolve()` had no currency concept of its own.
        let snapshot = ctx.world.resolve(&intent).await?;
        let target = snapshot.resolved.clone().expect("WorldModel::resolve guarantees .resolved is Some on success");

        // Overlay highlight — best-effort. A failure here means the user won't see a highlight
        // before the click, not that resolution itself failed; recorded in `data`, not fatal.
        let rect = AxGlobalRect::new(target.bounds.x, target.bounds.y, target.bounds.width, target.bounds.height);
        let overlay_presented = match rect {
            Ok(rect) => match ctx.coordinate_mapper.map_target(rect) {
                Ok(geometry) => {
                    let request = HighlightRequest {
                        session_id: format!("skill-click-{}", Uuid::new_v4()),
                        observation_request_id: 0,
                        source_generation: ctx.world.current_source_generation(),
                        stable_state_id: target.stable_state_id,
                        geometry,
                    };
                    ctx.overlay.show(request).await.is_ok()
                }
                Err(_) => false,
            },
            Err(_) => false,
        };

        // Re-check currency immediately before acting: if the screen visibly changed between
        // resolving the target and this moment, the resolved bounds may no longer point at the
        // right element — this is expected, transient currency loss (a modal appeared, the
        // window scrolled), never a hard failure. Surfacing it as `Superseded` routes through the
        // engine's default recovery policy (`RetryOnce`), which re-runs this whole step — a fresh
        // `resolve()` against the now-current screen — rather than clicking blind at a stale
        // location. `ctx.world.assert_current` (11.5I) is the one shared gate both this skill and
        // `type_into_field` call at their own right-before-act point, replacing what used to be a
        // hand-rolled `if !is_current(...)` check only this skill had.
        ctx.world.assert_current(&snapshot)?;

        let point = DisplayPoint { x: target.bounds.x + target.bounds.width / 2.0, y: target.bounds.y + target.bounds.height / 2.0 };
        ctx.input.click(point, MouseButton::Left).map_err(SkillError::from)?;

        let data = ClickElementData { role: target.role.clone(), text: target.text.clone(), confidence: target.confidence, overlay_presented };
        let human_summary = format!("Clicked \"{}\" ({}), confidence {:.2}", data.text, data.role, data.confidence);
        let mut outcome = SkillOutcome::success(human_summary);
        outcome.data = serde_json::to_value(&data).unwrap_or(serde_json::Value::Null);
        // The one pre-click currency both `LiveStepRunner`'s generic `DetectionCtx.target_present`
        // (11.5G) and this skill's own `verify()` below (11.5H) compare against — a first-class
        // `SkillOutcome` field rather than a second copy buried in `data`, so both consumers read
        // the same value.
        outcome.resolved_target_currency = Some(snapshot.currency);
        Ok(outcome)
    }

    async fn verify(&self, _input: &SkillInput, outcome: &SkillOutcome, ctx: &SkillContext) -> VerificationResult {
        let Some(before) = outcome.resolved_target_currency else {
            return VerificationResult::Unverified { reason: "no pre-click screen-settle snapshot was available".into() };
        };

        // `WorldSnapshot::changed_since_currency` — the shared "did the screen move" primitive
        // (`docs/world-model.md` §9) — replaces a hand-inlined `after.currency != before` here.
        match ctx.world.wait_for_settle().await {
            Ok(after) => {
                if after.changed_since_currency(before) {
                    VerificationResult::Verified
                } else {
                    VerificationResult::Unverified { reason: "screen did not visibly change after the click (may still have succeeded)".into() }
                }
            }
            Err(_) => VerificationResult::Unverified { reason: "could not read a post-click screen-settle snapshot".into() },
        }
    }
}

// The generation-first currency-drift comparison this skill relies on (`ctx.world.is_current`/
// `WorldSnapshot::changed_since`) is now centrally tested once in `world::snapshot::tests`
// (`is_current_false_when_live_state_has_drifted`, `changed_since_true_when_currency_differs`,
// etc.) rather than duplicated here per-skill — see `docs/world-model.md` §3.2/§6.1.
