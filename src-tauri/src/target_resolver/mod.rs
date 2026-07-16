//! Evidence-fusion target resolution: given a `TargetIntent` (what Luna is looking for), a
//! `vision::VisionAnalysis` (semantic context — what a multimodal model *saw*), and a
//! structured macOS Accessibility tree (`&[platform::UiNode]` — where real UI elements actually
//! *are*), decides which real accessible UI node best matches the intent.
//!
//! **Core rule, enforced throughout this module:** vision provides semantic evidence only.
//! Every `ResolvedTarget` this module can ever produce originates from a real `UiNode` with
//! real, AX-derived `BoundingBox` geometry — vision text can strengthen or weaken a candidate's
//! ranking, but it can never *create* one, and this module never computes or stores a
//! model-generated coordinate anywhere. See the Phase 5 report §3/§6 for the full rationale.
//!
//! Dependency direction (never violated): `platform` ← `target_resolver` → `vision` (as a type
//! source for `VisionAnalysis`/`VisionObservation` only — this module never calls
//! `VisionPipeline`, `CaptureManager`, or `ScreenStateDetector`, and neither `platform` nor
//! `vision` knows this module exists).
//!
//! **Execution model:** synchronous, stateless, local-only. `TargetResolver::resolve` is a
//! plain `fn`, not `async fn` — there is no Tokio, no mutex, no channel, and no global mutable
//! state anywhere in this module. Given identical inputs, `resolve` always returns an identical
//! result.
//!
//! `dead_code`/`unused_imports` are allowed crate-wide, for the same reason `capture`,
//! `screen_state`, and `vision` carry the same allow: no Tauri command or app-state wiring
//! constructs a `TargetResolver` yet (deliberately — wiring `capture` → `screen_state` →
//! `vision` → `target_resolver` together is a future orchestrator phase's job). Every public
//! item here is exercised only by this module's own `#[cfg(test)]` tests.
#![allow(dead_code, unused_imports)]

mod candidate;
mod diagnostics;
mod resolver;
mod scoring;

pub use resolver::TargetResolver;

use crate::platform::BoundingBox;

/// What Luna is trying to locate on screen, expressed as free text (e.g. `"Developer Mode"`,
/// `"turn on developer mode"`, `"Continue button"`). The resolver never invents this — it is
/// always supplied by the caller (a future orchestrator).
#[derive(Debug, Clone)]
pub struct TargetIntent {
    query: String,
    normalized_query: String,
}

impl TargetIntent {
    pub fn new(query: impl Into<String>) -> Result<Self, TargetResolverError> {
        let query = query.into();
        if query.trim().is_empty() {
            return Err(TargetResolverError::InvalidIntent("query must not be empty or whitespace-only".into()));
        }
        let normalized_query = candidate::normalize_text(&query);
        Ok(Self { query, normalized_query })
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    /// Private — but visible to `target_resolver`'s own submodules (e.g. `resolver.rs`) under
    /// default Rust module privacy, since they're descendants of the module this is defined in.
    /// The precomputed normalized form, reused across every candidate comparison within one
    /// `resolve` call rather than re-normalizing the same query text per candidate.
    fn normalized_query_for_resolver(&self) -> &str {
        &self.normalized_query
    }
}

/// Scoring weights and thresholds. All four weights are required to sum to `1.0` (within a
/// small floating-point tolerance) — an invalid sum is rejected outright, never silently
/// renormalized, so a caller's configuration mistake stays visible instead of being quietly
/// "fixed" into a different (and un-audited) weighting.
#[derive(Debug, Clone, Copy)]
pub struct TargetResolverConfig {
    pub exact_phrase_weight: f64,
    pub token_overlap_weight: f64,
    pub vision_relevance_weight: f64,
    pub role_relevance_weight: f64,
    pub minimum_confidence: f64,
    pub ambiguity_margin: f64,
}

impl TargetResolverConfig {
    pub const DEFAULT_EXACT_PHRASE_WEIGHT: f64 = 0.35;
    pub const DEFAULT_TOKEN_OVERLAP_WEIGHT: f64 = 0.30;
    pub const DEFAULT_VISION_RELEVANCE_WEIGHT: f64 = 0.20;
    pub const DEFAULT_ROLE_RELEVANCE_WEIGHT: f64 = 0.15;
    pub const DEFAULT_MINIMUM_CONFIDENCE: f64 = 0.45;
    pub const DEFAULT_AMBIGUITY_MARGIN: f64 = 0.05;

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        exact_phrase_weight: f64,
        token_overlap_weight: f64,
        vision_relevance_weight: f64,
        role_relevance_weight: f64,
        minimum_confidence: f64,
        ambiguity_margin: f64,
    ) -> Result<Self, TargetResolverError> {
        let weights = [
            ("exact_phrase_weight", exact_phrase_weight),
            ("token_overlap_weight", token_overlap_weight),
            ("vision_relevance_weight", vision_relevance_weight),
            ("role_relevance_weight", role_relevance_weight),
        ];
        for (name, w) in weights {
            if !w.is_finite() {
                return Err(TargetResolverError::InvalidConfig(format!("{name} must be finite, got {w}")));
            }
            if w < 0.0 {
                return Err(TargetResolverError::InvalidConfig(format!("{name} must be >= 0, got {w}")));
            }
        }
        let sum = exact_phrase_weight + token_overlap_weight + vision_relevance_weight + role_relevance_weight;
        if (sum - 1.0).abs() > 1e-9 {
            return Err(TargetResolverError::InvalidConfig(format!("scoring weights must sum to 1.0 (within 1e-9), got {sum}")));
        }
        if !minimum_confidence.is_finite() || !(0.0..=1.0).contains(&minimum_confidence) {
            return Err(TargetResolverError::InvalidConfig(format!("minimum_confidence must be finite and within 0.0..=1.0, got {minimum_confidence}")));
        }
        if !ambiguity_margin.is_finite() || !(0.0..=1.0).contains(&ambiguity_margin) {
            return Err(TargetResolverError::InvalidConfig(format!("ambiguity_margin must be finite and within 0.0..=1.0, got {ambiguity_margin}")));
        }
        Ok(Self { exact_phrase_weight, token_overlap_weight, vision_relevance_weight, role_relevance_weight, minimum_confidence, ambiguity_margin })
    }
}

