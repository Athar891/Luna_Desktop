//! The Skill Engine — Luna's unified execution runtime for computer actions. Every computer
//! action is a `Skill`: one responsibility, a standard lifecycle (validate → permission-gate →
//! execute → verify → recover), permission-aware, self-verifying. See `docs/skill-engine.md` for
//! the full architecture this module implements.
//!
//! Package layout (established from day one, per `docs/skill-engine.md` §6.2):
//! - `primitive/` — skills with no sub-skill dependencies, touching exactly one system boundary.
//! - `composite/` — skills that compose other skills through the engine itself.
//!
//! Dependency direction: `skills` depends on `target_resolver`, `platform`, `coordinate_mapping`,
//! `overlay`, `live_share` (for the shared capture/screen-state chain, via `world::WorldModel`),
//! `world` (Phase 11.5 — the unified perception layer; see `docs/world-model.md`), `input`,
//! `permissions`, `activity`, `db`, and `ollama`. None of those may ever depend on `skills`.
//!
//! `dead_code`/`unused_imports` are allowed crate-wide, for the same reason `capture`,
//! `screen_state`, `vision`, and `target_resolver` all carry the same allow at their own
//! introduction: `SkillRegistry`/`CapabilityRegistry` start empty (10B) until Phase 10C/10D/10H
//! register real primitive/composite skills against this module's public surface — every item
//! here is exercised only by this module's own `#[cfg(test)]` tests until then.
#![allow(dead_code, unused_imports)]

pub mod capabilities;
pub mod capability;
pub mod composite;
pub mod context;
pub mod engine;
pub mod goal_verification;
pub mod intent;
pub mod metadata;
pub mod metrics;
pub mod planner;
pub mod primitive;
pub mod recovery;
pub mod registry;
pub mod result;
pub mod runtime;

use async_trait::async_trait;
use std::sync::Arc;

pub use capability::{Capability, CapabilityDescriptor, CapabilityInvocation, CapabilityRegistry, SkillStep};
pub use context::SkillContext;
pub use engine::{ResumeDecision, RunMode, SkillEngine};
pub use metadata::{PermissionSpec, PlatformSupport, RiskLevel, SkillMetadata};
pub use recovery::{Backoff, DefaultRecoveryStrategy, RecoveryDecision, RecoveryStrategy, StepContext};
pub use registry::SkillRegistry;
pub use result::{Effect, OutcomeStatus, SkillError, SkillInput, SkillOutcome, VerificationResult};

/// One reusable computer capability. Every skill performs exactly one responsibility, is
/// independently testable, verifies its own outcome, and reports a structured result — the
/// guiding principles from the Phase 10 brief, enforced here as trait obligations rather than
/// convention.
#[async_trait]
pub trait Skill: Send + Sync {
    fn metadata(&self) -> &SkillMetadata;

    /// Re-checked immediately before every execution attempt — never trusted from an earlier
    /// planning pass. Mirrors `workmode::validate::resolve_within_root`'s discipline: approval
    /// (Preview Mode) can arrive arbitrarily long after the plan was generated, so the guard must
    /// run again right before the side effect, not just once at plan time.
    async fn validate(&self, input: &SkillInput, ctx: &SkillContext) -> Result<(), SkillError>;

    async fn execute(&self, input: &SkillInput, ctx: &SkillContext) -> Result<SkillOutcome, SkillError>;

    /// The engine will not mark a step `verified` until this returns `VerificationResult::Verified`.
    async fn verify(&self, input: &SkillInput, outcome: &SkillOutcome, ctx: &SkillContext) -> VerificationResult;

    /// Default: no recovery strategy of its own — the engine falls back to
    /// `DefaultRecoveryStrategy` (see `recovery.rs`).
    fn recovery(&self) -> Option<Arc<dyn RecoveryStrategy>> {
        None
    }

    /// The `scope` half of the `(category, scope)` pair the engine gates this step on via
    /// `permissions::is_granted(conn, self.metadata().permission.category, &scope)` — the
    /// `category` half comes from `SkillMetadata::permission`. Defaults to a single global scope;
    /// skills whose risk is meaningfully per-target (e.g. per-app, per-folder) override this with
    /// a scope derived from `input`, matching `workmode`'s per-root scoping precedent.
    fn permission_scope(&self, _input: &SkillInput) -> String {
        "global".to_string()
    }
}
