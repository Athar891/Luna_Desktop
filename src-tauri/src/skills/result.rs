//! The result/error vocabulary every `Skill` speaks. See `docs/skill-engine.md` §3.3.

use serde::{Deserialize, Serialize};

/// Opaque, schema-validated arguments for one skill invocation. Validated against
/// `SkillMetadata::input_schema` inside `Skill::validate` — the engine itself does not
/// interpret the payload, only checks it parses as JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillInput(pub serde_json::Value);

impl SkillInput {
    pub fn empty() -> Self {
        Self(serde_json::Value::Null)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeStatus {
    Success,
    /// The skill did *something* useful but not everything requested (e.g. a composite skill
    /// where a later sub-step was skipped) — distinct from `Success` so callers don't have to
    /// infer partial completion from `data` alone.
    Partial,
}

/// One observable change a skill's `execute()` made — kept for verification/undo bookkeeping,
/// never used by the engine itself as anything but a log line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Effect {
    pub kind: String,
    pub description: String,
}

/// What a skill actually did. `human_summary` is what gets surfaced to `activity::record` and
/// back to the planner/chat surface — never raw `data`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillOutcome {
    pub status: OutcomeStatus,
    pub human_summary: String,
    #[serde(default)]
    pub data: serde_json::Value,
    #[serde(default)]
    pub effects: Vec<Effect>,
    /// The currency of the `WorldSnapshot` a target-resolving skill (`click_element`,
    /// `type_into_field`) resolved its target against, if any. A first-class field rather than
    /// something buried in skill-specific `data` JSON, so `skills::runtime::step_runner::
    /// LiveStepRunner` can populate `DetectionCtx.target_present` generically for *any* skill that
    /// sets this — via `WorldModel::is_current_currency` — without needing to know that skill's
    /// own `data` shape (11.5G, `docs/world-model.md` §8). `None` for every skill that doesn't
    /// resolve a target at all; `TargetDisappearedDetector` stays a harmless no-op for those,
    /// exactly as before.
    #[serde(default)]
    pub resolved_target_currency: Option<crate::world::ObservationCurrency>,
}

impl SkillOutcome {
    pub fn success(human_summary: impl Into<String>) -> Self {
        Self { status: OutcomeStatus::Success, human_summary: human_summary.into(), data: serde_json::Value::Null, effects: Vec::new(), resolved_target_currency: None }
    }
}

/// The engine will not mark a step `verified` until this is `Verified`. `Unverified` is
/// deliberately distinct from `Failed`: it means "could not confirm either way" (e.g. the
/// Observation Service's currency was lost mid-check) and is not held against the skill.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VerificationResult {
    Verified,
    Unverified { reason: String },
    Failed { reason: String },
}

impl VerificationResult {
    pub fn is_verified(&self) -> bool {
        matches!(self, VerificationResult::Verified)
    }
}

/// Machine-readable reason a planner-stage refusal happened (Phase 12.2J) — replaces a free-text-only
/// `Unsupported { reason }` with something the frontend can branch on, mirroring the established
/// `RiskLevel`/`OutcomeStatus`/`RunMode` "small unit enum, `snake_case` on the wire, hand-mirrored as a
/// TS string-literal union" convention exactly. Shared across both refusal-producing stages:
/// `skills::intent::IntentAnalysis::Unsupported` (which can produce `AmbiguousIntent`/`LowConfidence`)
/// and `skills::planner::PlanOutcome::Unsupported` (which always produces `NoCapability` — the planner
/// only ever refuses because nothing in its closed vocabulary fits).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnsupportedReasonCode {
    /// The planner searched its closed capability vocabulary and found nothing that fits.
    NoCapability,
    /// Intent analysis asked one clarifying question, the (clarified) follow-up request is still
    /// ambiguous, and Luna does not ask a second time (12.2B: "ask exactly ONE clarification").
    AmbiguousIntent,
    /// Intent analysis either self-reported low confidence in an otherwise "clear" answer, or
    /// exhausted its retry budget with no valid signal at all — either way, Luna does not guess.
    LowConfidence,
}