impl Default for TargetResolverConfig {
    fn default() -> Self {
        Self::new(
            Self::DEFAULT_EXACT_PHRASE_WEIGHT,
            Self::DEFAULT_TOKEN_OVERLAP_WEIGHT,
            Self::DEFAULT_VISION_RELEVANCE_WEIGHT,
            Self::DEFAULT_ROLE_RELEVANCE_WEIGHT,
            Self::DEFAULT_MINIMUM_CONFIDENCE,
            Self::DEFAULT_AMBIGUITY_MARGIN,
        )
        .expect("default TargetResolverConfig must be valid")
    }
}

/// Why each candidate scored the way it did — enough to debug a resolution or let a future
/// orchestrator apply its own policy (e.g. "medium confidence → ask the user") without
/// re-deriving the scores itself. Contains no screenshot content, no full AX tree, and no
/// vision summary text — only the four component scores and which query tokens the winning
/// candidate actually matched.
#[derive(Debug, Clone)]
pub struct TargetEvidence {
    pub exact_phrase_score: f64,
    pub token_overlap_score: f64,
    pub vision_relevance_score: f64,
    pub role_relevance_score: f64,
    pub matched_tokens: Vec<String>,
}

/// A resolved UI target — always derived from a real `platform::UiNode`, never synthesized.
///
/// `vision_request_id`/`stable_state_id`/`frame_sequence` are copied **exactly** from the
/// `VisionAnalysis` that was fused into this resolution — never regenerated, never re-fetched.
/// A future overlay can compare these against whatever it currently knows about the live
/// session to decide whether this target still corresponds to the screen state being guided.
#[derive(Debug, Clone)]
pub struct ResolvedTarget {
    pub vision_request_id: u64,
    pub stable_state_id: u64,
    pub frame_sequence: u64,
    pub role: String,
    pub text: String,
    pub bounds: BoundingBox,
    pub confidence: f64,
    pub evidence: TargetEvidence,
}

/// Distinguishes the failure classes a future consumer needs to react to differently. Only
/// variants with a real call site in this module exist — see the Phase 5 report §30 for two
/// conceptually-plausible variants (`NoCandidates` as distinct from `NoMatch`, and a dedicated
/// `Cancelled`-style variant) that were deliberately **not** added because nothing in this
/// module's actual logic would ever need to distinguish them from an existing variant.
#[derive(Debug, thiserror::Error)]
pub enum TargetResolverError {
    #[error("invalid target resolver configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid target intent: {0}")]
    InvalidIntent(String),
    #[error("invalid vision analysis: {0}")]
    InvalidVisionAnalysis(String),
    #[error("no confident match found (best confidence: {best_confidence:?})")]
    NoMatch { best_confidence: Option<f64> },
    #[error("ambiguous match: best={best_confidence:.3} second={second_confidence:.3}")]
    Ambiguous { best_confidence: f64, second_confidence: f64 },
}
