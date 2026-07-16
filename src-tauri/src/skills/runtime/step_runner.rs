//! `LiveStepRunner` — the real `StepRunner`, and `TauriEventSink` — the real `EventSink`. Together
//! these are the exact logic `SkillEngine::try_step`/`emit_step` ran inline before this extraction.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tauri::{AppHandle, Emitter};

use crate::skills::context::SkillContext;
use crate::skills::engine::{SkillProgressPayload, SkillStepPayload};
use crate::skills::recovery::RecoveryStrategy;
use crate::skills::registry::SkillRegistry;
use crate::skills::result::{SkillError, SkillInput, SkillOutcome, VerificationResult};

use super::failure::{Checkpoint, DetectionCtx, FailureDetectorSet};
use super::ports::{EventSink, StepRunner};

/// Runs one named skill's full `permission-gate → validate → execute → verify` pipeline against a
/// real, per-run `SkillContext` — the same logic `SkillEngine::try_step` ran inline before the 11B
/// extraction, now bracketed by the `FailureDetectorSet` checkpoints (11C, `docs/skill-runtime-
/// reliability.md` §4). `previously_granted` tracks which `(category, scope)` pairs this *same* run
/// has already observed granted — the signal that lets `PermissionRevokedDetector` distinguish
/// "revoked mid-run" from the ordinary "never granted" `PermissionDenied` path.
pub struct LiveStepRunner {
    registry: Arc<SkillRegistry>,
    ctx: SkillContext,
    detectors: FailureDetectorSet,
    previously_granted: Mutex<HashSet<(String, String)>>,
}

impl LiveStepRunner {
    pub fn new(registry: Arc<SkillRegistry>, ctx: SkillContext) -> Self {
        Self { registry, ctx, detectors: FailureDetectorSet::live_set(), previously_granted: Mutex::new(HashSet::new()) }
    }

    #[cfg(test)]
    pub fn with_detectors(registry: Arc<SkillRegistry>, ctx: SkillContext, detectors: FailureDetectorSet) -> Self {
        Self { registry, ctx, detectors, previously_granted: Mutex::new(HashSet::new()) }
    }
}

#[async_trait]
impl StepRunner for LiveStepRunner {
    fn exists(&self, skill_name: &str) -> bool {
        self.registry.get(skill_name).is_some()
    }

    fn recovery_for(&self, skill_name: &str) -> Option<Arc<dyn RecoveryStrategy>> {
        self.registry.get(skill_name).and_then(|s| s.recovery())
    }

    async fn run(&self, skill_name: &str, input: &SkillInput) -> Result<(SkillOutcome, VerificationResult), SkillError> {
        let skill = self.registry.get(skill_name).ok_or_else(|| SkillError::Unknown(skill_name.to_string()))?.clone();

        if self.ctx.is_cancelled() {
            return Err(SkillError::Cancelled);
        }

        // Permission gate — re-checked here, never trusted from planning time (unchanged Phase 10
        // discipline).
        let scope = skill.permission_scope(input);
        let category = skill.metadata().permission.category.to_string();
        let granted = {
            let db_state = self.ctx.db_state();
            let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
            crate::commands::permissions::is_granted(&conn, &category, &scope).map_err(SkillError::ExecutionFailed)?
        };

        let previously_granted = {
            let mut seen = self.previously_granted.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
            let was_seen = seen.contains(&(category.clone(), scope.clone()));
            if granted {
                seen.insert((category.clone(), scope.clone()));
            }
            was_seen
        };

        // `app_present` is only actually computed (an AX read, via `WorldModel::ax_present` — cheap,
        // vision-free) when this skill's own metadata says it needs one; for a skill like
        // `launch_app` (`requires_frontmost_app: false`) there is no point paying that cost for a
        // signal `AppPresenceDetector` will ignore anyway (11.5G, `docs/world-model.md` §8).
        let requires_frontmost_app = skill.metadata().requires_frontmost_app;
        let app_present = if requires_frontmost_app { self.ctx.world.ax_present().await } else { false };

        let pre_ctx = DetectionCtx {
            skill_name: skill_name.to_string(),
            app_present,
            requires_frontmost_app,
            permission_category: category,
            permission_scope: scope,
            permission_granted: granted,
            previously_granted,
            ..Default::default()
        };
        if let Some(detected) = self.detectors.check(Checkpoint::PreExecute, &pre_ctx) {
            return Err(detected);
        }
        if !granted {
            return Err(SkillError::PermissionDenied(format!("{}/{}", pre_ctx.permission_category, pre_ctx.permission_scope)));
        }

        skill.validate(input, &self.ctx).await?;

        if self.ctx.is_cancelled() {
            return Err(SkillError::Cancelled);
        }
        let outcome = skill.execute(input, &self.ctx).await?;

        let verification = skill.verify(input, &outcome, &self.ctx).await;

        // Real for any skill that resolved a target (`SkillOutcome.resolved_target_currency`,
        // 11.5G) — `None` (a harmless no-op for `TargetDisappearedDetector`) for every other skill,
        // exactly as before this milestone.
        let target_present = outcome.resolved_target_currency.map(|currency| self.ctx.world.is_current_currency(currency));
        let post_ctx = DetectionCtx {
            skill_name: skill_name.to_string(),
            target_present,
            outcome_summary: Some(outcome.human_summary.clone()),
            ..Default::default()
        };
        if let Some(detected) = self.detectors.check(Checkpoint::PostExecute, &post_ctx) {
            return Err(detected);
        }

        {
            let db_state = self.ctx.db_state();
            let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
            let _ = crate::commands::activity::record(&conn, "skill", &outcome.human_summary);
        }

        Ok((outcome, verification))
    }
}

/// The real `EventSink` — emits the exact `skill:step` Tauri event `SkillEngine::emit_step` used to
/// build directly.
pub struct TauriEventSink {
    app: AppHandle,
}

impl TauriEventSink {
    pub fn new(app: AppHandle) -> Self {
        Self { app }
    }
}

impl EventSink for TauriEventSink {
    fn emit_step(&self, payload: SkillStepPayload) {
        let _ = self.app.emit("skill:step", payload);
    }

    fn emit_progress(&self, payload: SkillProgressPayload) {
        let _ = self.app.emit("skill:progress", payload);
    }
}