/// Classified failure vocabulary, modeled on `commands::live_share_session::LiveShareStepErrorKind`
/// and `target_resolver::TargetResolverError`. Only variants with a real call site exist — see
/// `docs/skill-engine.md` §3.3 for why `TargetNotFound`/`TargetAmbiguous` mirror
/// `TargetResolverError::{NoMatch, Ambiguous}` field-for-field.
///
/// **Verification-fixes note:** adjacently tagged (`tag = "kind", content = "data"`), not
/// internally tagged (`tag = "kind"` alone) — serde's internally-tagged representation cannot
/// serialize a newtype variant wrapping a bare scalar (`PermissionDenied(String)`,
/// `ValidationFailed(String)`, and six other variants here are exactly that shape), because there
/// is no map for the `"kind"` key to merge into; it fails at runtime with "cannot serialize tagged
/// newtype variant ... containing a string." This was a real, live bug: `StepResult.error:
/// Option<SkillError>` (`skills/engine.rs`) crosses the Tauri IPC boundary nested inside a
/// *successful* `Ok(RunSummary)` response (`skill_run_plan`/`skill_get_run`/`skill_resume`,
/// `commands/skills.rs`) — the outer `Result<T, String>` mapping those commands already do doesn't
/// help, since the failure is inside the `Ok` payload, not the `Err` path. Adjacently-tagged
/// handles every variant shape (unit, newtype-of-scalar, struct-like) uniformly, so this class of
/// failure can't recur regardless of what future variants get added.
#[derive(Debug, Clone, thiserror::Error, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum SkillError {
    #[error("permission not granted: {0}")]
    PermissionDenied(String),
    #[error("input validation failed: {0}")]
    ValidationFailed(String),
    #[error("precondition not met: {0}")]
    PreconditionFailed(String),
    #[error("no confident match found (best confidence: {best_confidence:?})")]
    TargetNotFound { best_confidence: Option<f64> },
    #[error("ambiguous match: best={best_confidence:.3} second={second_confidence:.3}")]
    TargetAmbiguous { best_confidence: f64, second_confidence: f64 },
    #[error("execution failed: {0}")]
    ExecutionFailed(String),
    #[error("verification failed: {0}")]
    VerificationFailed(String),
    #[error("cancelled")]
    Cancelled,
    #[error("unsupported on this platform")]
    PlatformUnsupported,
    #[error("timed out: {0}")]
    Timeout(String),
    /// Expected, transient currency loss (the screen/state changed under the step) — the engine
    /// never counts this against a run. Mirrors `LiveShareError::CaptureGenerationChanged` /
    /// `VisualContextFailure::Superseded`.
    #[error("superseded: {0}")]
    Superseded(String),
    /// A step named a skill the registry doesn't have, or a capability the registry doesn't have
    /// — always a planner/engine bug, never a skill's own failure.
    #[error("unknown skill or capability: {0}")]
    Unknown(String),

    // --- Phase 11 additions (`docs/skill-runtime-reliability.md` §4.1) — production failure
    // modes the generalized `FailureDetector` framework (`skills/runtime/failure.rs`) classifies.
    // Each carries whatever evidence a recovery decision or a human needs, mirroring the
    // `TargetNotFound`/`TargetAmbiguous` precedent above.
    /// The frontmost app/window a step needed is no longer observable.
    #[error("app closed or no longer frontmost: {app}")]
    AppClosed { app: String },
    /// The observed window doesn't match what the step expected.
    #[error("unexpected window: expected {expected}, found {found:?}")]
    WindowUnexpected { expected: String, found: Option<String> },
    /// A previously-resolved target is confirmed gone (distinct from `Superseded`'s "the screen
    /// moved under the step, currency unknown" — this is "we checked, and it's gone").
    #[error("target disappeared: {description}")]
    TargetDisappeared { description: String },
    /// A permission that was granted earlier in this run has since been revoked — distinct from
    /// `PermissionDenied` (which also covers "never granted at all").
    #[error("permission revoked mid-run: {category}/{scope}")]
    PermissionRevoked { category: String, scope: String },
    /// The planner named a skill/capability that isn't in the closed vocabulary it was shown.
    #[error("planner named an invalid skill: {name}")]
    PlannerInvalidSkill { name: String },
    /// A skill reported success but its own output is structurally invalid.
    #[error("skill output invalid: {reason}")]
    SkillOutputInvalid { reason: String },
    /// The observed world is inconsistent with what a step's outcome claims.
    #[error("observation mismatch: {reason}")]
    ObservationMismatch { reason: String },
}

impl SkillError {
    /// Reconstructs a classified error from a journaled `skill_steps.error` value. Since 11F,
    /// writers store the serde-tagged JSON form (`docs/skill-runtime-reliability.md` §8.3) so the
    /// original variant survives a DB round-trip; a value that fails to parse as JSON is either a
    /// legacy plain-text row from before that change or a deliberately plain user-decision note
    /// (e.g. `SkillEngine::resume`'s `"fail"` path writes `"user chose to fail the run"`) — falls
    /// back to wrapping it as `ExecutionFailed` so no journaled error is ever silently dropped.
    pub fn from_journaled(raw: &str) -> Self {
        serde_json::from_str(raw).unwrap_or_else(|_| SkillError::ExecutionFailed(raw.to_string()))
    }
}

