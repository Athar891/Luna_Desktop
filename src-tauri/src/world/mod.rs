//! The World Model — Luna's unified, currency-tracked perception layer for the skill engine. See
//! `docs/world-model.md`.
//!
//! A session-less fork/generalization of `live_share::LiveShareOrchestrator`'s proven fusion
//! discipline (currency identity, checkpointed drift-checking, real vision) — built new rather
//! than reused as a black box, because every `LiveShareOrchestrator::observe` checkpoint requires
//! a live `guidance::GuidanceRegistry` session, a concept skill runs don't have and shouldn't
//! acquire (see `docs/world-model.md` §1/§2.1 for the full rationale). `live_share::
//! LiveShareOrchestrator`/`AppLiveShareRuntime`'s `VisualGuidanceCapability` and
//! `live_share::voice_session` are untouched by this module — Phase 11.5's explicit scope
//! boundary (`docs/world-model.md` §1.1).
//!
//! `dead_code`/`unused_imports` are allowed crate-wide, matching every other module's own
//! introduction (`skills`, `capture`, `screen_state`, `vision`, `target_resolver` all carry the
//! same allow).
//!
//! **Dependency direction:** `world` depends on `platform`, `screen_state`, `vision`, and
//! `target_resolver` — never on `skills`. The `WorldError -> SkillError` conversion (mirroring the
//! existing `TargetResolverError -> SkillError` one) therefore lives in `skills::result`, not
//! here — the reverse placement this module originally shipped with (`world` importing
//! `skills::result::SkillError`) was a real layering bug, caught and fixed once `skills::result`
//! also needed to depend on `world::ObservationCurrency` (11.5G), which would have made the two
//! modules depend on each other bidirectionally.
#![allow(dead_code, unused_imports)]

mod engine;
mod snapshot;

pub use engine::{NativeWorldAxSource, WorldAxSource, WorldModel, WorldModelConfig};
pub use snapshot::{ObservationCurrency, WorldSnapshot};

use crate::target_resolver::TargetResolverError;

/// The World Model's own error vocabulary — mapped into `skills::result::SkillError` (the one
/// vocabulary every skill actually consumes) via a `From` impl living in that module, mirroring
/// `ObservationService`'s own stated rationale: "this avoids forcing each call site to convert."
#[derive(Debug, thiserror::Error)]
pub enum WorldError {
    #[error("observation superseded by a newer one")]
    Superseded,
    #[error("capture generation changed: expected {expected}, actual {actual}")]
    CaptureGenerationChanged { expected: u64, actual: u64 },
    #[error("screen state changed: expected {expected}, actual {actual}")]
    ScreenStateChanged { expected: u64, actual: u64 },
    #[error("timed out waiting for the screen to become stable")]
    StableTimeout,
    #[error("precondition not met: {0}")]
    Precondition(String),
    #[error("AX snapshot failed: {0}")]
    AxSnapshot(String),
    #[error("snapshot id counter exhausted")]
    SnapshotIdExhausted,
    #[error(transparent)]
    TargetResolution(TargetResolverError),
}
