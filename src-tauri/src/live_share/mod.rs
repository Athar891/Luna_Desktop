//! # Live Share 2.0 retirement note
//!
//! As of the voice-first Live Share 2.0 redesign, `voice_session::run` (backed by
//! `commands::live_share_voice`) is the **single production-reachable owner** of conversational
//! reasoning, guidance decisions, task state, and target-overlay execution. It reuses this
//! module's proven, provider-independent substrate directly — `LiveShareOrchestrator`'s
//! currency/correlation model documented below, `CaptureSourceCoordinator` (via its Live-Share-
//! 2.0 pinned-source mode), `AxSnapshotProvider`, and the always-on capture→screen-state chain.
//!
//! The automatic Phase 9 chain built on top of that substrate —
//! `observation_loop::LiveShareObservationLoop`, `reasoning_planner::LiveShareReasoningPlanner`,
//! `guidance_decision_engine::LiveShareGuidanceDecisionEngine` (which drove an Ollama `phi3:mini`
//! text-decision loop), and `guidance_executor::LiveShareGuidanceExecutor` — together with its
//! sole wiring site, `commands::live_share_session::start_live_share_session`, is retained in
//! the tree (still compiled, still covered by its own deterministic concurrency tests) but is
//! **no longer reachable from any production UI action**: the frontend flow that used to invoke
//! it (`guidanceStore.ts`'s goal-first modal chain — window picker, voice-goal capture, share-
//! consent) was deleted as part of the Live Share 2.0 redesign, and nothing replaced it as a
//! caller. `debug_submit_live_share_step` remains `#[cfg(debug_assertions)]`-only, never a
//! release entry point. This satisfies the "exactly one production owner reasons about the
//! shared screen" invariant without requiring the additional risk of deleting ~3,000 lines of
//! tested Rust in the same pass — a future cleanup pass can remove these modules outright once
//! their tests are no longer needed as regression coverage for the resolver/currency patterns
//! they exercise.
//!
//! LiveShare orchestration: the one place that wires `capture::CaptureManager` →
//! `screen_state::ScreenStateDetector` → (strictly on explicit demand) `vision::VisionPipeline`
//! → a fresh `platform` AX snapshot → `target_resolver::TargetResolver` into a single,
//! event-driven observation flow. Every other subsystem module remains independent and unaware
//! this module exists — dependency direction is one-way: `live_share` depends on `capture`,
//! `screen_state`, `vision`, `target_resolver`, `guidance`, and `platform`; none of those may
//! ever depend on `live_share`.
//!
//! **Four-layer correlation model** (see the Phase 6 report §5 for the full rationale): a single
//! `observe()` call flows through four independently-owned identifiers, each meaning something
//! different and never conflated with another:
//! 1. `session_id` (`String`) — a guidance session, owned by `guidance::GuidanceRegistry`
//!    (Phase 0). Identifies *who* is asking.
//! 2. `observation_request_id` (`u64`) — owned by `LiveShareOrchestrator` itself (this module).
//!    Identifies *one call to `observe()`* and drives this module's own latest-wins semantics.
//! 3. `vision_request_id` (`u64`) — owned by `vision::VisionPipeline` (Phase 4). Identifies one
//!    vision analysis call, with its own independent single-flight semantics one layer down.
//! 4. `stable_state_id` / `frame_sequence` (`u64`) — owned by `screen_state::ScreenStateDetector`
//!    / `capture::CaptureManager` (Phases 2/3). Identifies *what screen content* was looked at.
//!
//! An `observe()` call's `observation_request_id` being superseded does not necessarily mean the
//! underlying `vision_request_id` was also superseded (or vice versa) — they are checked and
//! invalidated independently, at their own layer, using their own "clear only if still current"
//! race protection (see `orchestrator::LiveShareOrchestrator` for this module's copy of that
//! pattern, and the Phase 4 report §24 for `VisionPipeline`'s original).
//!
//! **Strictly on-demand:** nothing in this module subscribes to
//! `screen_state::ScreenStateDetector::subscribe()` in a way that triggers vision or AX work by
//! itself. A stable-screen event only ever *unblocks* an already-in-flight `observe()` call that
//! is waiting for one — it never *starts* vision, AX reading, or resolution on its own. See
//! `orchestrator::LiveShareOrchestrator::observe` and the Phase 6 report's "Low System Pressure"
//! section for the test proving zero vision/AX/resolution calls occur from capture/screen-state
//! activity alone.
//!
//! **Explicitly out of scope** (unchanged by this phase): no overlay/highlight rendering, no
//! click-point/coordinate calculation, no mouse or keyboard control, no AX actions (`AXPress`/
//! `AXSetValue`), no cloud vision provider, no target-intent LLM extraction, no frontend/React
//! changes, no automatic vision/AX retries, no continuous AX polling, no continuous vision loop,
//! no screenshot/AX-tree/target persistence, and no semantic screen-content logging anywhere in
//! this module (target intent text, AX text, vision summary/observations, and matched tokens are
//! never written to a log line — only counts, IDs, confidence values, and timings are).
//!
//! `dead_code`/`unused_imports` are allowed crate-wide, for the same reason `capture`,
//! `screen_state`, `vision`, and `target_resolver` all carry the same allow: no Tauri command or
//! `app.manage(...)` wiring constructs a `LiveShareRuntime`/`LiveShareOrchestrator` yet
//! (deliberately — see the Phase 6 report §46 for why live Tauri wiring is left to a future
//! phase), so every public item here is exercised only by this module's own `#[cfg(test)]` tests.
#![allow(dead_code, unused_imports)]