impl From<crate::input::InputError> for SkillError {
    fn from(err: crate::input::InputError) -> Self {
        use crate::input::InputError as I;
        match err {
            I::PlatformUnsupported => SkillError::PlatformUnsupported,
            I::AxTrustRequired => SkillError::PermissionDenied("accessibility trust required".into()),
            I::Failed(msg) => SkillError::ExecutionFailed(msg),
        }
    }
}

impl From<crate::target_resolver::TargetResolverError> for SkillError {
    fn from(err: crate::target_resolver::TargetResolverError) -> Self {
        use crate::target_resolver::TargetResolverError as T;
        match err {
            T::NoMatch { best_confidence } => SkillError::TargetNotFound { best_confidence },
            T::Ambiguous { best_confidence, second_confidence } => SkillError::TargetAmbiguous { best_confidence, second_confidence },
            other => SkillError::ExecutionFailed(other.to_string()),
        }
    }
}

/// Lives here, not in `world::mod`, to keep `world`'s dependency direction one-way (`world` never
/// depends on `skills` — see that module's own doc comment). Mirrors the `TargetResolverError`
/// conversion immediately above.
impl From<crate::world::WorldError> for SkillError {
    fn from(err: crate::world::WorldError) -> Self {
        use crate::world::WorldError as W;
        match err {
            W::Superseded => SkillError::Superseded("observation superseded".into()),
            W::CaptureGenerationChanged { .. } | W::ScreenStateChanged { .. } => SkillError::Superseded(err.to_string()),
            W::StableTimeout => SkillError::Timeout("timed out waiting for the screen to become stable".into()),
            W::Precondition(msg) => SkillError::PreconditionFailed(msg),
            W::AxSnapshot(msg) => SkillError::PreconditionFailed(msg),
            W::SnapshotIdExhausted => SkillError::ExecutionFailed(err.to_string()),
            W::TargetResolution(e) => SkillError::from(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target_resolver::TargetResolverError;

    #[test]
    fn no_match_maps_to_target_not_found_preserving_confidence() {
        let err: SkillError = TargetResolverError::NoMatch { best_confidence: Some(0.3) }.into();
        assert!(matches!(err, SkillError::TargetNotFound { best_confidence: Some(c) } if c == 0.3));
    }

    #[test]
    fn ambiguous_maps_preserving_both_confidences() {
        let err: SkillError = TargetResolverError::Ambiguous { best_confidence: 0.6, second_confidence: 0.58 }.into();
        assert!(matches!(err, SkillError::TargetAmbiguous { best_confidence, second_confidence } if best_confidence == 0.6 && second_confidence == 0.58));
    }

    #[test]
    fn other_variants_fall_back_to_execution_failed() {
        let err: SkillError = TargetResolverError::InvalidIntent("empty".into()).into();
        assert!(matches!(err, SkillError::ExecutionFailed(_)));
    }

    #[test]
    fn input_error_platform_unsupported_maps_directly() {
        let err: SkillError = crate::input::InputError::PlatformUnsupported.into();
        assert!(matches!(err, SkillError::PlatformUnsupported));
    }

    #[test]
    fn input_error_ax_trust_required_maps_to_permission_denied() {
        let err: SkillError = crate::input::InputError::AxTrustRequired.into();
        assert!(matches!(err, SkillError::PermissionDenied(_)));
    }

    #[test]
    fn input_error_failed_maps_to_execution_failed_preserving_message() {
        let err: SkillError = crate::input::InputError::Failed("boom".into()).into();
        assert!(matches!(err, SkillError::ExecutionFailed(msg) if msg == "boom"));
    }

    #[test]
    fn world_error_superseded_and_drift_variants_map_to_skill_error_superseded() {
        use crate::world::WorldError;
        assert!(matches!(SkillError::from(WorldError::Superseded), SkillError::Superseded(_)));
        assert!(matches!(SkillError::from(WorldError::CaptureGenerationChanged { expected: 1, actual: 2 }), SkillError::Superseded(_)));
        assert!(matches!(SkillError::from(WorldError::ScreenStateChanged { expected: 1, actual: 2 }), SkillError::Superseded(_)));
    }

    #[test]
    fn world_error_stable_timeout_maps_to_skill_error_timeout() {
        use crate::world::WorldError;
        assert!(matches!(SkillError::from(WorldError::StableTimeout), SkillError::Timeout(_)));
    }

    #[test]
    fn world_error_precondition_and_ax_snapshot_map_to_precondition_failed() {
        use crate::world::WorldError;
        assert!(matches!(SkillError::from(WorldError::Precondition("x".into())), SkillError::PreconditionFailed(_)));
        assert!(matches!(SkillError::from(WorldError::AxSnapshot("x".into())), SkillError::PreconditionFailed(_)));
    }

    #[test]
    fn world_error_target_resolution_reuses_the_existing_conversion() {
        use crate::world::WorldError;
        let err = SkillError::from(WorldError::TargetResolution(TargetResolverError::NoMatch { best_confidence: Some(0.2) }));
        assert!(matches!(err, SkillError::TargetNotFound { best_confidence: Some(_) }));
    }

    #[test]
    fn from_journaled_round_trips_a_classified_variant() {
        let original = SkillError::TargetAmbiguous { best_confidence: 0.6, second_confidence: 0.55 };
        let stored = serde_json::to_string(&original).unwrap();
        let restored = SkillError::from_journaled(&stored);
        assert!(matches!(restored, SkillError::TargetAmbiguous { best_confidence, second_confidence } if best_confidence == 0.6 && second_confidence == 0.55));
    }

    #[test]
    fn from_journaled_falls_back_to_execution_failed_for_plain_text() {
        let restored = SkillError::from_journaled("user chose to fail the run");
        assert!(matches!(restored, SkillError::ExecutionFailed(msg) if msg == "user chose to fail the run"));
    }

    // ==== verification-fixes regression: newtype-scalar variants must actually serialize ====

    #[test]
    fn permission_denied_serializes_without_error() {
        // The real bug: internally-tagged (`#[serde(tag = "kind")]` alone) cannot serialize a
        // newtype variant wrapping a bare scalar — this used to panic/error at runtime with
        // "cannot serialize tagged newtype variant SkillError::PermissionDenied containing a
        // string" the moment a `StepResult.error` holding this variant crossed the Tauri IPC
        // boundary. `from_journaled_round_trips_a_classified_variant` above only ever exercised a
        // struct-like variant (`TargetAmbiguous`), which serializes fine under either
        // representation and would never have caught this.
        let err = SkillError::PermissionDenied("computer_control/Calculator".into());
        let json = serde_json::to_string(&err).expect("PermissionDenied must serialize");
        assert!(json.contains("permission_denied"));
        assert!(json.contains("computer_control/Calculator"));
    }

    #[test]
    fn every_newtype_scalar_variant_round_trips_through_json() {
        let variants = [
            SkillError::PermissionDenied("a".into()),
            SkillError::ValidationFailed("b".into()),
            SkillError::PreconditionFailed("c".into()),
            SkillError::ExecutionFailed("d".into()),
            SkillError::VerificationFailed("e".into()),
            SkillError::Timeout("f".into()),
            SkillError::Superseded("g".into()),
            SkillError::Unknown("h".into()),
        ];
        for original in variants {
            let json = serde_json::to_string(&original).unwrap_or_else(|e| panic!("{original:?} failed to serialize: {e}"));
            let restored: SkillError = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{original:?} failed to round-trip: {e}"));
            assert_eq!(original.to_string(), restored.to_string());
        }
    }

    // ==== UnsupportedReasonCode (Phase 12.2J) ====

    #[test]
    fn unsupported_reason_code_serializes_as_snake_case() {
        assert_eq!(serde_json::to_string(&UnsupportedReasonCode::NoCapability).unwrap(), "\"no_capability\"");
        assert_eq!(serde_json::to_string(&UnsupportedReasonCode::AmbiguousIntent).unwrap(), "\"ambiguous_intent\"");
        assert_eq!(serde_json::to_string(&UnsupportedReasonCode::LowConfidence).unwrap(), "\"low_confidence\"");
    }

    #[test]
    fn unsupported_reason_code_round_trips_through_json() {
        for code in [UnsupportedReasonCode::NoCapability, UnsupportedReasonCode::AmbiguousIntent, UnsupportedReasonCode::LowConfidence] {
            let json = serde_json::to_string(&code).unwrap();
            let restored: UnsupportedReasonCode = serde_json::from_str(&json).unwrap();
            assert_eq!(code, restored);
        }
    }

    #[test]
    fn struct_like_and_unit_variants_still_round_trip_under_the_new_representation() {
        let variants = vec![
            SkillError::TargetNotFound { best_confidence: Some(0.3) },
            SkillError::Cancelled,
            SkillError::PlatformUnsupported,
            SkillError::PermissionRevoked { category: "computer_control".into(), scope: "screen".into() },
        ];
        for original in variants {
            let json = serde_json::to_string(&original).unwrap();
            let restored: SkillError = serde_json::from_str(&json).unwrap();
            assert_eq!(original.to_string(), restored.to_string());
        }
    }
}