mod ax_provider;
mod capture_source;
mod frontmost_app;
mod guidance_decision_engine;
mod guidance_executor;
mod observation_loop;
mod orchestrator;
mod reasoning_planner;
mod runtime;
mod source_tracker;
pub mod voice_session;

pub use ax_provider::{AxSnapshotError, AxSnapshotProvider, NativeAxSnapshotProvider};
pub use capture_source::{
    CaptureSourceCoordinator, CaptureSourceIdentity, CaptureSourceResolutionError, CaptureSourceResolver, CaptureWindowLister,
    NativeCaptureSourceResolver, NativeCaptureWindowLister, ResolvedCaptureSource, SourceRecoveryEvent, SourceTrackingStatus,
};
pub use frontmost_app::{FrontmostAppTracker, FrontmostApplication, NativeFrontmostAppTracker};
pub use guidance_decision_engine::{GuidanceDecision, GuidanceDecisionStatus, GuidanceOutcome, LiveShareGuidanceDecisionEngine, PerformGuidanceDecision};
pub use guidance_executor::{
    ExecutionOutcome, GuidanceExecution, GuidanceExecutionRequest, GuidanceExecutionStatus, LiveShareGuidanceExecutor, PerformGuidanceExecution, PerformTerminalGuidance, TerminalKind,
};
pub use observation_loop::{LiveShareObservationLoop, ScreenObservationReady};
pub use orchestrator::{LiveShareOrchestrator, LiveShareOrchestratorConfig, LiveShareRuntime};
pub use reasoning_planner::{LiveShareReasoningPlanner, PerformVisualContext, ReasoningCycle, ReasoningCycleStatus, ReasoningDecision, VisualContextFailure};
pub use runtime::{AppLiveShareRuntime, VisualGuidanceCapability};
pub use source_tracker::{NativeSourceBoundsProvider, SourceBounds, SourceBoundsProvider, SourceGeometry, SourceGeometryTracker};

use crate::target_resolver::{ResolvedTarget, TargetIntent, TargetResolverError};

/// One explicit request for visual guidance — the *only* thing in this entire module that can
/// ever cause vision analysis or an AX read to happen. `session_id` identifies the guidance
/// session this observation is made on behalf of (see `guidance::GuidanceRegistry`); an
/// observation whose session is not the registry's current session is rejected outright (see
/// `LiveShareError::SessionNotActive`).
pub struct VisualGuidanceRequest {
    pub session_id: String,
    pub target_intent: TargetIntent,
}

/// The result of one completed observation. Always carries `observation_request_id`/
/// `session_id` so a caller holding several in-flight `observe()` futures (only one of which can
/// ever really "win," per this module's latest-wins semantics) can tell which request an outcome
/// belongs to. `TargetResolverError::NoMatch`/`Ambiguous` map to `NoMatch`/`Ambiguous` here —
/// these are expected, ordinary outcomes of a resolution attempt, not infrastructure failures —
/// while every other `TargetResolverError` variant maps to `LiveShareError::TargetResolution`.
#[derive(Debug, Clone)]
pub enum VisualGuidanceOutcome {
    Resolved { observation_request_id: u64, session_id: String, target: ResolvedTarget },
    NoMatch { observation_request_id: u64, session_id: String, best_confidence: Option<f64> },
    Ambiguous { observation_request_id: u64, session_id: String, best_confidence: f64, second_confidence: f64 },
}

/// Distinguishes the failure classes a caller actually needs to react to differently. Only
/// variants with a real call site in this module exist — see the Phase 4/5 reports for the same
/// policy applied to `VisionError`/`TargetResolverError`.
#[derive(Debug, thiserror::Error)]
pub enum LiveShareError {
    #[error("invalid live share configuration: {0}")]
    InvalidConfig(String),
    #[error("guidance session is not active: {0}")]
    SessionNotActive(String),
    #[error("observation {request_id} was superseded by a newer observation")]
    ObservationSuperseded { request_id: u64 },
    #[error("timed out waiting for the screen to become stable")]
    StableScreenTimeout,
    #[error("screen-state stream closed while waiting for stability")]
    StableScreenClosed,
    #[error("vision analysis failed: {0}")]
    Vision(#[from] crate::vision::VisionError),
    #[error("AX snapshot failed: {0}")]
    AxSnapshot(String),
    #[error("target resolution failed: {0}")]
    TargetResolution(TargetResolverError),
    #[error("screen state changed during observation (expected stable_state_id {expected_stable_state_id}, now {actual_stable_state_id})")]
    ScreenStateChanged { expected_stable_state_id: u64, actual_stable_state_id: u64 },
    #[error("observation request id counter exhausted")]
    ObservationIdExhausted,
    /// Phase 9F.S1: the capture-source generation changed while this observation was in flight —
    /// e.g. the user switched to a different application, which
    /// `live_share::CaptureSourceCoordinator` reacted to by tearing down and restarting the
    /// capture → screen-state chain. Deliberately distinct from `ScreenStateChanged`, which means
    /// "the same screen, under the same continuously-running detector, visibly changed" —
    /// `CaptureGenerationChanged` means the whole detector instance this observation was reading
    /// from no longer exists, so its `stable_state_id` sequence is not even comparable to the new
    /// one's. This is expected, transient currency loss during normal navigation, never an
    /// infrastructure failure — see `live_share::reasoning_planner`'s own docs on how it is
    /// threaded through as `ReasoningCycleStatus::Cancelled`, not `Failed`.
    #[error("capture source generation changed during observation (expected generation {expected_generation}, now {actual_generation})")]
    CaptureGenerationChanged { expected_generation: u64, actual_generation: u64 },
}
