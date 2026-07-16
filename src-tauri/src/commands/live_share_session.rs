//! Phase 9A: the first production Live Share *session lifecycle* owner — sits above the already-
//! existing `perform_visual_guidance_request` (one observation) and `guidance::GuidanceRegistry`
//! (one active backend session, shared with voice guidance), adding the genuinely new state
//! neither of those owns today: the user's goal, explicit lifecycle status (Starting/Active/
//! Stopping/Completed/Failed/Cancelled), and the current explicitly-submitted visual-guidance
//! step.
//!
//! **Why this lives here and not inside `live_share::`**: `live_share::mod`'s own docs are
//! explicit that nothing may ever depend on it in reverse ("none of those may ever depend on
//! live_share"), and this module genuinely needs `commands::live_share`'s own adapter-layer types
//! (`VisionRouting`, `VisualGuidanceEventOutcome`, `perform_visual_guidance_request`) — putting it
//! inside `live_share::` would invert that dependency direction. This module never imports
//! `tauri::AppHandle`/`Emitter`/`State` into `LiveShareSessionController`'s own fields/methods;
//! the `#[tauri::command]` wrappers at the bottom of this file are the only Tauri-aware code here
//! — the exact same split `commands::live_share` itself already uses between
//! `perform_visual_guidance_request` (Tauri-free) and `request_visual_guidance` (thin adapter).
//!
//! **Phase 9B**: `start_session` also arms `live_share::LiveShareObservationLoop` — an automatic
//! *trigger* layer that publishes a metadata-only `ScreenObservationReady` signal per genuinely
//! new stable screen state. It is strictly a trigger: no vision, no AX, no target resolution, no
//! overlay, no voice, and no automatic `submit_step`/`perform_visual_guidance_request` call ever
//! originates from it.
//!
//! **Phase 9C**: `start_session` also arms `live_share::LiveShareReasoningPlanner` — the consumer
//! of Phase 9B's signals. For each screen observation it accepts (single-flight, latest-wins — see
//! that module's own docs), it runs one caller-injected `PerformVisualContext` operation (built
//! below, in `start_live_share_session`, from the existing `LiveShareOrchestrator::observe`
//! pipeline — never a duplicate implementation) and publishes a metadata-only `ReasoningCycle`.
//! Still strictly infrastructure: no voice, no overlay, no clicking, no automatic `submit_step` —
//! a completed cycle's visual context isn't acted on by this phase, only proven to have run.
//!
//! **Phase 9D**: `start_session` also arms `live_share::LiveShareGuidanceDecisionEngine` — the
//! consumer of Phase 9C's completed cycles. For each one it accepts (single-flight, latest-wins —
//! see that module's own docs), it runs one caller-injected `PerformGuidanceDecision` operation
//! (built below, in `start_live_share_session`, from a fresh `guidance::read_target` AX read plus
//! a real `ollama::generate` call — the same LLM prompt/parse family `guidance::run_guidance_loop`
//! already uses, never a placeholder) and publishes a 5-way `GuidanceDecision` (Ignore/Wait/
//! Guide/Complete/Fail).
//!
//! **Phase 9E+9F**: `start_session` also arms `live_share::LiveShareGuidanceExecutor` — the final
//! consumer, downstream of the decision engine. For each accepted decision it actually presents the
//! guidance: a `Guide` resolves its target through the existing `perform_visual_guidance_request`
//! pipeline (built below) and speaks the instruction exactly once (throttled if the LLM repeats an
//! identical instruction — see that module's own docs); `Complete`/`Fail` clear the overlay, speak a
//! templated message, and — via a **detached** callback, mirroring every other infrastructure-
//! failure escalation in this file — call back into `complete_session`/`fail_session`, which is what
//! actually stops the whole automatic pipeline once the goal is reached. This is also the point
//! where the *old* `guidance::run_guidance_loop` is retired for Live Share sessions specifically
//! (see `establish_live_share_guidance_identity` in `commands::guidance`): running it alongside this
//! pipeline would produce two independent, uncoordinated voices for the same session, so
//! `start_live_share_session` no longer installs it — `start_guidance` (the older, non-Live-Share
//! command) is unaffected.
use crate::commands::chat::{OllamaClientState, DEFAULT_MODEL};
use crate::commands::guidance::{establish_live_share_guidance_identity, speak_now, SpeechState};
use crate::commands::live_share::{current_vision_routing, perform_visual_guidance_request, LiveShareState, VisionRouting, VisualGuidanceErrorKind, VisualGuidanceEventOutcome};
use crate::coordinate_mapping::CoordinateMapper;
use crate::guidance::{read_target, GuidanceRegistry, GuidanceStepPayload, GuidanceTarget};
use crate::live_share::{
    AppLiveShareRuntime, ExecutionOutcome, GuidanceDecision, GuidanceDecisionStatus, GuidanceExecution, GuidanceExecutionRequest, GuidanceExecutionStatus, GuidanceOutcome,
    LiveShareGuidanceDecisionEngine, LiveShareGuidanceExecutor, LiveShareObservationLoop, LiveShareReasoningPlanner, LiveShareError, PerformGuidanceDecision, PerformGuidanceExecution,
    PerformTerminalGuidance, PerformVisualContext, ReasoningCycle, ReasoningCycleStatus, ReasoningDecision, ScreenObservationReady, TerminalKind, VisualContextFailure, VisualGuidanceOutcome,
    VisualGuidanceRequest,
};
use crate::ollama;
use crate::overlay::OverlayManager;
use crate::screen_state::StableScreenState;
use crate::target_resolver::TargetIntent;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::watch;
use tokio::sync::Mutex as AsyncMutex;

// ============================================================================================
// Goal
// ============================================================================================

/// The user's high-level Live Share goal — session metadata only in Phase 9A (e.g. "Help me find
/// Display Settings"). No model call, no target extraction, no semantic transformation happens
/// here or anywhere in this phase; Phase 9C's planner is what will eventually read `text()`.
#[derive(Debug, Clone)]
pub struct LiveShareGoal {
    text: String,
}

impl LiveShareGoal {
    /// Generous enough for a real user sentence or short paragraph, bounded so a caller can never
    /// wedge an unbounded string into session state — mirrors the same-shaped byte-length limits
    /// already used throughout `vision::ollama_provider`/`vision::openai_provider` (e.g.
    /// `MAX_SUMMARY_LEN`).
    pub const MAX_LEN: usize = 2000;

    /// Non-empty after trim, bounded length, otherwise preserved exactly (only leading/trailing
    /// whitespace is stripped — no rewriting of the meaningful text).
    pub fn new(text: impl Into<String>) -> Result<Self, LiveShareSessionError> {
        let text = text.into();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(LiveShareSessionError::InvalidGoal("goal must not be empty or whitespace-only".into()));
        }
        if trimmed.len() > Self::MAX_LEN {
            return Err(LiveShareSessionError::InvalidGoal(format!("goal must be at most {} bytes, got {}", Self::MAX_LEN, trimmed.len())));
        }
        Ok(Self { text: trimmed.to_string() })
    }

    pub fn text(&self) -> &str {
        &self.text
    }
}

// ============================================================================================
// Session status
// ============================================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveShareSessionStatus {
    Starting,
    Active,
    Stopping,
    Completed,
    Failed,
    Cancelled,
}

impl LiveShareSessionStatus {
    /// A terminal session must never return to `Active` — enforced everywhere this controller
    /// mutates status (see `LiveShareSessionController::finish_session`).
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// Encodes every transition this controller's own methods may ever perform — centralized here
    /// (never scattered across command handlers) so the legal state machine has exactly one
    /// source of truth. Deliberately a *narrowed* subset of the full theoretically-legal table
    /// (e.g. `Stopping -> Completed`/`Stopping -> Failed` are legal in principle but no current
    /// call site produces them — `stop_session` always resolves to `Cancelled`, and
    /// `complete_session`/`fail_session` never pass through `Stopping` at all).
    fn can_transition_to(self, next: Self) -> bool {
        use LiveShareSessionStatus::*;
        matches!(
            (self, next),
            (Starting, Active) | (Starting, Failed) | (Starting, Cancelled) | (Active, Stopping) | (Active, Completed) | (Active, Failed) | (Active, Cancelled) | (Stopping, Cancelled)
        )
    }
}

// ============================================================================================
// Step status / model
// ============================================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveShareStepStatus {
    Pending,
    RequestingVisualGuidance,
    Resolved,
    NoMatch,
    Ambiguous,
    Failed,
    Cancelled,
}

/// Safe, machine-readable step failure reasons. Wraps the existing, already-privacy-audited
/// `VisualGuidanceErrorKind` (Phase 7/8) rather than duplicating its variants; adds exactly one
/// controller-level case (`OverlayPresentationFailed`) that `VisualGuidanceErrorKind` itself
/// deliberately does not have, since a `Resolved { overlay_presented: false }` outcome is not a
/// `VisualGuidanceEventOutcome::Error` at all — the underlying visual request genuinely
/// succeeded; only the step's own stricter "was the user actually shown a highlight" bar was not
/// met (see `map_visual_outcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveShareStepErrorKind {
    VisionUnavailable,
    EnhancedVisionKeyMissing,
    VisionFailed,
    AxSnapshotFailed,
    TargetResolutionFailed,
    GeometryFailed,
    NoCaptureSource,
    CaptureSourceChanged,
    InvalidConfig,
    StableScreenTimeout,
    StableScreenClosed,
    ScreenStateChanged,
    ObservationIdExhausted,
    OverlayPresentationFailed,
    /// Phase 9B: the automatic screen-observation loop's own infrastructure broke unexpectedly
    /// (the stable-state channel closed, or its `screen_observation_id` counter was exhausted) —
    /// never used for ordinary cancellation (stop/complete/supersession), only for a genuinely
    /// unexpected failure. See `live_share::LiveShareObservationLoop`'s module docs.
    ScreenObservationLoopFailed,
    /// Phase 9C: the automatic reasoning planner's own infrastructure broke unexpectedly
    /// (`reasoning_cycle_id` exhaustion, or the upstream observation channel closing) — never for
    /// ordinary cancellation. Distinct from `ScreenObservationLoopFailed`: a different subsystem,
    /// one layer downstream. See `live_share::LiveShareReasoningPlanner`'s module docs.
    ScreenReasoningPlannerFailed,
    /// Phase 9D: the guidance decision engine's own infrastructure broke unexpectedly
    /// (`guidance_decision_id` exhaustion, or the upstream reasoning-cycle channel closing) —
    /// never for ordinary cancellation or a per-cycle malformed/unreachable LLM response (that is
    /// silently skipped, not escalated — see `live_share::LiveShareGuidanceDecisionEngine`'s
    /// module docs). Distinct subsystem, one layer downstream of `ScreenReasoningPlannerFailed`.
    GuidanceDecisionEngineFailed,
    /// Phase 9E: the guidance executor's own infrastructure broke unexpectedly
    /// (`guidance_execution_id` exhaustion, or the upstream decision channel closing) — never for
    /// ordinary cancellation or a per-decision resolve/overlay failure (that is published as
    /// `GuidanceExecutionStatus::Failed`, not escalated — see `live_share::LiveShareGuidanceExecutor`'s
    /// module docs). Distinct subsystem, the final one downstream of `GuidanceDecisionEngineFailed`.
    GuidanceExecutorFailed,
    /// Phase 9E: the automatic guidance pipeline itself (not an infrastructure fault) concluded, via
    /// the LLM's own `GuidanceOutcome::Fail` decision, that it cannot complete the user's goal —
    /// deliberately distinct from every infrastructure-failure kind above, which all represent a
    /// broken subsystem rather than a genuine, expected "I can't help with this" verdict.
    GoalUnreachable,
}

impl LiveShareStepErrorKind {
    /// `None` for the three currency/cancellation kinds (`ObservationSuperseded`/`SessionNotActive`/
    /// `CaptureGenerationChanged`) — see `map_visual_outcome`'s docs for why those must never be
    /// reported as a step *failure*.
    fn from_visual(kind: VisualGuidanceErrorKind) -> Option<Self> {
        Some(match kind {
            VisualGuidanceErrorKind::VisionUnavailable => Self::VisionUnavailable,
            VisualGuidanceErrorKind::EnhancedVisionKeyMissing => Self::EnhancedVisionKeyMissing,
            VisualGuidanceErrorKind::VisionFailed => Self::VisionFailed,
            VisualGuidanceErrorKind::AxSnapshotFailed => Self::AxSnapshotFailed,
            VisualGuidanceErrorKind::TargetResolutionFailed => Self::TargetResolutionFailed,
            VisualGuidanceErrorKind::GeometryFailed => Self::GeometryFailed,
            VisualGuidanceErrorKind::NoCaptureSource => Self::NoCaptureSource,
            VisualGuidanceErrorKind::CaptureSourceChanged => Self::CaptureSourceChanged,
            VisualGuidanceErrorKind::InvalidConfig => Self::InvalidConfig,
            VisualGuidanceErrorKind::StableScreenTimeout => Self::StableScreenTimeout,
            VisualGuidanceErrorKind::StableScreenClosed => Self::StableScreenClosed,
            VisualGuidanceErrorKind::ScreenStateChanged => Self::ScreenStateChanged,
            VisualGuidanceErrorKind::ObservationIdExhausted => Self::ObservationIdExhausted,
            VisualGuidanceErrorKind::ObservationSuperseded | VisualGuidanceErrorKind::SessionNotActive | VisualGuidanceErrorKind::CaptureGenerationChanged => return None,
        })
    }
}

/// The controller's own domain step — deliberately narrow (Phase 9A scope only; no
/// `expected_screen_change`/`completion_signal`/`planner_reasoning`, those are Phase 9C/9E
/// concerns). Holds the real `TargetIntent` (not just its query text) so `submit_step` never has
/// to re-derive anything before calling the existing visual-guidance pipeline.
#[derive(Debug, Clone)]
struct LiveShareStep {
    step_id: u64,
    instruction: String,
    target_intent: TargetIntent,
    status: LiveShareStepStatus,
}

impl LiveShareStep {
    fn snapshot(&self) -> LiveShareStepSnapshot {
        LiveShareStepSnapshot { step_id: self.step_id, instruction: self.instruction.clone(), target_intent: self.target_intent.query().to_string(), status: self.status }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveShareStepSnapshot {
    pub step_id: u64,
    pub instruction: String,
    pub target_intent: String,
    pub status: LiveShareStepStatus,
}

// ============================================================================================
// Session snapshot
// ============================================================================================

/// The controller's internal record of the one active session — never exposed directly; see
/// `LiveShareSessionSnapshot` for the safe, cloneable, serializable projection of this used by
/// Tauri command responses/events, tests, and frontend state.
struct ActiveLiveShareSession {
    session_id: String,
    goal: LiveShareGoal,
    status: LiveShareSessionStatus,
    current_step: Option<LiveShareStep>,
    last_error_kind: Option<LiveShareStepErrorKind>,
    /// Distinguishes a genuinely new session incarnation from a still-current one even when
    /// `session_id` is reused (see "SAME SESSION START" — calling `start_session` again with an
    /// identical `session_id` always installs a fresh incarnation, mirroring
    /// `GuidanceRegistry::replace`'s own unconditional-replace semantics) — a late async
    /// operation belonging to an old incarnation must never be mistaken for the current one
    /// merely because the session_id string happens to match again.
    generation: u64,
}

impl ActiveLiveShareSession {
    fn snapshot(&self) -> LiveShareSessionSnapshot {
        LiveShareSessionSnapshot {
            session_id: self.session_id.clone(),
            goal: self.goal.text().to_string(),
            status: self.status,
            current_step: self.current_step.as_ref().map(LiveShareStep::snapshot),
            last_error_kind: self.last_error_kind,
        }
    }
}

/// Safe, cloneable, `Serialize`-able projection of the active session — suitable for Tauri
/// command responses, the `live-share:session` event, frontend state, and tests. Never carries an
/// OpenAI API key, screenshot bytes, raw AX tree, or full vision analysis — only identity,
/// lifecycle status, and the narrow step summary defined above. `goal`/`instruction`/
/// `target_intent` text is included deliberately: the frontend/caller supplied all three itself,
/// so returning it back is not a new disclosure — see the Phase 9A report's "goal model" section.
/// None of this text is ever written to a Rust `eprintln!`/log line anywhere in this module.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveShareSessionSnapshot {
    pub session_id: String,
    pub goal: String,
    pub status: LiveShareSessionStatus,
    pub current_step: Option<LiveShareStepSnapshot>,
    pub last_error_kind: Option<LiveShareStepErrorKind>,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum LiveShareSessionError {
    #[error("invalid goal: {0}")]
    InvalidGoal(String),
    #[error("no active Live Share session")]
    NoActiveSession,
    #[error("session_id does not match the active Live Share session")]
    WrongSession,
    #[error("the active Live Share session is not currently Active")]
    SessionNotActive,
    #[error("superseded by a newer session or step")]
    Superseded,
    #[error("step id counter exhausted")]
    StepIdExhausted,
}

fn allocate_step_id(counter: &AtomicU64) -> Result<u64, LiveShareSessionError> {
    let mut current = counter.load(Ordering::SeqCst);
    loop {
        let next = current.checked_add(1).ok_or(LiveShareSessionError::StepIdExhausted)?;
        match counter.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return Ok(next),
            Err(actual) => current = actual,
        }
    }
}

enum StepMapping {
    Resolved,
    NoMatch,
    Ambiguous,
    Failed(LiveShareStepErrorKind),
    Discard,
}

/// Maps one `VisualGuidanceEventOutcome` into what it means for the *step* that requested it.
/// `ObservationSuperseded`/`SessionNotActive` map to `Discard` (never `Failed`): these are
/// currency/cancellation signals from a different layer (the orchestrator/session-registry layer,
/// not this step's own resolution attempt) — marking a step `Failed` because of them would
/// misreport a cancellation as a genuine failure.
fn map_visual_outcome(outcome: &VisualGuidanceEventOutcome) -> StepMapping {
    match outcome {
        VisualGuidanceEventOutcome::Resolved { overlay_presented: true, .. } => StepMapping::Resolved,
        VisualGuidanceEventOutcome::Resolved { overlay_presented: false, .. } => StepMapping::Failed(LiveShareStepErrorKind::OverlayPresentationFailed),
        VisualGuidanceEventOutcome::NoMatch { .. } => StepMapping::NoMatch,
        VisualGuidanceEventOutcome::Ambiguous { .. } => StepMapping::Ambiguous,
        VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::ObservationSuperseded } => StepMapping::Discard,
        VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::SessionNotActive } => StepMapping::Discard,
        // Phase 9F.S1: a capture-source generation change (e.g. the user switched applications)
        // is the same class of expected, transient currency loss as the two kinds above — never a
        // genuine step failure.
        VisualGuidanceEventOutcome::Error { kind: VisualGuidanceErrorKind::CaptureGenerationChanged } => StepMapping::Discard,
        VisualGuidanceEventOutcome::Error { kind } => {
            StepMapping::Failed(LiveShareStepErrorKind::from_visual(*kind).expect("currency kinds already matched above"))
        }
    }
}

// ============================================================================================
// Phase 9D: guidance-decision LLM response parsing
// ============================================================================================

/// The raw shape of the LLM's 5-way decision response — mirrors `guidance::LlmStep`'s own
/// tolerant-parse precedent (`#[serde(default)]` on the fields a non-`guide` decision leaves
/// empty, rather than requiring the LLM to always emit them).
#[derive(Deserialize)]
struct LlmGuidance {
    decision: String,
    #[serde(default)]
    target: String,
    #[serde(default)]
    instruction: String,
}

/// First-`{`-to-last-`}` extraction, exactly like `guidance::extract_json` — tolerant of
/// surrounding prose, not of multiple JSON objects. Maps the decision string to the 5-way
/// `GuidanceOutcome`; an unrecognized `decision` value (or invalid/absent JSON) is a per-cycle
/// failure (`None`), never a panic or a default guess.
fn extract_guidance(text: &str) -> Option<GuidanceOutcome> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    let parsed: LlmGuidance = serde_json::from_str(&text[start..=end]).ok()?;
    match parsed.decision.as_str() {
        "ignore" => Some(GuidanceOutcome::Ignore),
        "wait" => Some(GuidanceOutcome::Wait),
        "guide" => Some(GuidanceOutcome::Guide { target: parsed.target, instruction: parsed.instruction }),
        "complete" => Some(GuidanceOutcome::Complete),
        "fail" => Some(GuidanceOutcome::Fail),
        _ => None,
    }
}

// ============================================================================================
// Controller
// ============================================================================================

/// Owns at most one active production Live Share session (Phase 8C.6 proved the application
/// already enforces exactly one active `GuidanceRegistry` session at a time — see the Phase 9A
/// report's "single-active-session findings" — so this controller explicitly models that same
/// single-session invariant rather than building speculative multi-session infrastructure).
///
/// Does **not** own `CaptureManager`, `ScreenStateDetector`, `VisionPipeline`, `VisionProvider`,
/// `TargetResolver`, `CoordinateMapper`, or `OverlayManager` — those already have correct owners
/// (`AppLiveShareRuntime`/`LiveShareState`); every method that needs them takes them as an
/// explicit parameter, exactly mirroring `perform_visual_guidance_request`'s own established
/// pattern, never storing them as fields.
///
/// **Mutex discipline (mandatory throughout this type):** the internal lock is never held across
/// an `.await` on `perform_visual_guidance_request`, `AppLiveShareRuntime::start`,
/// `GuidanceRegistry::replace`/`stop`, or any overlay operation — every method here follows
/// `lock → inspect/update state → clone required identity → unlock → await → relock →
/// currency-check → commit`.
pub struct LiveShareSessionController {
    active: AsyncMutex<Option<ActiveLiveShareSession>>,
    next_step_id: AtomicU64,
    next_session_generation: AtomicU64,
    /// Phase 9B: the automatic screen-observation trigger loop — owned here (not by
    /// `AppLiveShareRuntime`) because it must only run for a *production Live Share session*, a
    /// concept only this controller knows about. See `live_share::LiveShareObservationLoop`'s
    /// module docs for the full ownership/currency rationale.
    observation_loop: Arc<LiveShareObservationLoop>,
    /// Phase 9C: the automatic reasoning planner — the consumer of `observation_loop`'s signals.
    /// Owned here for the same reason: it must only run for a *production Live Share session*. See
    /// `live_share::LiveShareReasoningPlanner`'s module docs.
    reasoning_planner: Arc<LiveShareReasoningPlanner>,
    /// Phase 9D: the guidance decision engine — the consumer of `reasoning_planner`'s completed
    /// cycles. Owned here for the same reason. See `live_share::LiveShareGuidanceDecisionEngine`'s
    /// module docs.
    guidance_decision_engine: Arc<LiveShareGuidanceDecisionEngine>,
    /// Phase 9E+9F: the guidance executor — the consumer of `guidance_decision_engine`'s published
    /// decisions, the final subsystem in the automatic chain. Owned here for the same reason. See
    /// `live_share::LiveShareGuidanceExecutor`'s module docs.
    guidance_executor: Arc<LiveShareGuidanceExecutor>,
}

impl LiveShareSessionController {
    pub fn new() -> Self {
        Self {
            active: AsyncMutex::new(None),
            next_step_id: AtomicU64::new(0),
            next_session_generation: AtomicU64::new(0),
            observation_loop: Arc::new(LiveShareObservationLoop::new()),
            reasoning_planner: Arc::new(LiveShareReasoningPlanner::new()),
            guidance_decision_engine: Arc::new(LiveShareGuidanceDecisionEngine::new()),
            guidance_executor: Arc::new(LiveShareGuidanceExecutor::new()),
        }
    }

    /// Read-only lookup — never mutates state, never triggers any async work. Backs
    /// `get_live_share_session` and is used freely by tests to poll for a checkpoint without a
    /// sleep.
    pub async fn snapshot(&self) -> Option<LiveShareSessionSnapshot> {
        self.active.lock().await.as_ref().map(ActiveLiveShareSession::snapshot)
    }

    /// Phase 9B/9C internal Rust seam — never a Tauri event (see `live_share::
    /// LiveShareObservationLoop`'s module docs). The Phase 9C reasoning planner subscribes here
    /// internally; nothing else needs to.
    pub fn subscribe_screen_observations(&self) -> watch::Receiver<Option<ScreenObservationReady>> {
        self.observation_loop.subscribe()
    }

    /// Phase 9C internal Rust seam — never a Tauri event (see `live_share::
    /// LiveShareReasoningPlanner`'s module docs). A future Phase 9D consumer subscribes here to
    /// react to a completed reasoning cycle for the current production session; Phase 9C itself
    /// never acts on a cycle's result beyond publishing it (no automatic guidance happens in this
    /// phase).
    pub fn subscribe_reasoning_cycles(&self) -> watch::Receiver<Option<ReasoningCycle>> {
        self.reasoning_planner.subscribe()
    }

    /// Phase 9D internal Rust seam — never a Tauri event (see `live_share::
    /// LiveShareGuidanceDecisionEngine`'s module docs). The Phase 9E executor subscribes here to
    /// react to a published 5-way guidance decision.
    pub fn subscribe_guidance_decisions(&self) -> watch::Receiver<Option<GuidanceDecision>> {
        self.guidance_decision_engine.subscribe()
    }

    /// Phase 9E+9F internal Rust seam — never a Tauri event (see `live_share::
    /// LiveShareGuidanceExecutor`'s module docs). Tests subscribe here to observe the executor's own
    /// step-lifecycle record; a future consumer (e.g. richer frontend telemetry) may too.
    pub fn subscribe_guidance_executions(&self) -> watch::Receiver<Option<GuidanceExecution>> {
        self.guidance_executor.subscribe()
    }

    /// Starts a new production Live Share session, unconditionally superseding whatever was
    /// previously active — mirrors `GuidanceRegistry::replace`'s own unconditional-replace
    /// semantics (see the Phase 9A report's "start supersession"/"same-session start" sections for
    /// why this is the deliberately-chosen behavior, not an oversight: it stays consistent with
    /// the exact primitive this controller is built on top of).
    ///
    /// `ready` is the caller-supplied async work that must complete before this session may be
    /// marked `Active` (in production: `GuidanceRegistry::replace(...)` then
    /// `AppLiveShareRuntime::start()` — see `start_live_share_session` below). Generic over any
    /// `Future` specifically so tests can supply a `Barrier`-gated future to deterministically
    /// prove supersession (Required Race 1) without needing to fake `AppLiveShareRuntime`'s own
    /// internals — a *direct* `AppLiveShareRuntime::start()`-based race would actually be
    /// misleading here, since its own `CaptureSourceCoordinator` already serializes concurrent
    /// `start()` calls via an internal lock, which would block *both* sessions rather than let a
    /// second one race ahead of a blocked first.
    ///
    /// `stable_rx` (Phase 9B) is the exact `AppLiveShareRuntime::subscribe_stable_state()`
    /// subscription this session's automatic screen-observation loop will watch; `stable_rx` is
    /// armed atomically with committing this session `Active`, still holding `self.active`'s lock
    /// — this is what closes the race where a second, concurrent `start_session` call for a
    /// *different* session could otherwise install its own observation loop in between this
    /// check and the loop actually starting. Safe to hold the lock across this await:
    /// `LiveShareObservationLoop`'s own currency check is lock-free (see its module docs), so it
    /// never needs `self.active` for anything. `on_infrastructure_failure` is forwarded to the
    /// loop unchanged — see `LiveShareObservationLoop::start`'s own docs on why it must be
    /// `'static`/detached rather than able to call back into this controller from the loop's own
    /// task.
    ///
    /// `perform_visual_context`/`on_planner_infrastructure_failure` (Phase 9C) are forwarded the
    /// same way to `reasoning_planner.start`, armed immediately *after* the observation loop
    /// (consumer after producer), still inside this same atomic block — closing the brief's
    /// required invariant exactly: there is never a window where this session is `Active` but the
    /// reasoning planner isn't running yet. `perform_visual_context` does not need a separate
    /// goal-text parameter here: it is already built by the caller (`start_live_share_session`)
    /// from the exact same `goal` passed into this call.
    ///
    /// `perform_guidance_decision`/`on_engine_infrastructure_failure` (Phase 9D) are forwarded the
    /// same way to `guidance_decision_engine.start`, armed after the reasoning planner (consumer of
    /// its signals), still inside this same atomic block.
    ///
    /// `perform_guidance_execution`/`perform_terminal_guidance`/`on_executor_infrastructure_failure`/
    /// `on_goal_reached`/`on_goal_failed` (Phase 9E+9F) are forwarded the same way to
    /// `guidance_executor.start`, armed **last**, still inside this same atomic block — extending
    /// the same invariant one final subsystem further: there is never a window where this session is
    /// `Active` but the guidance executor isn't running yet.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_session<F, G, GFut, G2, G2Fut, G3, G3Fut, G4, G4Fut, G5, G5Fut, G6, G6Fut>(
        &self,
        session_id: String,
        goal: LiveShareGoal,
        ready: F,
        stable_rx: watch::Receiver<Option<Arc<StableScreenState>>>,
        on_infrastructure_failure: G,
        perform_visual_context: PerformVisualContext,
        on_planner_infrastructure_failure: G2,
        perform_guidance_decision: PerformGuidanceDecision,
        on_engine_infrastructure_failure: G3,
        perform_guidance_execution: PerformGuidanceExecution,
        perform_terminal_guidance: PerformTerminalGuidance,
        on_executor_infrastructure_failure: G4,
        on_goal_reached: G5,
        on_goal_failed: G6,
    ) -> LiveShareSessionSnapshot
    where
        F: std::future::Future<Output = ()>,
        G: FnOnce() -> GFut + Send + 'static,
        GFut: Future<Output = ()> + Send + 'static,
        G2: FnOnce() -> G2Fut + Send + 'static,
        G2Fut: Future<Output = ()> + Send + 'static,
        G3: FnOnce() -> G3Fut + Send + 'static,
        G3Fut: Future<Output = ()> + Send + 'static,
        G4: FnOnce() -> G4Fut + Send + 'static,
        G4Fut: Future<Output = ()> + Send + 'static,
        G5: FnOnce() -> G5Fut + Send + 'static,
        G5Fut: Future<Output = ()> + Send + 'static,
        G6: FnOnce() -> G6Fut + Send + 'static,
        G6Fut: Future<Output = ()> + Send + 'static,
    {
        let generation = self.next_session_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let goal_text = goal.text().to_string();
        let sid_for_result = session_id.clone();

        {
            let mut guard = self.active.lock().await;
            *guard = Some(ActiveLiveShareSession { session_id, goal, status: LiveShareSessionStatus::Starting, current_step: None, last_error_kind: None, generation });
        }

        ready.await;

        let mut guard = self.active.lock().await;
        if let Some(session) = guard.as_mut() {
            if session.generation == generation {
                self.observation_loop.start(sid_for_result.clone(), stable_rx, on_infrastructure_failure).await;
                self.reasoning_planner.start(sid_for_result.clone(), self.observation_loop.subscribe(), perform_visual_context, on_planner_infrastructure_failure).await;
                self.guidance_decision_engine.start(sid_for_result.clone(), self.reasoning_planner.subscribe(), perform_guidance_decision, on_engine_infrastructure_failure).await;
                self.guidance_executor
                    .start(
                        sid_for_result.clone(),
                        self.guidance_decision_engine.subscribe(),
                        perform_guidance_execution,
                        perform_terminal_guidance,
                        on_executor_infrastructure_failure,
                        on_goal_reached,
                        on_goal_failed,
                    )
                    .await;
                debug_assert!(session.status.can_transition_to(LiveShareSessionStatus::Active));
                session.status = LiveShareSessionStatus::Active;
                return session.snapshot();
            }
        }
        // Superseded while `ready` was in flight — this call's own session never became
        // authoritative. `guard` may now hold a completely different session's data (or none), so
        // this call's own final state is reconstructed from what it locally retained rather than
        // re-read from `guard`.
        LiveShareSessionSnapshot { session_id: sid_for_result, goal: goal_text, status: LiveShareSessionStatus::Cancelled, current_step: None, last_error_kind: None }
    }

    /// The explicit, on-demand seam Phase 9C's future planner will eventually call — Phase 9A
    /// never calls this on its own initiative; the instruction and `TargetIntent` are always
    /// supplied by the caller (no AI planning, no automatic invocation, no goal → intent
    /// derivation). Routes through the exact same `perform_visual_guidance_request` every other
    /// visual-guidance caller already uses — no second visual implementation.
    #[allow(clippy::too_many_arguments)]
    pub async fn submit_step(
        &self,
        session_id: &str,
        instruction: String,
        target_intent: TargetIntent,
        runtime: Arc<AppLiveShareRuntime>,
        coordinate_mapper: Arc<CoordinateMapper>,
        overlay: Arc<OverlayManager>,
        routing: VisionRouting,
    ) -> Result<LiveShareSessionSnapshot, LiveShareSessionError> {
        let step_id = allocate_step_id(&self.next_step_id)?;
        let query = target_intent.query().to_string();

        let generation = {
            let mut guard = self.active.lock().await;
            let session = guard.as_mut().ok_or(LiveShareSessionError::NoActiveSession)?;
            if session.session_id != session_id {
                return Err(LiveShareSessionError::WrongSession);
            }
            if session.status != LiveShareSessionStatus::Active {
                return Err(LiveShareSessionError::SessionNotActive);
            }
            session.current_step = Some(LiveShareStep { step_id, instruction, target_intent, status: LiveShareStepStatus::RequestingVisualGuidance });
            session.generation
        };

        let event = perform_visual_guidance_request(runtime, coordinate_mapper, overlay, session_id.to_string(), query, routing).await;

        let mut guard = self.active.lock().await;
        let session = guard.as_mut().ok_or(LiveShareSessionError::Superseded)?;
        if session.session_id != session_id || session.generation != generation {
            return Err(LiveShareSessionError::Superseded);
        }
        if session.status != LiveShareSessionStatus::Active {
            // A concurrent `stop_session`/`complete_session`/`fail_session` committed while this
            // step's visual-guidance call was in flight. Neither of those bumps `generation` (they
            // only ever move a session *forward* toward a terminal state, never install a new
            // incarnation), so the generation check above cannot catch this on its own — this
            // explicit status check is what makes a concurrent stop/complete invalidate an
            // in-flight step's late result rather than silently letting it commit afterwards.
            return Err(LiveShareSessionError::Superseded);
        }
        let current_step = session.current_step.as_mut().ok_or(LiveShareSessionError::Superseded)?;
        if current_step.step_id != step_id {
            // A newer step within the same session superseded this one while we were awaiting —
            // this (older) step's own late result must never overwrite the newer step's state.
            return Err(LiveShareSessionError::Superseded);
        }

        match map_visual_outcome(&event.outcome) {
            StepMapping::Resolved => current_step.status = LiveShareStepStatus::Resolved,
            StepMapping::NoMatch => current_step.status = LiveShareStepStatus::NoMatch,
            StepMapping::Ambiguous => current_step.status = LiveShareStepStatus::Ambiguous,
            StepMapping::Failed(kind) => {
                current_step.status = LiveShareStepStatus::Failed;
                session.last_error_kind = Some(kind);
            }
            StepMapping::Discard => current_step.status = LiveShareStepStatus::Cancelled,
        }
        Ok(session.snapshot())
    }

    /// Shared terminal-transition + cleanup path for `stop_session`/`complete_session`/
    /// `fail_session`. Idempotent: a session already in a terminal state is left untouched (its
    /// existing snapshot is returned unchanged) — a terminal session must never return to
    /// `Active`, and repeated calls must never flip one terminal status into another.
    async fn finish_session(
        &self,
        session_id: &str,
        terminal: LiveShareSessionStatus,
        error_kind: Option<LiveShareStepErrorKind>,
        runtime: Arc<AppLiveShareRuntime>,
        guidance_registry: Arc<GuidanceRegistry>,
        overlay: Arc<OverlayManager>,
    ) -> Option<LiveShareSessionSnapshot> {
        debug_assert!(terminal.is_terminal());

        let generation = {
            let mut guard = self.active.lock().await;
            let session = guard.as_mut()?;
            if session.session_id != session_id {
                return None;
            }
            // Phase 9B/9C/9D/9E: stop consumer-first, i.e. reverse arm order (executor -> engine ->
            // planner -> loop) — each subsystem is downstream of the previous one's signals, so
            // tearing down the final consumer first prevents it from trying to commit new work
            // while an upstream producer is still winding down. All four stops happen while still
            // holding `self.active`'s lock — this closes the window where the session's status is
            // about to move past `Active` but any subsystem (each tracked by its own, separate
            // currency) might otherwise still publish once more. Safe to hold the lock across these
            // awaits for the same reason `start_session` is: all four subsystems' own currency
            // checks are lock-free. Idempotent: a second call for an already-terminal session
            // simply finds nothing to stop. Note this also correctly handles the executor's own
            // detached `on_goal_reached`/`on_goal_failed` calling straight into `complete_session`/
            // `fail_session` (which calls this very function): by the time that detached callback's
            // own `finish_session` call reaches this point, the executor has typically already
            // stopped itself (the terminal decision's own generation naturally ends after
            // publishing), so `guidance_executor.stop_if_session` here is a harmless, idempotent
            // no-op in that path — not a self-join, since `stop_if_session` never awaits its own
            // caller's task.
            self.guidance_executor.stop_if_session(session_id).await;
            self.guidance_decision_engine.stop_if_session(session_id).await;
            self.reasoning_planner.stop_if_session(session_id).await;
            self.observation_loop.stop_if_session(session_id).await;
            if session.status.is_terminal() {
                return Some(session.snapshot());
            }
            // Only the explicit user-stop path passes through the intermediate `Stopping` status
            // — `complete_session`/`fail_session` go straight from `Active` to their own terminal
            // status, matching the Phase 9A brief's own distinct flow diagrams for stop vs.
            // complete.
            if terminal == LiveShareSessionStatus::Cancelled {
                debug_assert!(session.status.can_transition_to(LiveShareSessionStatus::Stopping));
                session.status = LiveShareSessionStatus::Stopping;
            }
            session.generation
        };

        // Cancel any in-flight visual observation for this session on every already-resolved
        // orchestrator (Local and/or Enhanced — mirrors `commands::guidance::stop_guidance`'s own
        // Phase 8C.6 fix), then hide the overlay, then tear down the shared `GuidanceRegistry`
        // session and the Live Share observation chain (`AppLiveShareRuntime::stop` — Phase 9A.5
        // fix: `finish_session` previously never called this at all, silently leaving frontmost-
        // app tracking/capture/screen-state running forever after a Live Share session ended, the
        // one piece of `stop_guidance`'s own teardown this path was missing) — but only if the
        // registry still belongs to us. A late/unrelated session must never be stopped, and a
        // newer session's still-running runtime must never be torn down, by a stale
        // `finish_session` call (see the Phase 9A.5 report's stop-race coverage).
        for orchestrator in runtime.peek_visual_guidance() {
            orchestrator.cancel_session(session_id).await;
        }
        overlay.cancel_session(session_id).await;
        if guidance_registry.current().await.is_some_and(|s| s.session_id == session_id) {
            runtime.stop().await;
            guidance_registry.stop().await;
        }

        let mut guard = self.active.lock().await;
        let session = guard.as_mut()?;
        if session.session_id != session_id || session.generation != generation {
            // Superseded by a newer session while cleanup was in flight — that newer session owns
            // the controller's state now; this call must not touch it.
            return None;
        }
        if session.status.is_terminal() {
            // A concurrent duplicate finish_session call already committed a terminal status
            // first — never overwrite one terminal status with another.
            return Some(session.snapshot());
        }
        debug_assert!(session.status.can_transition_to(terminal));
        session.status = terminal;
        if error_kind.is_some() {
            session.last_error_kind = error_kind;
        }
        Some(session.snapshot())
    }

    /// User-initiated stop — always commits to `Cancelled` (the only "reason" this specific call
    /// ever represents; `complete_session` is the separate, explicit "the task finished
    /// successfully" path). Idempotent — see `finish_session`.
    pub async fn stop_session(
        &self,
        session_id: &str,
        runtime: Arc<AppLiveShareRuntime>,
        guidance_registry: Arc<GuidanceRegistry>,
        overlay: Arc<OverlayManager>,
    ) -> Option<LiveShareSessionSnapshot> {
        self.finish_session(session_id, LiveShareSessionStatus::Cancelled, None, runtime, guidance_registry, overlay).await
    }

    /// Explicit, caller-decided completion — Phase 9A never decides *when* a task is complete on
    /// its own; a caller (a human action today, Phase 9C's planner eventually) calls this.
    pub async fn complete_session(
        &self,
        session_id: &str,
        runtime: Arc<AppLiveShareRuntime>,
        guidance_registry: Arc<GuidanceRegistry>,
        overlay: Arc<OverlayManager>,
    ) -> Option<LiveShareSessionSnapshot> {
        self.finish_session(session_id, LiveShareSessionStatus::Completed, None, runtime, guidance_registry, overlay).await
    }

    /// The narrowest internal mechanism to transition a session to `Failed`, storing only a safe,
    /// machine-readable `LiveShareStepErrorKind` — never an arbitrary provider `Display` string
    /// that could carry semantic screen content.
    pub async fn fail_session(
        &self,
        session_id: &str,
        error_kind: LiveShareStepErrorKind,
        runtime: Arc<AppLiveShareRuntime>,
        guidance_registry: Arc<GuidanceRegistry>,
        overlay: Arc<OverlayManager>,
    ) -> Option<LiveShareSessionSnapshot> {
        self.finish_session(session_id, LiveShareSessionStatus::Failed, Some(error_kind), runtime, guidance_registry, overlay).await
    }
}

impl Default for LiveShareSessionController {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================================
// Tauri adapter layer
// ============================================================================================

pub struct LiveShareSessionControllerState(pub Arc<LiveShareSessionController>);

pub const LIVE_SHARE_SESSION_EVENT: &str = "live-share:session";

/// Starts a production Live Share session — the real, user-visible entry point; called from the
/// real frontend (`guidanceStore.ts`'s `confirmSession`), which already generates a session id and
/// collects a goal exactly as `start_guidance` always has.
///
/// `pid`/`window_title` are used to build the `GuidanceTarget` every automatic subsystem's closure
/// reads from (fresh, per cycle — never memoized). Unlike `start_guidance`, this command's `ready`
/// future (Phase 9E) installs `commands::guidance::establish_live_share_guidance_identity` — the
/// `GuidanceRegistry` identity/stop-flag bookkeeping *without* the old `run_guidance_loop`'s own
/// poll-based decision-making + speech, since the 9B-9E pipeline below is now the sole automatic
/// guidance brain for Live Share (see this file's own module docs for why running both would
/// produce two competing voices). This is the *only* place `start_live_share_session` establishes a
/// session — never a second, competing establishment.
#[tauri::command]
pub async fn start_live_share_session(
    app: AppHandle,
    controller: State<'_, LiveShareSessionControllerState>,
    live_share_state: State<'_, LiveShareState>,
    guidance_state: State<'_, crate::commands::guidance::GuidanceState>,
    ollama_client: State<'_, OllamaClientState>,
    session_id: String,
    goal: String,
    pid: Option<i32>,
    window_title: Option<String>,
) -> Result<LiveShareSessionSnapshot, String> {
    let goal = LiveShareGoal::new(goal).map_err(|e| e.to_string())?;
    let target = match (pid, window_title) {
        (Some(pid), Some(window_title)) => GuidanceTarget::Window { pid, window_title },
        _ => GuidanceTarget::FullScreen,
    };
    // Cloned before `target` is moved into the Phase 9D closure below — the Phase 9E closures need
    // their own independent copy too, but they only ever need the coordinate_mapper/overlay
    // pipeline (target text comes from the LLM's own `Guide.target`, not this session-wide target),
    // so only one extra clone is needed here.
    let target_for_decision = target.clone();
    let registry = guidance_state.0.clone();
    let runtime = live_share_state.runtime.clone();
    let coordinate_mapper = live_share_state.coordinate_mapper.clone();
    let overlay = live_share_state.overlay.clone();
    let ready = establish_live_share_guidance_identity(registry.clone(), runtime.clone(), session_id.clone());

    // Phase 9B: the exact subscription the automatic screen-observation loop will watch (the
    // same `ScreenStateDetector` the cheap observation chain itself feeds — never a second
    // detector).
    let stable_rx = runtime.subscribe_stable_state();

    // Phase 9C: the injected per-cycle visual-context operation — reuses the session's own goal
    // text as the automatic search query (no new target-intent derivation), reads `VisionRouting`
    // fresh from SQLite on *every* cycle (Phase 8C.6's own "read fresh for every visual request"
    // principle — never memoized here), and calls `LiveShareOrchestrator::observe` *directly*
    // (never `perform_visual_guidance_request`) so an automatic cycle can never show an overlay —
    // `observe()` itself never touches `CoordinateMapper`/`OverlayManager` (confirmed by the
    // Phase 9C audit). `VisionRouting`/`DbState`/`TargetIntent`/`LiveShareOrchestrator` are named
    // only here, in the command layer — `live_share::LiveShareReasoningPlanner` itself never
    // depends on any of them (see that module's own docs).
    let target_intent = TargetIntent::new(goal.text()).map_err(|e| e.to_string())?;
    let runtime_for_cycle = runtime.clone();
    let app_for_cycle = app.clone();
    let session_id_for_cycle = session_id.clone();
    let perform_visual_context: PerformVisualContext = Arc::new(move || {
        let runtime = runtime_for_cycle.clone();
        let app = app_for_cycle.clone();
        let session_id = session_id_for_cycle.clone();
        let target_intent = target_intent.clone();
        Box::pin(async move {
            let orchestrator = {
                // `State`'s own borrow is dropped before the `.await` below (it is not `Send`) —
                // `current_vision_routing` itself is synchronous, so this scope closes cleanly.
                let db = app.state::<crate::db::DbState>();
                match current_vision_routing(&db).ok() {
                    Some(VisionRouting::Local) => runtime.resolve_visual_guidance().await,
                    Some(VisionRouting::Enhanced { api_key: Some(key) }) => runtime.resolve_visual_guidance_enhanced(&key).await,
                    _ => None,
                }
            };
            let Some(orchestrator) = orchestrator else {
                return Err(VisualContextFailure::Failed);
            };
            match orchestrator.observe(VisualGuidanceRequest { session_id, target_intent }).await {
                // Any resolution outcome (Resolved/NoMatch/Ambiguous) counts as the cycle having
                // completed — Phase 9C does not yet act differently on which one occurred (see
                // `ReasoningCycleStatus`'s own docs).
                Ok(VisualGuidanceOutcome::Resolved { .. } | VisualGuidanceOutcome::NoMatch { .. } | VisualGuidanceOutcome::Ambiguous { .. }) => Ok(()),
                // Phase 9F.S1: a capture-source generation change mid-flight (e.g. the user
                // switched applications) is expected, transient currency loss — never a genuine
                // per-cycle error, and never escalated. Every other `observe()` error is a real
                // failure.
                Err(LiveShareError::CaptureGenerationChanged { .. }) => Err(VisualContextFailure::Superseded),
                Err(_) => Err(VisualContextFailure::Failed),
            }
        })
    });

    // Phase 9D: the injected per-cycle guidance-decision operation — reads the current target's
    // AX summary fresh via `guidance::read_target` (the same LLM-ready flat accessibility-tree
    // text `guidance::run_guidance_loop` itself feeds to Ollama; reused rather than re-plumbed
    // through the `live_share::` pipeline, whose `ReasoningCycle`/`ResolvedTarget` are
    // deliberately privacy-scoped to carry no AX text at all), builds a 5-way-decision prompt from
    // the session's own goal text + that fresh summary + the previous instruction the engine
    // itself threads in, and calls the real `ollama::generate` — the same LLM call
    // `guidance::run_guidance_loop` already makes, never a placeholder. `GuidanceTarget`/
    // `read_target`/`ollama`/`DEFAULT_MODEL` are named only here, in the command layer —
    // `live_share::LiveShareGuidanceDecisionEngine` itself never depends on any of them (see that
    // module's own docs).
    let ollama_client_for_decision = ollama_client.0.clone();
    let goal_text_for_decision = goal.text().to_string();
    let perform_guidance_decision: PerformGuidanceDecision = Arc::new(move |previous_instruction| {
        let client = ollama_client_for_decision.clone();
        let target = target_for_decision.clone();
        let goal_text = goal_text_for_decision.clone();
        Box::pin(async move {
            let (_label, summary) = match read_target(&target) {
                Ok(v) => v,
                Err(_) => {
                    eprintln!("live share decision failed stage=ax_read");
                    return Err(());
                }
            };
            let previous = previous_instruction.unwrap_or_default();
            let prompt = format!(
                "You are silently supervising a user working toward a goal on their computer screen. \
                 Goal: \"{goal_text}\". Previous instruction you gave (may be empty): \"{previous}\". \
                 Current visible UI, one element per line (macOS accessibility tree):\n{summary}\n\n\
                 Decide the single next action. Reply with ONLY strict JSON, no other text: \
                 {{\"decision\": \"ignore\" | \"wait\" | \"guide\" | \"complete\" | \"fail\", \
                 \"target\": \"<UI element to point at, only for guide else empty>\", \
                 \"instruction\": \"<one short second-person sentence, only for guide else empty>\"}}"
            );
            let raw = match ollama::generate(&client, DEFAULT_MODEL, &prompt).await {
                Ok(v) => v,
                Err(_) => {
                    eprintln!("live share decision failed stage=ollama_generate model={DEFAULT_MODEL}");
                    return Err(());
                }
            };
            match extract_guidance(&raw) {
                Some(outcome) => Ok(outcome),
                None => {
                    eprintln!("live share decision failed stage=json_parse raw_len={}", raw.len());
                    Err(())
                }
            }
        })
    });

    // Phase 9E: the injected per-decision guidance-execution operation — resolves the LLM's chosen
    // `target` text fresh through the existing `perform_visual_guidance_request` pipeline (the same
    // resolve -> coordinate-map -> overlay path `submit_step` already uses; never a duplicate
    // implementation), reading `VisionRouting` fresh from SQLite on every call. On any resolution
    // outcome (Resolved/NoMatch/Ambiguous — mirrors 9C's own "any resolution counts as completed"
    // precedent) it also speaks the instruction exactly once and emits the existing `guidance:step`
    // event (reused verbatim — the frontend needs zero changes). A genuine error (vision
    // unavailable, AX failed, session no longer current, geometry failed) speaks nothing and
    // returns `Err(())`, a non-fatal per-decision failure.
    let runtime_for_execution = runtime.clone();
    let coordinate_mapper_for_execution = coordinate_mapper.clone();
    let overlay_for_execution = overlay.clone();
    let app_for_execution = app.clone();
    let session_id_for_execution = session_id.clone();
    let perform_guidance_execution: PerformGuidanceExecution = Arc::new(move |request: GuidanceExecutionRequest| {
        let runtime = runtime_for_execution.clone();
        let coordinate_mapper = coordinate_mapper_for_execution.clone();
        let overlay = overlay_for_execution.clone();
        let app = app_for_execution.clone();
        let session_id = session_id_for_execution.clone();
        Box::pin(async move {
            let routing = {
                let db = app.state::<crate::db::DbState>();
                current_vision_routing(&db)
            };
            let Ok(routing) = routing else {
                return Err(());
            };
            let event = perform_visual_guidance_request(runtime, coordinate_mapper, overlay, session_id.clone(), request.target.clone(), routing).await;
            let outcome: Result<ExecutionOutcome, ()> = match event.outcome {
                VisualGuidanceEventOutcome::Resolved { overlay_presented, .. } => Ok(ExecutionOutcome::Resolved { overlay_presented }),
                VisualGuidanceEventOutcome::NoMatch { .. } => Ok(ExecutionOutcome::NoMatch),
                VisualGuidanceEventOutcome::Ambiguous { .. } => Ok(ExecutionOutcome::Ambiguous),
                VisualGuidanceEventOutcome::Error { .. } => Err(()),
            };
            if outcome.is_ok() {
                let speech_state = app.state::<SpeechState>();
                let _ = speak_now(&speech_state, &request.instruction);
                let _ = app.emit(
                    "guidance:step",
                    GuidanceStepPayload { session_id: session_id.clone(), say: request.instruction.clone(), hint: request.target.clone(), status: "guide".to_string(), target_label: request.target.clone() },
                );
            }
            outcome
        })
    });

    // Phase 9E: the injected terminal-decision operation — clears the overlay as its own first
    // action (never waits for the eventual session teardown to get to it), speaks a templated
    // completion/failure message built from the session's own goal text (`GuidanceOutcome::Complete`/
    // `Fail` carry no LLM message text — see this phase's plan for why that's a deliberate,
    // unmodified-9D choice), and emits the existing `guidance:step` event with
    // `status: "task_complete"`/`"error"`.
    let overlay_for_terminal = overlay.clone();
    let app_for_terminal = app.clone();
    let session_id_for_terminal = session_id.clone();
    let goal_text_for_terminal = goal.text().to_string();
    let perform_terminal_guidance: PerformTerminalGuidance = Arc::new(move |kind: TerminalKind| {
        let overlay = overlay_for_terminal.clone();
        let app = app_for_terminal.clone();
        let session_id = session_id_for_terminal.clone();
        let goal_text = goal_text_for_terminal.clone();
        Box::pin(async move {
            overlay.cancel_session(&session_id).await;
            let (say, status) = match kind {
                TerminalKind::GoalComplete => (format!("Done — you've reached {goal_text}."), "task_complete"),
                TerminalKind::GoalFailed => (format!("I wasn't able to help you {goal_text}. Let's try a different approach."), "error"),
            };
            let speech_state = app.state::<SpeechState>();
            let _ = speak_now(&speech_state, &say);
            let _ = app.emit("guidance:step", GuidanceStepPayload { session_id: session_id.clone(), say, hint: String::new(), status: status.to_string(), target_label: String::new() });
        })
    });

    // The narrow, detached escalation paths for a genuinely unexpected infrastructure failure in
    // any of the four subsystems (never ordinary cancellation or a per-cycle/per-decision
    // `PerformVisualContext`/`PerformGuidanceDecision`/`PerformGuidanceExecution` failure) — see
    // `LiveShareSessionController::start_session`'s own docs on why these closures must be free to
    // call back into `fail_session`/`complete_session` without risking a self-join deadlock.
    let controller_for_executor_failure = controller.0.clone();
    let app_for_executor_failure = app.clone();
    let runtime_for_executor_failure = runtime.clone();
    let registry_for_executor_failure = registry.clone();
    let overlay_for_executor_failure = live_share_state.overlay.clone();
    let session_id_for_executor_failure = session_id.clone();
    let on_executor_infrastructure_failure = move || async move {
        let snapshot = controller_for_executor_failure
            .fail_session(&session_id_for_executor_failure, LiveShareStepErrorKind::GuidanceExecutorFailed, runtime_for_executor_failure, registry_for_executor_failure, overlay_for_executor_failure)
            .await;
        if let Some(snapshot) = snapshot {
            let _ = app_for_executor_failure.emit(LIVE_SHARE_SESSION_EVENT, &snapshot);
        }
    };

    // Phase 9E+9F: closes the loop — a `Complete`/`Fail` decision, once actually presented (overlay
    // cleared, message spoken), calls straight back into `complete_session`/`fail_session`, which is
    // what actually stops all four automatic subsystems. Detached for the same self-join-deadlock
    // reason as every other escalation closure here.
    let controller_for_goal_reached = controller.0.clone();
    let app_for_goal_reached = app.clone();
    let runtime_for_goal_reached = runtime.clone();
    let registry_for_goal_reached = registry.clone();
    let overlay_for_goal_reached = live_share_state.overlay.clone();
    let session_id_for_goal_reached = session_id.clone();
    let on_goal_reached = move || async move {
        let snapshot = controller_for_goal_reached.complete_session(&session_id_for_goal_reached, runtime_for_goal_reached, registry_for_goal_reached, overlay_for_goal_reached).await;
        if let Some(snapshot) = snapshot {
            let _ = app_for_goal_reached.emit(LIVE_SHARE_SESSION_EVENT, &snapshot);
        }
    };

    let controller_for_goal_failed = controller.0.clone();
    let app_for_goal_failed = app.clone();
    let runtime_for_goal_failed = runtime.clone();
    let registry_for_goal_failed = registry.clone();
    let overlay_for_goal_failed = live_share_state.overlay.clone();
    let session_id_for_goal_failed = session_id.clone();
    let on_goal_failed = move || async move {
        let snapshot = controller_for_goal_failed
            .fail_session(&session_id_for_goal_failed, LiveShareStepErrorKind::GoalUnreachable, runtime_for_goal_failed, registry_for_goal_failed, overlay_for_goal_failed)
            .await;
        if let Some(snapshot) = snapshot {
            let _ = app_for_goal_failed.emit(LIVE_SHARE_SESSION_EVENT, &snapshot);
        }
    };
    let controller_for_engine_failure = controller.0.clone();
    let app_for_engine_failure = app.clone();
    let runtime_for_engine_failure = runtime.clone();
    let registry_for_engine_failure = registry.clone();
    let overlay_for_engine_failure = live_share_state.overlay.clone();
    let session_id_for_engine_failure = session_id.clone();
    let on_engine_infrastructure_failure = move || async move {
        let snapshot = controller_for_engine_failure
            .fail_session(&session_id_for_engine_failure, LiveShareStepErrorKind::GuidanceDecisionEngineFailed, runtime_for_engine_failure, registry_for_engine_failure, overlay_for_engine_failure)
            .await;
        if let Some(snapshot) = snapshot {
            let _ = app_for_engine_failure.emit(LIVE_SHARE_SESSION_EVENT, &snapshot);
        }
    };
    let controller_for_planner_failure = controller.0.clone();
    let app_for_planner_failure = app.clone();
    let runtime_for_planner_failure = runtime.clone();
    let registry_for_planner_failure = registry.clone();
    let overlay_for_planner_failure = live_share_state.overlay.clone();
    let session_id_for_planner_failure = session_id.clone();
    let on_planner_infrastructure_failure = move || async move {
        let snapshot = controller_for_planner_failure
            .fail_session(&session_id_for_planner_failure, LiveShareStepErrorKind::ScreenReasoningPlannerFailed, runtime_for_planner_failure, registry_for_planner_failure, overlay_for_planner_failure)
            .await;
        if let Some(snapshot) = snapshot {
            let _ = app_for_planner_failure.emit(LIVE_SHARE_SESSION_EVENT, &snapshot);
        }
    };

    let controller_for_failure = controller.0.clone();
    let app_for_failure = app.clone();
    let overlay_for_failure = live_share_state.overlay.clone();
    let session_id_for_failure = session_id.clone();
    let on_infrastructure_failure = move || async move {
        let snapshot = controller_for_failure.fail_session(&session_id_for_failure, LiveShareStepErrorKind::ScreenObservationLoopFailed, runtime, registry, overlay_for_failure).await;
        if let Some(snapshot) = snapshot {
            let _ = app_for_failure.emit(LIVE_SHARE_SESSION_EVENT, &snapshot);
        }
    };

    let snapshot = controller
        .0
        .start_session(
            session_id,
            goal,
            ready,
            stable_rx,
            on_infrastructure_failure,
            perform_visual_context,
            on_planner_infrastructure_failure,
            perform_guidance_decision,
            on_engine_infrastructure_failure,
            perform_guidance_execution,
            perform_terminal_guidance,
            on_executor_infrastructure_failure,
            on_goal_reached,
            on_goal_failed,
        )
        .await;
    let _ = app.emit(LIVE_SHARE_SESSION_EVENT, &snapshot);
    Ok(snapshot)
}

/// Cheap pre-flight: does the local Ollama have a vision-capable model installed? Live Share's
/// automatic pipeline (Phase 9C visual context) cannot make progress without one, so the frontend
/// gates session start on this to avoid opening the LIVE bar for a session that would silently
/// never produce guidance.
#[tauri::command]
pub async fn live_share_vision_ready(ollama_client: State<'_, OllamaClientState>) -> Result<bool, String> {
    Ok(ollama::find_vision_capable_model(&ollama_client.0).await.is_some())
}

#[tauri::command]
pub async fn get_live_share_session(controller: State<'_, LiveShareSessionControllerState>) -> Result<Option<LiveShareSessionSnapshot>, String> {
    Ok(controller.0.snapshot().await)
}

#[tauri::command]
pub async fn stop_live_share_session(
    app: AppHandle,
    controller: State<'_, LiveShareSessionControllerState>,
    live_share_state: State<'_, LiveShareState>,
    guidance_state: State<'_, crate::commands::guidance::GuidanceState>,
    session_id: String,
) -> Result<Option<LiveShareSessionSnapshot>, String> {
    let snapshot = controller.0.stop_session(&session_id, live_share_state.runtime.clone(), guidance_state.0.clone(), live_share_state.overlay.clone()).await;
    if let Some(snapshot) = &snapshot {
        let _ = app.emit(LIVE_SHARE_SESSION_EVENT, snapshot);
    }
    Ok(snapshot)
}

#[tauri::command]
pub async fn complete_live_share_session(
    app: AppHandle,
    controller: State<'_, LiveShareSessionControllerState>,
    live_share_state: State<'_, LiveShareState>,
    guidance_state: State<'_, crate::commands::guidance::GuidanceState>,
    session_id: String,
) -> Result<Option<LiveShareSessionSnapshot>, String> {
    let snapshot = controller.0.complete_session(&session_id, live_share_state.runtime.clone(), guidance_state.0.clone(), live_share_state.overlay.clone()).await;
    if let Some(snapshot) = &snapshot {
        let _ = app.emit(LIVE_SHARE_SESSION_EVENT, snapshot);
    }
    Ok(snapshot)
}

// ---- TEMPORARY Phase 9A manual verification scaffolding ----
// Mirrors debug_start_overlay_session/debug_stop_overlay_session's own precedent: a narrow,
// clearly-named debug-only seam so `submit_step` (not otherwise frontend-reachable in Phase 9A —
// Phase 9C's planner is the intended real caller) can be exercised end-to-end from the existing
// DebugOverlayPanel or a manual `invoke()` call, without making the user manually enter a target
// intent in any *production* UI.
#[cfg(debug_assertions)]
#[tauri::command]
pub async fn debug_submit_live_share_step(
    app: AppHandle,
    controller: State<'_, LiveShareSessionControllerState>,
    live_share_state: State<'_, LiveShareState>,
    db: State<'_, crate::db::DbState>,
    session_id: String,
    instruction: String,
    target_intent: String,
) -> Result<LiveShareSessionSnapshot, String> {
    let intent = TargetIntent::new(target_intent).map_err(|e| e.to_string())?;
    let routing = current_vision_routing(&db)?;
    let snapshot = controller
        .0
        .submit_step(&session_id, instruction, intent, live_share_state.runtime.clone(), live_share_state.coordinate_mapper.clone(), live_share_state.overlay.clone(), routing)
        .await
        .map_err(|e| e.to_string())?;
    let _ = app.emit(LIVE_SHARE_SESSION_EVENT, &snapshot);
    Ok(snapshot)
}

// ============================================================================================
// Tests
// ============================================================================================

/// Reuses `commands::live_share::full_chain_tests`'s existing real-chain harness (real
/// `GuidanceRegistry`/`CaptureManager`/`ScreenStateDetector`/`CaptureSourceCoordinator`/
/// `VisionPipeline`/`TargetResolver`, only the capture backend/frontmost-app tracker/capture-
/// source resolver/vision provider/AX snapshot provider faked) rather than building a second,
/// parallel test double stack — the exact "reuse existing coverage" instruction Phase 9A's own
/// brief calls for. Only a minimal recording `NativeOverlayBackend` is added here, because the
/// existing one in `full_chain_tests` is module-private and this module cannot name its type.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::live_share::full_chain_tests::{build_dual_harness, build_harness, developer_mode_nodes, wait_until, FakeAxProvider, FakeVisionProvider};
    use crate::live_share::SourceTrackingStatus;
    use crate::overlay::{NativeHighlightRequest, NativeOverlayBackend, NativeOverlayError, OverlayConfig, OverlayManager};
    use crate::platform::{BoundingBox, UiNode};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::AtomicU64;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;
    use tokio::sync::{Barrier, Notify};

    // ---- minimal recording overlay backend: this module only needs show/hide call counts and
    // an optional forced native-show failure (to prove `overlay_presented: false` is treated as a
    // step failure, not a success) — nothing about rendering itself, which `overlay::manager`'s
    // own suite already covers exhaustively. ----
    struct TestOverlayBackend {
        show_count: AtomicU64,
        hide_count: AtomicU64,
        fail_show: bool,
    }
    impl TestOverlayBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self { show_count: AtomicU64::new(0), hide_count: AtomicU64::new(0), fail_show: false })
        }
        fn new_failing() -> Arc<Self> {
            Arc::new(Self { show_count: AtomicU64::new(0), hide_count: AtomicU64::new(0), fail_show: true })
        }
        fn show_count(&self) -> u64 {
            self.show_count.load(Ordering::SeqCst)
        }
        fn hide_count(&self) -> u64 {
            self.hide_count.load(Ordering::SeqCst)
        }
    }
    impl NativeOverlayBackend for TestOverlayBackend {
        fn show_highlight(&self, _request: NativeHighlightRequest) -> Pin<Box<dyn Future<Output = Result<(), NativeOverlayError>> + Send + '_>> {
            Box::pin(async move {
                self.show_count.fetch_add(1, Ordering::SeqCst);
                if self.fail_show {
                    return Err(NativeOverlayError::WindowCreationFailed);
                }
                Ok(())
            })
        }
        fn hide(&self, _generation: u64) -> Pin<Box<dyn Future<Output = Result<(), NativeOverlayError>> + Send + '_>> {
            Box::pin(async move {
                self.hide_count.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }
    fn test_overlay(backend: Arc<TestOverlayBackend>) -> Arc<OverlayManager> {
        let config = OverlayConfig::new(6.0, 10.0, 3.0, Duration::from_secs(30), Duration::from_millis(1), 0, Duration::from_millis(1)).unwrap();
        Arc::new(OverlayManager::new(backend, config))
    }

    fn goal(text: &str) -> LiveShareGoal {
        LiveShareGoal::new(text).unwrap()
    }

    /// Test-only no-op for `start_session`'s `on_infrastructure_failure` parameter, for tests
    /// that don't care about Phase 9B's failure-escalation path.
    fn noop_failure() -> impl Future<Output = ()> + Send + 'static {
        async {}
    }

    /// A `stable_rx` with no real `ScreenStateDetector` behind it, for tests that only care about
    /// `LiveShareSessionController`'s own lifecycle/currency logic, not Phase 9B's observation
    /// loop itself (which has its own dedicated, isolated test suite in
    /// `live_share::observation_loop`).
    fn no_stable_rx() -> watch::Receiver<Option<Arc<StableScreenState>>> {
        watch::channel(None).1
    }

    /// A `PerformVisualContext` that never touches vision/AX — for tests that only care about
    /// `LiveShareSessionController`'s own lifecycle/currency logic, not Phase 9C's reasoning
    /// planner itself (which has its own dedicated, isolated test suite in
    /// `live_share::reasoning_planner`).
    fn noop_visual_context() -> PerformVisualContext {
        Arc::new(|| Box::pin(async { Err(VisualContextFailure::Failed) }))
    }

    /// A `PerformGuidanceDecision` that never touches an LLM/AX — for tests that only care about
    /// `LiveShareSessionController`'s own lifecycle/currency logic, not Phase 9D's guidance
    /// decision engine itself (which has its own dedicated, isolated test suite in
    /// `live_share::guidance_decision_engine`).
    fn noop_guidance_decision() -> PerformGuidanceDecision {
        Arc::new(|_previous| Box::pin(async { Err(()) }))
    }

    /// Returns a fixed outcome immediately — used by the new Phase 9D end-to-end controller test.
    fn canned_guidance_decision(outcome: GuidanceOutcome) -> PerformGuidanceDecision {
        Arc::new(move |_previous| {
            let outcome = outcome.clone();
            Box::pin(async move { Ok(outcome) })
        })
    }

    /// A `PerformGuidanceExecution` that never touches vision/AX/overlay/voice — for tests that
    /// only care about `LiveShareSessionController`'s own lifecycle/currency logic, not Phase 9E's
    /// executor itself (which has its own dedicated, isolated test suite in
    /// `live_share::guidance_executor`).
    fn noop_guidance_execution() -> PerformGuidanceExecution {
        Arc::new(|_request| Box::pin(async { Err(()) }))
    }

    /// A `PerformTerminalGuidance` that never touches overlay/voice.
    fn noop_terminal_guidance() -> PerformTerminalGuidance {
        Arc::new(|_kind| Box::pin(async {}))
    }

    /// Test-only stand-in for production's `ready` future (`establish_production_guidance_session`
    /// in `commands::guidance`, the same helper `start_guidance` and `start_live_share_session`
    /// both call as of Phase 9A.5): a real `AppHandle`/Ollama server aren't available in a plain
    /// `#[tokio::test]`, so this mirrors `debug_start_overlay_session`'s own precedent — install
    /// `GuidanceRegistry`'s single-session identity/cancellation-flag infrastructure via a silent
    /// stub loop, then start the cheap, always-on observation chain. `LiveShareSessionController`
    /// itself is fully decoupled from what `ready` actually does (see `start_session`'s own generic
    /// `F: Future` parameter), so exercising the controller's own lifecycle/currency logic against
    /// this stub is exactly as strong a proof as exercising it against the real voice loop would
    /// be; the real loop's own wiring is instead proven directly by inspecting
    /// `establish_production_guidance_session`'s single shared call site.
    async fn test_stub_ready(registry: Arc<GuidanceRegistry>, runtime: Arc<AppLiveShareRuntime>, session_id: String) {
        registry
            .replace(session_id, |session| {
                tauri::async_runtime::spawn(async move {
                    while !session.stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                })
            })
            .await;
        runtime.start().await;
    }

    /// Installs a controller-Active session against a real `Harness`'s runtime/registry, using
    /// `test_stub_ready` in place of production's real voice-loop-establishing `ready` future.
    async fn started_controller(h: &crate::commands::live_share::full_chain_tests::Harness, session_id: &str) -> LiveShareSessionController {
        let controller = LiveShareSessionController::new();
        let ready = test_stub_ready(h.registry.clone(), h.runtime.clone(), session_id.to_string());
        let snap = controller.start_session(session_id.to_string(), goal("find developer mode"), ready, h.runtime.subscribe_stable_state(), noop_failure, noop_visual_context(), noop_failure, noop_guidance_decision(), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await;
        assert_eq!(snap.status, LiveShareSessionStatus::Active);
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;
        controller
    }

    // ============================================================================================
    // Goal validation (acceptance 1-4)
    // ============================================================================================

    #[test]
    fn goal_rejects_empty_string() {
        assert!(matches!(LiveShareGoal::new(""), Err(LiveShareSessionError::InvalidGoal(_))));
    }

    #[test]
    fn goal_rejects_whitespace_only() {
        assert!(matches!(LiveShareGoal::new("   \n\t  "), Err(LiveShareSessionError::InvalidGoal(_))));
    }

    #[test]
    fn goal_rejects_overlong_text() {
        let text = "a".repeat(LiveShareGoal::MAX_LEN + 1);
        assert!(matches!(LiveShareGoal::new(text), Err(LiveShareSessionError::InvalidGoal(_))));
    }

    #[test]
    fn goal_preserves_trimmed_text() {
        let g = LiveShareGoal::new("  Help me find Display Settings  ").unwrap();
        assert_eq!(g.text(), "Help me find Display Settings");
    }

    // ============================================================================================
    // start_session lifecycle (acceptance 5-11)
    // ============================================================================================

    #[tokio::test]
    async fn start_session_is_starting_before_ready_resolves_then_active() {
        let controller = Arc::new(LiveShareSessionController::new());
        let started = Arc::new(Notify::new());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let started2 = started.clone();
        let ready = async move {
            started2.notify_one();
            let _ = rx.await;
        };
        let ctrl = controller.clone();
        let handle = tokio::spawn(async move { ctrl.start_session("s1".into(), goal("g"), ready, no_stable_rx(), noop_failure, noop_visual_context(), noop_failure, noop_guidance_decision(), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await });

        started.notified().await;
        let mid = controller.snapshot().await.unwrap();
        assert_eq!(mid.status, LiveShareSessionStatus::Starting, "session must be Starting while `ready` is still in flight");
        assert!(mid.current_step.is_none());

        tx.send(()).unwrap();
        let final_snap = handle.await.unwrap();
        assert_eq!(final_snap.status, LiveShareSessionStatus::Active);
        assert_eq!(controller.snapshot().await.unwrap().status, LiveShareSessionStatus::Active);
    }

    /// Required Race 1: Session A start blocks, Session B starts and becomes active, A resumes —
    /// A must not overwrite B. Deterministic via `Notify` (ordering) + `Barrier` (release), no sleeps.
    #[tokio::test]
    async fn start_session_b_supersedes_in_flight_start_session_a() {
        let controller = Arc::new(LiveShareSessionController::new());
        let barrier = Arc::new(Barrier::new(2));
        let started = Arc::new(Notify::new());

        let started_a = started.clone();
        let barrier_a = barrier.clone();
        let ready_a = async move {
            started_a.notify_one();
            barrier_a.wait().await;
        };
        let ctrl_a = controller.clone();
        let handle_a = tokio::spawn(async move { ctrl_a.start_session("session-a".into(), goal("goal a"), ready_a, no_stable_rx(), noop_failure, noop_visual_context(), noop_failure, noop_guidance_decision(), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await });

        // Guarantees Session A has already installed `Starting` (which unconditionally happens
        // before `ready.await` inside `start_session`) before Session B starts below.
        started.notified().await;

        let snap_b = controller.start_session("session-b".into(), goal("goal b"), async {}, no_stable_rx(), noop_failure, noop_visual_context(), noop_failure, noop_guidance_decision(), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await;
        assert_eq!(snap_b.status, LiveShareSessionStatus::Active);
        assert_eq!(snap_b.session_id, "session-b");

        barrier.wait().await; // release A
        let snap_a = handle_a.await.unwrap();
        assert_eq!(snap_a.status, LiveShareSessionStatus::Cancelled, "a superseded start must resolve to Cancelled, not Active");
        assert_eq!(snap_a.session_id, "session-a");

        let final_snap = controller.snapshot().await.unwrap();
        assert_eq!(final_snap.session_id, "session-b", "A must not overwrite B");
        assert_eq!(final_snap.status, LiveShareSessionStatus::Active);
    }

    #[tokio::test]
    async fn repeated_start_with_same_session_id_installs_a_fresh_incarnation() {
        let controller = LiveShareSessionController::new();
        controller.start_session("s1".into(), goal("first goal"), async {}, no_stable_rx(), noop_failure, noop_visual_context(), noop_failure, noop_guidance_decision(), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await;
        let snap = controller.start_session("s1".into(), goal("second goal"), async {}, no_stable_rx(), noop_failure, noop_visual_context(), noop_failure, noop_guidance_decision(), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await;
        assert_eq!(snap.status, LiveShareSessionStatus::Active);
        assert_eq!(snap.goal, "second goal");
        assert!(snap.current_step.is_none(), "restarting the same session_id must not carry over stale step state");
    }

    // ============================================================================================
    // Step id allocation (acceptance 12-13)
    // ============================================================================================

    #[test]
    fn allocate_step_id_is_monotonic() {
        let counter = AtomicU64::new(0);
        let a = allocate_step_id(&counter).unwrap();
        let b = allocate_step_id(&counter).unwrap();
        let c = allocate_step_id(&counter).unwrap();
        assert!(a < b && b < c);
    }

    #[test]
    fn allocate_step_id_overflow_is_rejected() {
        let counter = AtomicU64::new(u64::MAX);
        assert_eq!(allocate_step_id(&counter), Err(LiveShareSessionError::StepIdExhausted));
    }

    // ============================================================================================
    // Session identity vs. GuidanceRegistry (acceptance 7)
    // ============================================================================================

    #[tokio::test]
    async fn session_identity_matches_guidance_registry_session_id() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = started_controller(&h, "sess-x").await;
        let snap = controller.snapshot().await.unwrap();
        let reg_session = h.registry.current().await.unwrap();
        assert_eq!(snap.session_id, "sess-x");
        assert_eq!(reg_session.session_id, "sess-x");
        assert_eq!(snap.session_id, reg_session.session_id);
    }

    // ============================================================================================
    // submit_step (acceptance 14-23)
    // ============================================================================================

    #[tokio::test]
    async fn submit_step_rejects_when_no_session_active() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = LiveShareSessionController::new();
        let result = controller
            .submit_step("s1", "instr".into(), TargetIntent::new("Developer Mode").unwrap(), h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), VisionRouting::Local)
            .await;
        assert_eq!(result, Err(LiveShareSessionError::NoActiveSession));
    }

    #[tokio::test]
    async fn submit_step_rejects_wrong_session_id() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = started_controller(&h, "s1").await;
        let result = controller
            .submit_step("wrong-id", "instr".into(), TargetIntent::new("Developer Mode").unwrap(), h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), VisionRouting::Local)
            .await;
        assert_eq!(result, Err(LiveShareSessionError::WrongSession));
    }

    #[tokio::test]
    async fn submit_step_preserves_instruction_and_target_intent_and_resolves() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = started_controller(&h, "s1").await;
        let snap = controller
            .submit_step(
                "s1",
                "Click Developer Mode".into(),
                TargetIntent::new("Developer Mode").unwrap(),
                h.runtime.clone(),
                h.coordinate_mapper.clone(),
                h.overlay.clone(),
                VisionRouting::Local,
            )
            .await
            .unwrap();
        let step = snap.current_step.unwrap();
        assert_eq!(step.instruction, "Click Developer Mode");
        assert_eq!(step.target_intent, "Developer Mode");
        assert_eq!(step.status, LiveShareStepStatus::Resolved);
    }

    #[tokio::test]
    async fn submit_step_installs_requesting_visual_guidance_before_vision_completes() {
        let barrier = Arc::new(Barrier::new(2));
        let vision = FakeVisionProvider::with_barrier(barrier.clone());
        let h = build_harness(vision.clone(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(started_controller(&h, "s1").await);

        let ctrl = controller.clone();
        let runtime = h.runtime.clone();
        let cm = h.coordinate_mapper.clone();
        let overlay = h.overlay.clone();
        let handle = tokio::spawn(async move {
            ctrl.submit_step("s1", "instr".into(), TargetIntent::new("Developer Mode").unwrap(), runtime, cm, overlay, VisionRouting::Local).await
        });

        wait_until(|| vision.call_count() >= 1).await;
        let mid = controller.snapshot().await.unwrap();
        assert_eq!(mid.current_step.unwrap().status, LiveShareStepStatus::RequestingVisualGuidance);

        barrier.wait().await;
        let snap = handle.await.unwrap().unwrap();
        assert_eq!(snap.current_step.unwrap().status, LiveShareStepStatus::Resolved);
    }

    #[tokio::test]
    async fn resolved_with_overlay_presented_false_is_reported_as_failed_not_success() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = started_controller(&h, "s1").await;
        let failing_overlay = test_overlay(TestOverlayBackend::new_failing());

        let snap = controller
            .submit_step("s1", "instr".into(), TargetIntent::new("Developer Mode").unwrap(), h.runtime.clone(), h.coordinate_mapper.clone(), failing_overlay, VisionRouting::Local)
            .await
            .unwrap();
        let step = snap.current_step.unwrap();
        assert_eq!(step.status, LiveShareStepStatus::Failed, "overlay_presented=false must not be reported as a resolved/successful step");
        assert_eq!(snap.last_error_kind, Some(LiveShareStepErrorKind::OverlayPresentationFailed));
    }

    #[tokio::test]
    async fn no_match_maps_to_no_match_step_status() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = started_controller(&h, "s1").await;
        let snap = controller
            .submit_step(
                "s1",
                "instr".into(),
                TargetIntent::new("Completely Unrelated Bluetooth Setting").unwrap(),
                h.runtime.clone(),
                h.coordinate_mapper.clone(),
                h.overlay.clone(),
                VisionRouting::Local,
            )
            .await
            .unwrap();
        assert_eq!(snap.current_step.unwrap().status, LiveShareStepStatus::NoMatch);
    }

    #[tokio::test]
    async fn ambiguous_maps_to_ambiguous_step_status() {
        let ambiguous_nodes = vec![
            UiNode { role: "AXButton".into(), title: "Continue".into(), value: String::new(), desc: String::new(), enabled: true, bounds: BoundingBox::new(0.0, 0.0, 100.0, 30.0) },
            UiNode { role: "AXButton".into(), title: "Continue".into(), value: String::new(), desc: String::new(), enabled: true, bounds: BoundingBox::new(0.0, 200.0, 100.0, 30.0) },
        ];
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(ambiguous_nodes));
        let controller = started_controller(&h, "s1").await;
        let snap = controller
            .submit_step("s1", "instr".into(), TargetIntent::new("Continue").unwrap(), h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), VisionRouting::Local)
            .await
            .unwrap();
        assert_eq!(snap.current_step.unwrap().status, LiveShareStepStatus::Ambiguous);
    }

    #[tokio::test]
    async fn vision_failure_maps_to_failed_step_with_safe_error_kind() {
        let h = build_harness(FakeVisionProvider::new_failing(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = started_controller(&h, "s1").await;
        let snap = controller
            .submit_step("s1", "instr".into(), TargetIntent::new("Developer Mode").unwrap(), h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), VisionRouting::Local)
            .await
            .unwrap();
        assert_eq!(snap.current_step.unwrap().status, LiveShareStepStatus::Failed);
        assert_eq!(snap.last_error_kind, Some(LiveShareStepErrorKind::VisionFailed));
    }

    /// Required Race 2: Step A (Local) blocks in vision, Step B (Enhanced) starts and completes,
    /// A resumes — `current_step` must remain B. Uses `build_dual_harness` so A and B hit two
    /// genuinely distinct orchestrators/vision providers, avoiding any ambiguity about whether a
    /// single orchestrator's own concurrency model would otherwise serialize them.
    #[tokio::test]
    async fn race2_step_b_wins_over_late_step_a_across_providers() {
        let barrier = Arc::new(Barrier::new(2));
        let local_vision = FakeVisionProvider::with_barrier(barrier.clone());
        let enhanced_vision = FakeVisionProvider::new();
        let h = build_dual_harness(local_vision.clone(), enhanced_vision, FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(started_controller(&h, "s1").await);

        let ctrl_a = controller.clone();
        let runtime_a = h.runtime.clone();
        let cm_a = h.coordinate_mapper.clone();
        let overlay_a = h.overlay.clone();
        let handle_a = tokio::spawn(async move {
            ctrl_a.submit_step("s1", "step a".into(), TargetIntent::new("Developer Mode").unwrap(), runtime_a, cm_a, overlay_a, VisionRouting::Local).await
        });
        wait_until(|| local_vision.call_count() >= 1).await; // A is now blocked in vision

        let snap_b = controller
            .submit_step(
                "s1",
                "step b".into(),
                TargetIntent::new("Developer Mode").unwrap(),
                h.runtime.clone(),
                h.coordinate_mapper.clone(),
                h.overlay.clone(),
                VisionRouting::Enhanced { api_key: Some("test-key".into()) },
            )
            .await
            .unwrap();
        let step_b = snap_b.current_step.clone().unwrap();
        assert_eq!(step_b.status, LiveShareStepStatus::Resolved);

        barrier.wait().await; // release A
        let result_a = handle_a.await.unwrap();
        assert_eq!(result_a, Err(LiveShareSessionError::Superseded), "A's late completion must be discarded, not overwrite B: {result_a:?}");

        let final_snap = controller.snapshot().await.unwrap();
        let final_step = final_snap.current_step.unwrap();
        assert_eq!(final_step.step_id, step_b.step_id, "current_step must remain B");
        assert_eq!(final_step.status, LiveShareStepStatus::Resolved);
    }

    // ============================================================================================
    // Phase 9B: automatic screen-observation loop integration
    // ============================================================================================
    //
    // The loop's own isolated behavior (dedup, generation currency, cancellation, the 4 required
    // races, unexpected-failure escalation) is covered exhaustively in
    // `live_share::observation_loop::tests` — these three tests instead prove the *integration*
    // seam: that `start_session`/`finish_session` actually arm/disarm the real loop against a real
    // `AppLiveShareRuntime`, and that doing so produces zero vision/AX/visual-guidance activity.

    /// Acceptance 35-40: the trigger layer *itself* (armed here with `noop_visual_context`, i.e.
    /// a reasoning planner that never calls vision no matter what it's asked to process) must never
    /// cause vision, an AX read, target resolution, coordinate mapping, an overlay show, or voice
    /// guidance — reuses the same `FakeVisionProvider`/`FakeAxProvider` call-count proof pattern
    /// already established by `commands::live_share::full_chain_tests`'s own "zero system
    /// pressure" tests. This is deliberately *not* weakened by Phase 9C's arrival: it proves the
    /// observation firing itself never calls vision — only an *accepted, processed* reasoning
    /// cycle does (see `accepted_observation_triggers_exactly_one_reasoning_observe_call` below,
    /// the separate, explicit proof of that integrated behavior). `live_share::observation_loop`'s
    /// own isolated suite proves the even narrower claim (the loop alone, with no planner attached
    /// at all) — this test's job is specifically the *armed-but-inert-planner* case.
    #[tokio::test]
    async fn automatic_screen_observation_trigger_itself_does_no_vision() {
        let vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_harness(vision.clone(), ax.clone());
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();
        let ready = test_stub_ready(h.registry.clone(), h.runtime.clone(), session_id.clone());
        let snap = controller.start_session(session_id.clone(), goal("g"), ready, h.runtime.subscribe_stable_state(), noop_failure, noop_visual_context(), noop_failure, noop_guidance_decision(), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await;
        assert_eq!(snap.status, LiveShareSessionStatus::Active);

        let mut obs_rx = controller.subscribe_screen_observations();
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        tokio::time::timeout(Duration::from_secs(3), obs_rx.changed()).await.expect("expected an automatic screen observation").unwrap();
        let observation = obs_rx.borrow_and_update().clone().expect("observation must be Some");
        assert_eq!(observation.session_id, session_id);

        assert_eq!(vision.call_count(), 0, "an automatic screen observation must never trigger vision");
        assert_eq!(ax.call_count(), 0, "an automatic screen observation must never trigger an AX read");

        controller.stop_session(&session_id, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
    }

    #[tokio::test]
    async fn stop_session_clears_the_published_screen_observation() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();
        let ready = test_stub_ready(h.registry.clone(), h.runtime.clone(), session_id.clone());
        controller.start_session(session_id.clone(), goal("g"), ready, h.runtime.subscribe_stable_state(), noop_failure, noop_visual_context(), noop_failure, noop_guidance_decision(), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await;

        let mut obs_rx = controller.subscribe_screen_observations();
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;
        tokio::time::timeout(Duration::from_secs(3), obs_rx.changed()).await.unwrap().unwrap();
        assert!(obs_rx.borrow().is_some());

        controller.stop_session(&session_id, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
        assert!(controller.subscribe_screen_observations().borrow().is_none(), "stop must clear the published observation, not leave a stale one visible");
    }

    /// Acceptance 15: a `Starting` session must not publish — the observation loop is armed
    /// atomically with committing `Active`, strictly after `ready` resolves.
    #[tokio::test]
    async fn observation_loop_is_not_armed_until_session_becomes_active() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();

        let started = Arc::new(Notify::new());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let started2 = started.clone();
        let registry = h.registry.clone();
        let runtime = h.runtime.clone();
        let sid_for_ready = session_id.clone();
        let ready = async move {
            started2.notify_one();
            let _ = rx.await;
            test_stub_ready(registry, runtime, sid_for_ready).await;
        };

        let stable_rx = h.runtime.subscribe_stable_state();
        let ctrl = controller.clone();
        let sid = session_id.clone();
        let handle = tokio::spawn(async move { ctrl.start_session(sid, goal("g"), ready, stable_rx, noop_failure, noop_visual_context(), noop_failure, noop_guidance_decision(), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await });

        started.notified().await;
        assert_eq!(controller.snapshot().await.unwrap().status, LiveShareSessionStatus::Starting);
        assert!(controller.subscribe_screen_observations().borrow().is_none(), "the observation loop must not be armed while Starting");

        tx.send(()).unwrap();
        let snap = handle.await.unwrap();
        assert_eq!(snap.status, LiveShareSessionStatus::Active);

        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let mut obs_rx = controller.subscribe_screen_observations();
        tokio::time::timeout(Duration::from_secs(3), obs_rx.changed()).await.expect("observation must arrive once Active").unwrap();
        assert_eq!(obs_rx.borrow_and_update().clone().unwrap().session_id, session_id);

        controller.stop_session(&session_id, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
    }

    // ============================================================================================
    // Phase 9C: automatic reasoning planner integration
    // ============================================================================================
    //
    // The planner's own isolated behavior (dedup, single-flight coalescing, generation currency,
    // the 6 required races, unexpected-failure escalation) is covered exhaustively in
    // `live_share::reasoning_planner::tests` — these tests instead prove the *integration* seam:
    // that `start_session`/`finish_session` actually arm/disarm the real planner (downstream of
    // the real observation loop, against a real `AppLiveShareRuntime`), and that an accepted cycle
    // reuses the existing `LiveShareOrchestrator::observe` pipeline — exactly once, never a
    // duplicate implementation.

    /// Builds the real `PerformVisualContext` a production session would use, fixed to Local
    /// routing (a plain `#[tokio::test]` has no `DbState`/`AppHandle`, so `current_vision_routing`
    /// cannot run here — the "fresh SQLite read per cycle" property is instead verified by
    /// inspection of `start_live_share_session`'s own single closure-construction site, the same
    /// "one production call site" proof strategy already used for
    /// `establish_production_guidance_session`/the observation-loop wiring).
    fn harness_visual_context(h: &crate::commands::live_share::full_chain_tests::Harness, session_id: &str, query: &str) -> PerformVisualContext {
        let runtime = h.runtime.clone();
        let session_id = session_id.to_string();
        let query = query.to_string();
        Arc::new(move || {
            let runtime = runtime.clone();
            let session_id = session_id.clone();
            let target_intent = TargetIntent::new(query.clone()).unwrap();
            Box::pin(async move {
                let Some(orchestrator) = runtime.resolve_visual_guidance().await else { return Err(VisualContextFailure::Failed) };
                match orchestrator.observe(VisualGuidanceRequest { session_id, target_intent }).await {
                    Ok(VisualGuidanceOutcome::Resolved { .. } | VisualGuidanceOutcome::NoMatch { .. } | VisualGuidanceOutcome::Ambiguous { .. }) => Ok(()),
                    Err(LiveShareError::CaptureGenerationChanged { .. }) => Err(VisualContextFailure::Superseded),
                    Err(_) => Err(VisualContextFailure::Failed),
                }
            })
        })
    }

    /// The key new proof Phase 9C adds: an accepted screen observation reuses the existing
    /// `observe()` pipeline exactly once — never zero (the trigger fired and was processed), never
    /// more than one (single-flight), and never a duplicate vision/AX implementation.
    #[tokio::test]
    async fn accepted_observation_triggers_exactly_one_reasoning_observe_call() {
        let vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_harness(vision.clone(), ax.clone());
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();
        let ready = test_stub_ready(h.registry.clone(), h.runtime.clone(), session_id.clone());
        let visual_context = harness_visual_context(&h, &session_id, "Developer Mode");
        let snap = controller.start_session(session_id.clone(), goal("g"), ready, h.runtime.subscribe_stable_state(), noop_failure, visual_context, noop_failure, noop_guidance_decision(), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await;
        assert_eq!(snap.status, LiveShareSessionStatus::Active);

        let cycle_rx = controller.subscribe_reasoning_cycles();
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        wait_until(|| cycle_rx.borrow().as_ref().is_some_and(|c| c.status == ReasoningCycleStatus::Completed)).await;
        let cycle = cycle_rx.borrow().clone().unwrap();
        assert_eq!(cycle.session_id, session_id);
        assert_eq!(cycle.decision, ReasoningDecision::RequestVisualContext);
        assert_eq!(cycle.status, ReasoningCycleStatus::Completed);
        assert_eq!(vision.call_count(), 1, "an accepted reasoning cycle must call vision exactly once");
        assert_eq!(ax.call_count(), 1, "an accepted reasoning cycle must call AX exactly once");

        controller.stop_session(&session_id, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
    }

    #[tokio::test]
    async fn reasoning_planner_armed_only_when_session_active() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();

        let started = Arc::new(Notify::new());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let started2 = started.clone();
        let registry = h.registry.clone();
        let runtime = h.runtime.clone();
        let sid_for_ready = session_id.clone();
        let ready = async move {
            started2.notify_one();
            let _ = rx.await;
            test_stub_ready(registry, runtime, sid_for_ready).await;
        };

        let stable_rx = h.runtime.subscribe_stable_state();
        let visual_context = harness_visual_context(&h, &session_id, "Developer Mode");
        let ctrl = controller.clone();
        let sid = session_id.clone();
        let handle = tokio::spawn(async move { ctrl.start_session(sid, goal("g"), ready, stable_rx, noop_failure, visual_context, noop_failure, noop_guidance_decision(), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await });

        started.notified().await;
        assert_eq!(controller.snapshot().await.unwrap().status, LiveShareSessionStatus::Starting);
        assert!(controller.subscribe_reasoning_cycles().borrow().is_none(), "the reasoning planner must not be armed while Starting");

        tx.send(()).unwrap();
        let snap = handle.await.unwrap();
        assert_eq!(snap.status, LiveShareSessionStatus::Active);

        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let mut cycle_rx = controller.subscribe_reasoning_cycles();
        wait_until(|| cycle_rx.borrow().as_ref().is_some_and(|c| c.status == ReasoningCycleStatus::Completed)).await;
        assert_eq!(cycle_rx.borrow_and_update().clone().unwrap().session_id, session_id);

        controller.stop_session(&session_id, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
    }

    #[tokio::test]
    async fn stop_session_tears_down_reasoning_planner_and_observation_loop() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();
        let ready = test_stub_ready(h.registry.clone(), h.runtime.clone(), session_id.clone());
        let visual_context = harness_visual_context(&h, &session_id, "Developer Mode");
        controller.start_session(session_id.clone(), goal("g"), ready, h.runtime.subscribe_stable_state(), noop_failure, visual_context, noop_failure, noop_guidance_decision(), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await;

        let cycle_rx = controller.subscribe_reasoning_cycles();
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;
        wait_until(|| cycle_rx.borrow().as_ref().is_some_and(|c| c.status == ReasoningCycleStatus::Completed)).await;

        controller.stop_session(&session_id, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
        assert!(controller.subscribe_reasoning_cycles().borrow().is_none(), "stop must clear the published reasoning cycle, not leave a stale one visible");
        assert!(controller.subscribe_screen_observations().borrow().is_none(), "stop must also clear the upstream observation the cycle was triggered by");
    }

    /// Required race: Session B starts while Session A has a reasoning cycle in flight (blocked
    /// in a real `observe()` call via `FakeVisionProvider::with_barrier`) — A's late result must
    /// never commit into the shared `latest` channel, and B remains fully authoritative.
    #[tokio::test]
    async fn session_replacement_rejects_late_in_flight_reasoning_result() {
        let barrier = Arc::new(Barrier::new(2));
        let vision = FakeVisionProvider::with_barrier(barrier.clone());
        let h = build_harness(vision.clone(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(LiveShareSessionController::new());

        let ready_a = test_stub_ready(h.registry.clone(), h.runtime.clone(), "session-a".into());
        let visual_context_a = harness_visual_context(&h, "session-a", "Developer Mode");
        controller.start_session("session-a".into(), goal("g"), ready_a, h.runtime.subscribe_stable_state(), noop_failure, visual_context_a, noop_failure, noop_guidance_decision(), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await;

        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;
        wait_until(|| vision.call_count() >= 1).await; // A's reasoning cycle is now blocked inside a real observe() call

        let ready_b = test_stub_ready(h.registry.clone(), h.runtime.clone(), "session-b".into());
        let visual_context_b = harness_visual_context(&h, "session-b", "Developer Mode");
        let snap_b = controller.start_session("session-b".into(), goal("g"), ready_b, h.runtime.subscribe_stable_state(), noop_failure, visual_context_b, noop_failure, noop_guidance_decision(), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await;
        assert_eq!(snap_b.status, LiveShareSessionStatus::Active);

        barrier.wait().await; // release A's blocked observe() call
        tokio::time::sleep(Duration::from_millis(50)).await; // let A's late result attempt (and fail) to commit

        let final_snap = controller.snapshot().await.unwrap();
        assert_eq!(final_snap.session_id, "session-b", "A must not overwrite B");
        assert_eq!(final_snap.status, LiveShareSessionStatus::Active);
        if let Some(cycle) = controller.subscribe_reasoning_cycles().borrow().as_ref() {
            assert_eq!(cycle.session_id, "session-b", "A's late reasoning result must never appear as the published cycle");
        }

        controller.stop_session("session-b", h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
    }

    /// Required race: the session is stopped while a reasoning cycle is in flight (blocked in a
    /// real `observe()` call) — the session must stay `Cancelled` once A's late result resumes,
    /// and no reasoning cycle may be published afterward.
    #[tokio::test]
    async fn stop_during_in_flight_reasoning_stays_cancelled_and_publishes_nothing() {
        let barrier = Arc::new(Barrier::new(2));
        let vision = FakeVisionProvider::with_barrier(barrier.clone());
        let h = build_harness(vision.clone(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();

        let ready = test_stub_ready(h.registry.clone(), h.runtime.clone(), session_id.clone());
        let visual_context = harness_visual_context(&h, &session_id, "Developer Mode");
        controller.start_session(session_id.clone(), goal("g"), ready, h.runtime.subscribe_stable_state(), noop_failure, visual_context, noop_failure, noop_guidance_decision(), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await;

        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;
        wait_until(|| vision.call_count() >= 1).await; // reasoning cycle is now blocked inside a real observe() call

        let stop_snap = controller.stop_session(&session_id, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
        assert_eq!(stop_snap.unwrap().status, LiveShareSessionStatus::Cancelled);

        barrier.wait().await; // release the blocked observe() call
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(controller.snapshot().await.unwrap().status, LiveShareSessionStatus::Cancelled);
        assert!(controller.subscribe_reasoning_cycles().borrow().is_none(), "a late reasoning result after stop must never be published");
    }

    // ============================================================================================
    // Phase 9D: guidance decision engine integration
    // ============================================================================================
    //
    // The engine's own isolated behavior (dedup, single-flight coalescing, generation currency,
    // the 4 required races, previous-step threading, per-cycle-failure non-escalation,
    // unexpected-failure escalation) is covered exhaustively in
    // `live_share::guidance_decision_engine::tests` — these tests instead prove the *integration*
    // seam: that `start_session`/`finish_session` actually arm/disarm the real engine (downstream
    // of the real reasoning planner and observation loop), and that a completed reasoning cycle
    // triggers exactly one published guidance decision.

    /// The key new proof Phase 9D adds: a completed reasoning cycle (produced by a real `observe()`
    /// call, exactly like Phase 9C's own proof) triggers exactly one guidance decision, carrying
    /// the outcome the injected `PerformGuidanceDecision` returned and the triggering cycle's own
    /// `reasoning_cycle_id` for correlation.
    #[tokio::test]
    async fn completed_reasoning_cycle_triggers_exactly_one_guidance_decision() {
        let vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_harness(vision.clone(), ax.clone());
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();
        let ready = test_stub_ready(h.registry.clone(), h.runtime.clone(), session_id.clone());
        let visual_context = harness_visual_context(&h, &session_id, "Developer Mode");
        let snap = controller
            .start_session(session_id.clone(), goal("g"), ready, h.runtime.subscribe_stable_state(), noop_failure, visual_context, noop_failure, canned_guidance_decision(GuidanceOutcome::Wait), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure)
            .await;
        assert_eq!(snap.status, LiveShareSessionStatus::Active);

        let cycle_rx = controller.subscribe_reasoning_cycles();
        let decision_rx = controller.subscribe_guidance_decisions();
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        wait_until(|| cycle_rx.borrow().as_ref().is_some_and(|c| c.status == ReasoningCycleStatus::Completed)).await;
        let cycle = cycle_rx.borrow().clone().unwrap();

        wait_until(|| decision_rx.borrow().as_ref().is_some_and(|d| d.status == GuidanceDecisionStatus::Completed)).await;
        let decision = decision_rx.borrow().clone().unwrap();
        assert_eq!(decision.session_id, session_id);
        assert_eq!(decision.reasoning_cycle_id, cycle.reasoning_cycle_id, "the decision must correlate back to the cycle that triggered it");
        assert_eq!(decision.outcome, Some(GuidanceOutcome::Wait));
        assert_eq!(decision.status, GuidanceDecisionStatus::Completed);

        controller.stop_session(&session_id, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
    }

    #[tokio::test]
    async fn guidance_decision_engine_armed_only_when_session_active() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();

        let started = Arc::new(Notify::new());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let started2 = started.clone();
        let registry = h.registry.clone();
        let runtime = h.runtime.clone();
        let sid_for_ready = session_id.clone();
        let ready = async move {
            started2.notify_one();
            let _ = rx.await;
            test_stub_ready(registry, runtime, sid_for_ready).await;
        };

        let stable_rx = h.runtime.subscribe_stable_state();
        let visual_context = harness_visual_context(&h, &session_id, "Developer Mode");
        let ctrl = controller.clone();
        let sid = session_id.clone();
        let handle = tokio::spawn(async move { ctrl.start_session(sid, goal("g"), ready, stable_rx, noop_failure, visual_context, noop_failure, canned_guidance_decision(GuidanceOutcome::Wait), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await });

        started.notified().await;
        assert_eq!(controller.snapshot().await.unwrap().status, LiveShareSessionStatus::Starting);
        assert!(controller.subscribe_guidance_decisions().borrow().is_none(), "the guidance decision engine must not be armed while Starting");

        tx.send(()).unwrap();
        let snap = handle.await.unwrap();
        assert_eq!(snap.status, LiveShareSessionStatus::Active);

        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let mut decision_rx = controller.subscribe_guidance_decisions();
        wait_until(|| decision_rx.borrow().as_ref().is_some_and(|d| d.status == GuidanceDecisionStatus::Completed)).await;
        assert_eq!(decision_rx.borrow_and_update().clone().unwrap().session_id, session_id);

        controller.stop_session(&session_id, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
    }

    #[tokio::test]
    async fn stop_session_tears_down_all_three_subsystems() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();
        let ready = test_stub_ready(h.registry.clone(), h.runtime.clone(), session_id.clone());
        let visual_context = harness_visual_context(&h, &session_id, "Developer Mode");
        controller
            .start_session(session_id.clone(), goal("g"), ready, h.runtime.subscribe_stable_state(), noop_failure, visual_context, noop_failure, canned_guidance_decision(GuidanceOutcome::Wait), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure)
            .await;

        let decision_rx = controller.subscribe_guidance_decisions();
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;
        wait_until(|| decision_rx.borrow().as_ref().is_some_and(|d| d.status == GuidanceDecisionStatus::Completed)).await;

        controller.stop_session(&session_id, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
        assert!(controller.subscribe_guidance_decisions().borrow().is_none(), "stop must clear the published guidance decision, not leave a stale one visible");
        assert!(controller.subscribe_reasoning_cycles().borrow().is_none(), "stop must also clear the upstream reasoning cycle the decision was triggered by");
        assert!(controller.subscribe_screen_observations().borrow().is_none(), "stop must also clear the upstream observation the whole chain was triggered by");
    }

    /// Required race: Session B starts while Session A has a guidance decision in flight (blocked
    /// in an injected `PerformGuidanceDecision` via a `Barrier`) — A's late result must never
    /// commit into the shared `latest` channel, and B remains fully authoritative.
    #[tokio::test]
    async fn session_replacement_rejects_late_in_flight_guidance_decision() {
        let barrier = Arc::new(Barrier::new(2));
        let decision_calls = Arc::new(AtomicU64::new(0));
        let barrier_for_a = barrier.clone();
        let decision_calls_for_a = decision_calls.clone();
        let blocked_decision_a: PerformGuidanceDecision = Arc::new(move |_previous| {
            let barrier = barrier_for_a.clone();
            let decision_calls = decision_calls_for_a.clone();
            Box::pin(async move {
                decision_calls.fetch_add(1, Ordering::SeqCst);
                barrier.wait().await;
                Ok(GuidanceOutcome::Wait)
            })
        });

        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(LiveShareSessionController::new());

        let ready_a = test_stub_ready(h.registry.clone(), h.runtime.clone(), "session-a".into());
        let visual_context_a = harness_visual_context(&h, "session-a", "Developer Mode");
        controller.start_session("session-a".into(), goal("g"), ready_a, h.runtime.subscribe_stable_state(), noop_failure, visual_context_a, noop_failure, blocked_decision_a, noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure).await;

        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;
        wait_until(|| decision_calls.load(Ordering::SeqCst) >= 1).await; // A's guidance decision is now blocked

        let ready_b = test_stub_ready(h.registry.clone(), h.runtime.clone(), "session-b".into());
        let visual_context_b = harness_visual_context(&h, "session-b", "Developer Mode");
        let snap_b = controller
            .start_session("session-b".into(), goal("g"), ready_b, h.runtime.subscribe_stable_state(), noop_failure, visual_context_b, noop_failure, canned_guidance_decision(GuidanceOutcome::Wait), noop_failure, noop_guidance_execution(), noop_terminal_guidance(), noop_failure, noop_failure, noop_failure)
            .await;
        assert_eq!(snap_b.status, LiveShareSessionStatus::Active);

        barrier.wait().await; // release A's blocked decision
        tokio::time::sleep(Duration::from_millis(50)).await; // let A's late result attempt (and fail) to commit

        let final_snap = controller.snapshot().await.unwrap();
        assert_eq!(final_snap.session_id, "session-b", "A must not overwrite B");
        if let Some(decision) = controller.subscribe_guidance_decisions().borrow().as_ref() {
            assert_eq!(decision.session_id, "session-b", "A's late guidance decision must never appear as the published decision");
        }

        controller.stop_session("session-b", h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
    }

    // ============================================================================================
    // Phase 9E+9F: guidance executor integration
    // ============================================================================================
    //
    // The executor's own isolated behavior (dedup, single-flight coalescing, generation currency,
    // the 4 required races, throttling, terminal-decision closing the loop, per-decision-failure
    // non-escalation) is covered exhaustively in `live_share::guidance_executor::tests` — these
    // tests instead prove the *integration* seam: that `start_session`/`finish_session` actually
    // arm/disarm the real executor (downstream of the real decision engine), that an accepted
    // `Guide` decision reuses the existing `perform_visual_guidance_request` pipeline (real overlay
    // show, no duplicate implementation), and that a `Complete` decision actually stops the whole
    // four-subsystem chain.

    /// Builds the real `PerformGuidanceExecution` a production session would use, fixed to Local
    /// routing (same "no `DbState`/`AppHandle` in a plain `#[tokio::test]`" limitation as
    /// `harness_visual_context` — the "fresh routing read per call" property is instead verified by
    /// inspection of `start_live_share_session`'s own single closure-construction site) — drives the
    /// real `perform_visual_guidance_request` pipeline against the harness's fake vision/AX/overlay
    /// backends, and records "would have spoken X" into `spoken` instead of calling the real
    /// `speak_now`/`app.emit` (same "one production call site, verified by inspection" precedent
    /// already used for the Ollama-calling Phase 9D closure).
    fn harness_guidance_execution(h: &crate::commands::live_share::full_chain_tests::Harness, session_id: &str, spoken: Arc<StdMutex<Vec<String>>>) -> PerformGuidanceExecution {
        let runtime = h.runtime.clone();
        let coordinate_mapper = h.coordinate_mapper.clone();
        let overlay = h.overlay.clone();
        let session_id = session_id.to_string();
        Arc::new(move |request: GuidanceExecutionRequest| {
            let runtime = runtime.clone();
            let coordinate_mapper = coordinate_mapper.clone();
            let overlay = overlay.clone();
            let session_id = session_id.clone();
            let spoken = spoken.clone();
            Box::pin(async move {
                let event = perform_visual_guidance_request(runtime, coordinate_mapper, overlay, session_id, request.target.clone(), VisionRouting::Local).await;
                let outcome: Result<ExecutionOutcome, ()> = match event.outcome {
                    VisualGuidanceEventOutcome::Resolved { overlay_presented, .. } => Ok(ExecutionOutcome::Resolved { overlay_presented }),
                    VisualGuidanceEventOutcome::NoMatch { .. } => Ok(ExecutionOutcome::NoMatch),
                    VisualGuidanceEventOutcome::Ambiguous { .. } => Ok(ExecutionOutcome::Ambiguous),
                    VisualGuidanceEventOutcome::Error { .. } => Err(()),
                };
                if outcome.is_ok() {
                    spoken.lock().unwrap().push(request.instruction.clone());
                }
                outcome
            })
        })
    }

    /// Records terminal messages the same way `harness_guidance_execution` records spoken
    /// instructions — no real overlay-hide/speech needed to prove the executor's own call
    /// discipline; `stop_session_tears_down_all_four_subsystems`/`terminal_complete_decision_stops_the_whole_session`
    /// separately prove the real overlay is actually cleared via the controller's own teardown path.
    fn recording_terminal_guidance(spoken: Arc<StdMutex<Vec<String>>>) -> PerformTerminalGuidance {
        Arc::new(move |kind: TerminalKind| {
            let spoken = spoken.clone();
            Box::pin(async move {
                spoken.lock().unwrap().push(match kind {
                    TerminalKind::GoalComplete => "complete".to_string(),
                    TerminalKind::GoalFailed => "fail".to_string(),
                });
            })
        })
    }

    /// The key new proof Phase 9E adds: an accepted `Guide` decision (produced by a real completed
    /// reasoning cycle + LLM decision, exactly like Phase 9C/9D's own proofs) resolves through the
    /// real overlay pipeline exactly once and records exactly one spoken instruction.
    #[tokio::test]
    async fn completed_guide_decision_shows_overlay_and_records_one_spoken_instruction() {
        let vision = FakeVisionProvider::new();
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_harness(vision.clone(), ax.clone());
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();
        let ready = test_stub_ready(h.registry.clone(), h.runtime.clone(), session_id.clone());
        let visual_context = harness_visual_context(&h, &session_id, "Developer Mode");
        let spoken = Arc::new(StdMutex::new(Vec::new()));
        let execution = harness_guidance_execution(&h, &session_id, spoken.clone());
        let snap = controller
            .start_session(
                session_id.clone(),
                goal("g"),
                ready,
                h.runtime.subscribe_stable_state(),
                noop_failure,
                visual_context,
                noop_failure,
                canned_guidance_decision(GuidanceOutcome::Guide { target: "Developer Mode".into(), instruction: "Click Developer Mode".into() }),
                noop_failure,
                execution,
                noop_terminal_guidance(),
                noop_failure,
                noop_failure,
                noop_failure,
            )
            .await;
        assert_eq!(snap.status, LiveShareSessionStatus::Active);

        let execution_rx = controller.subscribe_guidance_executions();
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        wait_until(|| execution_rx.borrow().as_ref().is_some_and(|e| e.status == GuidanceExecutionStatus::Completed)).await;
        let execution = execution_rx.borrow().clone().unwrap();
        assert_eq!(execution.session_id, session_id);
        assert!(!execution.throttled);
        assert_eq!(execution.resolution, Some(ExecutionOutcome::Resolved { overlay_presented: true }));
        assert!(h.overlay.is_showing().await, "the real overlay pipeline must have actually shown a highlight");
        assert_eq!(spoken.lock().unwrap().as_slice(), ["Click Developer Mode"], "exactly one instruction must be recorded as spoken");

        controller.stop_session(&session_id, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
    }

    #[tokio::test]
    async fn guidance_executor_armed_only_when_session_active() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();

        let started = Arc::new(Notify::new());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let started2 = started.clone();
        let registry = h.registry.clone();
        let runtime = h.runtime.clone();
        let sid_for_ready = session_id.clone();
        let ready = async move {
            started2.notify_one();
            let _ = rx.await;
            test_stub_ready(registry, runtime, sid_for_ready).await;
        };

        let stable_rx = h.runtime.subscribe_stable_state();
        let visual_context = harness_visual_context(&h, &session_id, "Developer Mode");
        let spoken = Arc::new(StdMutex::new(Vec::new()));
        let execution = harness_guidance_execution(&h, &session_id, spoken.clone());
        let ctrl = controller.clone();
        let sid = session_id.clone();
        let handle = tokio::spawn(async move {
            ctrl.start_session(
                sid,
                goal("g"),
                ready,
                stable_rx,
                noop_failure,
                visual_context,
                noop_failure,
                canned_guidance_decision(GuidanceOutcome::Wait),
                noop_failure,
                execution,
                noop_terminal_guidance(),
                noop_failure,
                noop_failure,
                noop_failure,
            )
            .await
        });

        started.notified().await;
        assert_eq!(controller.snapshot().await.unwrap().status, LiveShareSessionStatus::Starting);
        assert!(controller.subscribe_guidance_executions().borrow().is_none(), "the guidance executor must not be armed while Starting");

        tx.send(()).unwrap();
        let snap = handle.await.unwrap();
        assert_eq!(snap.status, LiveShareSessionStatus::Active);

        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let mut execution_rx = controller.subscribe_guidance_executions();
        wait_until(|| execution_rx.borrow().as_ref().is_some_and(|e| e.status == GuidanceExecutionStatus::Completed)).await;
        assert_eq!(execution_rx.borrow_and_update().clone().unwrap().session_id, session_id);

        controller.stop_session(&session_id, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
    }

    #[tokio::test]
    async fn stop_session_tears_down_all_four_subsystems() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();
        let ready = test_stub_ready(h.registry.clone(), h.runtime.clone(), session_id.clone());
        let visual_context = harness_visual_context(&h, &session_id, "Developer Mode");
        let spoken = Arc::new(StdMutex::new(Vec::new()));
        let execution = harness_guidance_execution(&h, &session_id, spoken.clone());
        controller
            .start_session(
                session_id.clone(),
                goal("g"),
                ready,
                h.runtime.subscribe_stable_state(),
                noop_failure,
                visual_context,
                noop_failure,
                canned_guidance_decision(GuidanceOutcome::Guide { target: "Developer Mode".into(), instruction: "Click Developer Mode".into() }),
                noop_failure,
                execution,
                noop_terminal_guidance(),
                noop_failure,
                noop_failure,
                noop_failure,
            )
            .await;

        let execution_rx = controller.subscribe_guidance_executions();
        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;
        wait_until(|| execution_rx.borrow().as_ref().is_some_and(|e| e.status == GuidanceExecutionStatus::Completed)).await;

        controller.stop_session(&session_id, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
        assert!(controller.subscribe_guidance_executions().borrow().is_none(), "stop must clear the published guidance execution, not leave a stale one visible");
        assert!(controller.subscribe_guidance_decisions().borrow().is_none(), "stop must also clear the upstream guidance decision the execution was triggered by");
        assert!(controller.subscribe_reasoning_cycles().borrow().is_none());
        assert!(controller.subscribe_screen_observations().borrow().is_none());
    }

    /// The key new proof closing 9F.7: a `Complete` decision, once actually presented, results in
    /// the whole session stopping itself — not just a message being spoken.
    #[tokio::test]
    async fn terminal_complete_decision_stops_the_whole_session() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();
        let ready = test_stub_ready(h.registry.clone(), h.runtime.clone(), session_id.clone());
        let visual_context = harness_visual_context(&h, &session_id, "Developer Mode");
        let spoken = Arc::new(StdMutex::new(Vec::new()));
        // A real `on_goal_reached` closure (mirroring `start_live_share_session`'s own production
        // shape) is required here — a `noop_failure` would prove nothing about 9F.7's actual
        // "closes the loop" guarantee, since that guarantee IS this callback actually calling
        // `complete_session`.
        let controller_for_reached = controller.clone();
        let runtime_for_reached = h.runtime.clone();
        let registry_for_reached = h.registry.clone();
        let overlay_for_reached = h.overlay.clone();
        let session_id_for_reached = session_id.clone();
        let on_goal_reached = move || async move {
            controller_for_reached.complete_session(&session_id_for_reached, runtime_for_reached, registry_for_reached, overlay_for_reached).await;
        };
        controller
            .start_session(
                session_id.clone(),
                goal("g"),
                ready,
                h.runtime.subscribe_stable_state(),
                noop_failure,
                visual_context,
                noop_failure,
                canned_guidance_decision(GuidanceOutcome::Complete),
                noop_failure,
                noop_guidance_execution(),
                recording_terminal_guidance(spoken.clone()),
                noop_failure,
                on_goal_reached,
                noop_failure,
            )
            .await;

        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;

        let mut completed = false;
        for _ in 0..300 {
            if controller.snapshot().await.is_some_and(|s| s.status == LiveShareSessionStatus::Completed) {
                completed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(completed, "the session must reach Completed on its own once the terminal decision is presented");
        assert_eq!(spoken.lock().unwrap().as_slice(), ["complete"], "the terminal closure must have been called exactly once");
        wait_until(|| controller.subscribe_guidance_executions().borrow().is_none()).await;
        wait_until(|| controller.subscribe_guidance_decisions().borrow().is_none()).await;
        wait_until(|| controller.subscribe_reasoning_cycles().borrow().is_none()).await;
        wait_until(|| controller.subscribe_screen_observations().borrow().is_none()).await;
    }

    /// Required race: Session B starts while Session A has a guidance execution in flight (blocked
    /// in an injected `PerformGuidanceExecution` via a `Barrier`) — A's late result must never
    /// commit into the shared `latest` channel, and B remains fully authoritative.
    #[tokio::test]
    async fn session_replacement_rejects_late_in_flight_guidance_execution() {
        let barrier = Arc::new(Barrier::new(2));
        let execution_calls = Arc::new(AtomicU64::new(0));
        let barrier_for_a = barrier.clone();
        let execution_calls_for_a = execution_calls.clone();
        let blocked_execution_a: PerformGuidanceExecution = Arc::new(move |_request| {
            let barrier = barrier_for_a.clone();
            let execution_calls = execution_calls_for_a.clone();
            Box::pin(async move {
                execution_calls.fetch_add(1, Ordering::SeqCst);
                barrier.wait().await;
                Ok(ExecutionOutcome::Resolved { overlay_presented: true })
            })
        });

        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(LiveShareSessionController::new());

        let ready_a = test_stub_ready(h.registry.clone(), h.runtime.clone(), "session-a".into());
        let visual_context_a = harness_visual_context(&h, "session-a", "Developer Mode");
        controller
            .start_session(
                "session-a".into(),
                goal("g"),
                ready_a,
                h.runtime.subscribe_stable_state(),
                noop_failure,
                visual_context_a,
                noop_failure,
                canned_guidance_decision(GuidanceOutcome::Guide { target: "X".into(), instruction: "Y".into() }),
                noop_failure,
                blocked_execution_a,
                noop_terminal_guidance(),
                noop_failure,
                noop_failure,
                noop_failure,
            )
            .await;

        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;
        wait_until(|| execution_calls.load(Ordering::SeqCst) >= 1).await; // A's guidance execution is now blocked

        let ready_b = test_stub_ready(h.registry.clone(), h.runtime.clone(), "session-b".into());
        let visual_context_b = harness_visual_context(&h, "session-b", "Developer Mode");
        let snap_b = controller
            .start_session(
                "session-b".into(),
                goal("g"),
                ready_b,
                h.runtime.subscribe_stable_state(),
                noop_failure,
                visual_context_b,
                noop_failure,
                canned_guidance_decision(GuidanceOutcome::Wait),
                noop_failure,
                noop_guidance_execution(),
                noop_terminal_guidance(),
                noop_failure,
                noop_failure,
                noop_failure,
            )
            .await;
        assert_eq!(snap_b.status, LiveShareSessionStatus::Active);

        barrier.wait().await; // release A's blocked execution
        tokio::time::sleep(Duration::from_millis(50)).await; // let A's late result attempt (and fail) to commit

        let final_snap = controller.snapshot().await.unwrap();
        assert_eq!(final_snap.session_id, "session-b", "A must not overwrite B");
        if let Some(execution) = controller.subscribe_guidance_executions().borrow().as_ref() {
            assert_eq!(execution.session_id, "session-b", "A's late guidance execution must never appear as the published execution");
        }

        controller.stop_session("session-b", h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
    }

    // ============================================================================================
    // Phase 9F.S1: capture-generation currency integration
    // ============================================================================================
    //
    // `live_share::orchestrator`/`live_share::reasoning_planner`'s own isolated behavior (generation-
    // first drift-check ordering, `CaptureGenerationChanged` vs. `ScreenStateChanged`, same-generation
    // drift still failing correctly, generation-supersession never escalating as an infrastructure
    // failure, latest-generation-wins coalescing) is covered exhaustively in
    // `live_share::orchestrator::tests` and `live_share::reasoning_planner::tests` — these tests
    // instead prove the *end-to-end* integration seam: that a REAL `CaptureSourceCoordinator`-driven
    // capture-source restart (a real app switch, not a canned error) flows correctly through the
    // whole four-subsystem chain without ever surfacing as a terminal session failure, and that only
    // the newest capture generation's guidance ever reaches the overlay/voice layer.

    /// Phase 9F.S1 Required Test 9 — a real capture-generation change occurring while a reasoning
    /// cycle is blocked inside a real `observe()` call must never escalate as a planner
    /// infrastructure failure, and the session must remain `Active` throughout — a generation change
    /// is expected, routine currency loss, never a terminal failure.
    #[tokio::test]
    async fn real_capture_generation_change_does_not_trigger_terminal_failure() {
        let barrier = Arc::new(Barrier::new(2));
        let vision = FakeVisionProvider::with_barrier(barrier.clone());
        let h = build_harness(vision.clone(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();

        let (failure_tx, mut failure_rx) = tokio::sync::oneshot::channel::<()>();
        let failure_tx = StdMutex::new(Some(failure_tx));
        let on_planner_infrastructure_failure = move || {
            let tx = failure_tx.lock().unwrap().take();
            async move {
                if let Some(tx) = tx {
                    let _ = tx.send(());
                }
            }
        };

        let ready = test_stub_ready(h.registry.clone(), h.runtime.clone(), session_id.clone());
        let visual_context = harness_visual_context(&h, &session_id, "Developer Mode");
        let snap = controller
            .start_session(
                session_id.clone(),
                goal("g"),
                ready,
                h.runtime.subscribe_stable_state(),
                noop_failure,
                visual_context,
                on_planner_infrastructure_failure,
                noop_guidance_decision(),
                noop_failure,
                noop_guidance_execution(),
                noop_terminal_guidance(),
                noop_failure,
                noop_failure,
                noop_failure,
            )
            .await;
        assert_eq!(snap.status, LiveShareSessionStatus::Active);

        h.tracker.publish(10); // generation 1
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;
        wait_until(|| vision.call_count() >= 1).await; // the reasoning cycle's observe() call is now blocked

        // A real capture-source switch (different resolved identity) while the cycle is blocked —
        // must actually settle into a new, distinctly-generationed stable state before releasing
        // the barrier, otherwise `check_no_drift` would see nothing new yet and (correctly) not
        // detect a mismatch — see `ScreenStateDetector::start`'s docs on retained stale values.
        let stable_rx = h.runtime.subscribe_stable_state();
        h.tracker.publish(20);
        wait_until(|| stable_rx.borrow().as_ref().is_some_and(|s| s.capture_generation == 2)).await;

        let cycle_rx = controller.subscribe_reasoning_cycles();
        barrier.wait().await; // release generation-1's blocked observe() call: superseded -> Cancelled
        barrier.wait().await; // release generation-2's own fresh observe() call (triggered naturally
        // once the newly-restarted detector settles): resolves normally -> Completed

        // The isolated `superseded_visual_context_is_published_as_cancelled_not_failed` test already
        // proves the Cancelled status mapping directly, with no second cycle to race against. Here,
        // generation-2's own cycle starts immediately after generation-1's Cancelled commits, in the
        // same uninterrupted task poll (see that test's doc comment for why) — so only the
        // eventually-settled end state (generation-2 reaching Completed, proving the pipeline kept
        // working rather than getting stuck) is asserted, not the transient Cancelled(1) value.
        wait_until(|| cycle_rx.borrow().as_ref().is_some_and(|c| c.screen_observation_id == 2 && c.status == ReasoningCycleStatus::Completed)).await;

        // The session must stay Active throughout — never Failed, never Cancelled as a session status.
        for _ in 0..20 {
            assert_eq!(controller.snapshot().await.unwrap().status, LiveShareSessionStatus::Active);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        assert!(failure_rx.try_recv().is_err(), "a real capture-generation change must never escalate as a planner infrastructure failure");

        controller.stop_session(&session_id, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
        let _ = failure_rx;
    }

    /// Phase 9F.S1 Required Test 8 — session replacement composes correctly with a real
    /// capture-generation change: session A's reasoning cycle is blocked in a real `observe()` call
    /// when the actual capture source is switched (a real, coordinator-driven generation bump), and
    /// separately session B replaces A while A is still blocked. Releasing A's blocked call must
    /// never let A's now-doubly-superseded (both session replacement and capture-generation change)
    /// result reach the shared `latest` channel, and B must remain fully authoritative throughout.
    #[tokio::test]
    async fn session_replacement_composes_with_real_capture_generation_change() {
        let barrier = Arc::new(Barrier::new(2));
        let vision = FakeVisionProvider::with_barrier(barrier.clone());
        let h = build_harness(vision.clone(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(LiveShareSessionController::new());

        let ready_a = test_stub_ready(h.registry.clone(), h.runtime.clone(), "session-a".into());
        let visual_context_a = harness_visual_context(&h, "session-a", "Developer Mode");
        controller
            .start_session(
                "session-a".into(),
                goal("g"),
                ready_a,
                h.runtime.subscribe_stable_state(),
                noop_failure,
                visual_context_a,
                noop_failure,
                noop_guidance_decision(),
                noop_failure,
                noop_guidance_execution(),
                noop_terminal_guidance(),
                noop_failure,
                noop_failure,
                noop_failure,
            )
            .await;

        h.tracker.publish(10);
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;
        wait_until(|| vision.call_count() >= 1).await; // A's reasoning cycle is now blocked inside a real observe() call

        let stable_rx = h.runtime.subscribe_stable_state();
        h.tracker.publish(20); // a real capture-source switch while A is still blocked
        wait_until(|| stable_rx.borrow().as_ref().is_some_and(|s| s.capture_generation == 2)).await;

        let ready_b = test_stub_ready(h.registry.clone(), h.runtime.clone(), "session-b".into());
        let visual_context_b = harness_visual_context(&h, "session-b", "Developer Mode");
        let snap_b = controller
            .start_session(
                "session-b".into(),
                goal("g"),
                ready_b,
                h.runtime.subscribe_stable_state(),
                noop_failure,
                visual_context_b,
                noop_failure,
                noop_guidance_decision(),
                noop_failure,
                noop_guidance_execution(),
                noop_terminal_guidance(),
                noop_failure,
                noop_failure,
                noop_failure,
            )
            .await;
        assert_eq!(snap_b.status, LiveShareSessionStatus::Active);

        barrier.wait().await; // release A's blocked observe() call
        tokio::time::sleep(Duration::from_millis(50)).await; // let A's late (doubly-superseded) result attempt (and fail) to commit

        let final_snap = controller.snapshot().await.unwrap();
        assert_eq!(final_snap.session_id, "session-b", "A must not overwrite B");
        assert_eq!(final_snap.status, LiveShareSessionStatus::Active);
        if let Some(cycle) = controller.subscribe_reasoning_cycles().borrow().as_ref() {
            assert_eq!(cycle.session_id, "session-b", "A's late (generation-superseded) result must never appear as the published cycle");
        }

        controller.stop_session("session-b", h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
    }

    /// Phase 9F.S1 Required Test 10 — end-to-end proof that a real capture-generation change
    /// occurring mid-cycle never lets a superseded (generation-1) observation reach the guidance
    /// executor: only the newest generation's reasoning cycle -> guidance decision -> guidance
    /// execution chain ever shows an overlay or records a spoken instruction, and it does so exactly
    /// once.
    #[tokio::test]
    async fn newest_generation_reaches_executor_exactly_once_after_real_generation_change() {
        let barrier = Arc::new(Barrier::new(2));
        let vision = FakeVisionProvider::with_barrier(barrier.clone());
        let ax = FakeAxProvider::new(developer_mode_nodes());
        let h = build_harness(vision.clone(), ax.clone());
        let controller = Arc::new(LiveShareSessionController::new());
        let session_id = "s1".to_string();

        let ready = test_stub_ready(h.registry.clone(), h.runtime.clone(), session_id.clone());
        let visual_context = harness_visual_context(&h, &session_id, "Developer Mode");
        let spoken = Arc::new(StdMutex::new(Vec::new()));
        let execution = harness_guidance_execution(&h, &session_id, spoken.clone());
        let snap = controller
            .start_session(
                session_id.clone(),
                goal("g"),
                ready,
                h.runtime.subscribe_stable_state(),
                noop_failure,
                visual_context,
                noop_failure,
                canned_guidance_decision(GuidanceOutcome::Guide { target: "Developer Mode".into(), instruction: "Click Developer Mode".into() }),
                noop_failure,
                execution,
                noop_terminal_guidance(),
                noop_failure,
                noop_failure,
                noop_failure,
            )
            .await;
        assert_eq!(snap.status, LiveShareSessionStatus::Active);

        h.tracker.publish(10); // generation 1
        wait_until(|| h.runtime.status() == SourceTrackingStatus::Observing).await;
        wait_until(|| vision.call_count() >= 1).await; // generation-1's cycle is now blocked inside a real observe() call

        let stable_rx = h.runtime.subscribe_stable_state();
        h.tracker.publish(20); // a real capture-source switch -> real coordinator-driven restart
        wait_until(|| stable_rx.borrow().as_ref().is_some_and(|s| s.capture_generation == 2)).await;

        let execution_rx = controller.subscribe_guidance_executions();
        barrier.wait().await; // release generation-1's blocked observe() call: it must now observe the
        // generation change and be superseded, never reaching the executor.
        barrier.wait().await; // release generation-2's own fresh observe() call, triggered naturally
        // once the newly-restarted detector settles into its own new stable state — this is the
        // reasoning cycle's own observe() call, resolving normally.
        barrier.wait().await; // release the guidance executor's OWN separate observe() call — Phase
        // 9E resolves an accepted Guide decision's target via a fresh perform_visual_guidance_request
        // call (never a duplicate resolve implementation — see guidance_executor.rs's module docs),
        // which is a third, distinct call to the same shared vision provider.

        wait_until(|| execution_rx.borrow().as_ref().is_some_and(|e| e.status == GuidanceExecutionStatus::Completed)).await;
        let execution = execution_rx.borrow().clone().unwrap();
        assert_eq!(execution.session_id, session_id);
        assert!(!execution.throttled);
        assert_eq!(execution.resolution, Some(ExecutionOutcome::Resolved { overlay_presented: true }));
        assert!(h.overlay.is_showing().await, "the real overlay pipeline must have shown a highlight exactly for the newest generation's guidance");
        assert_eq!(spoken.lock().unwrap().len(), 1, "exactly one instruction must be recorded as spoken — the superseded generation-1 attempt must never reach the executor");
        assert_eq!(
            vision.call_count(),
            3,
            "exactly three observe() calls: the superseded generation-1 reasoning cycle, the winning generation-2 reasoning cycle, and the guidance executor's own target-resolution call"
        );

        controller.stop_session(&session_id, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
    }

    // ============================================================================================
    // stop / complete / fail (acceptance 34-43)
    // ============================================================================================

    /// Required Race 3: Step A blocks, session is stopped, A resumes — session stays Cancelled.
    #[tokio::test]
    async fn race3_stop_during_in_flight_step_stays_cancelled() {
        let barrier = Arc::new(Barrier::new(2));
        let vision = FakeVisionProvider::with_barrier(barrier.clone());
        let h = build_harness(vision.clone(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(started_controller(&h, "s1").await);

        let ctrl_a = controller.clone();
        let runtime_a = h.runtime.clone();
        let cm_a = h.coordinate_mapper.clone();
        let overlay_a = h.overlay.clone();
        let handle_a = tokio::spawn(async move {
            ctrl_a.submit_step("s1", "step a".into(), TargetIntent::new("Developer Mode").unwrap(), runtime_a, cm_a, overlay_a, VisionRouting::Local).await
        });
        wait_until(|| vision.call_count() >= 1).await; // A is blocked in vision

        let stop_snap = controller.stop_session("s1", h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
        assert_eq!(stop_snap.unwrap().status, LiveShareSessionStatus::Cancelled);

        barrier.wait().await; // release A
        let result_a = handle_a.await.unwrap();
        assert_eq!(result_a, Err(LiveShareSessionError::Superseded), "A's late completion must not revive a stopped session: {result_a:?}");

        let final_snap = controller.snapshot().await.unwrap();
        assert_eq!(final_snap.status, LiveShareSessionStatus::Cancelled);

        // stop is idempotent
        let stop_again = controller.stop_session("s1", h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
        assert_eq!(stop_again.unwrap().status, LiveShareSessionStatus::Cancelled);
    }

    /// Required Race 4: Step A blocks, session is completed, A resumes — session stays Completed.
    #[tokio::test]
    async fn race4_complete_during_in_flight_step_stays_completed() {
        let barrier = Arc::new(Barrier::new(2));
        let vision = FakeVisionProvider::with_barrier(barrier.clone());
        let h = build_harness(vision.clone(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = Arc::new(started_controller(&h, "s1").await);

        let ctrl_a = controller.clone();
        let runtime_a = h.runtime.clone();
        let cm_a = h.coordinate_mapper.clone();
        let overlay_a = h.overlay.clone();
        let handle_a = tokio::spawn(async move {
            ctrl_a.submit_step("s1", "step a".into(), TargetIntent::new("Developer Mode").unwrap(), runtime_a, cm_a, overlay_a, VisionRouting::Local).await
        });
        wait_until(|| vision.call_count() >= 1).await;

        let complete_snap = controller.complete_session("s1", h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
        assert_eq!(complete_snap.unwrap().status, LiveShareSessionStatus::Completed);

        barrier.wait().await;
        let result_a = handle_a.await.unwrap();
        assert_eq!(result_a, Err(LiveShareSessionError::Superseded), "{result_a:?}");

        let final_snap = controller.snapshot().await.unwrap();
        assert_eq!(final_snap.status, LiveShareSessionStatus::Completed, "a late in-flight step must not move Completed back to Active or Failed");
    }

    #[tokio::test]
    async fn stop_session_hides_a_previously_shown_overlay() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = started_controller(&h, "s1").await;
        let backend = TestOverlayBackend::new();
        let overlay = test_overlay(backend.clone());

        let snap = controller
            .submit_step("s1", "instr".into(), TargetIntent::new("Developer Mode").unwrap(), h.runtime.clone(), h.coordinate_mapper.clone(), overlay.clone(), VisionRouting::Local)
            .await
            .unwrap();
        assert_eq!(snap.current_step.unwrap().status, LiveShareStepStatus::Resolved);
        assert_eq!(backend.show_count(), 1);

        controller.stop_session("s1", h.runtime.clone(), h.registry.clone(), overlay).await;
        assert_eq!(backend.hide_count(), 1, "stop must hide a highlight it owns");
    }

    /// Phase 9A.5 regression: Phase 9A's `finish_session` never called `AppLiveShareRuntime::stop`
    /// at all, unlike `commands::guidance::stop_guidance`'s own teardown — silently leaving
    /// frontmost-app tracking/capture/screen-state running forever after a Live Share session
    /// ended. Proven here via the observable `SourceTrackingStatus` the coordinator exposes,
    /// rather than a private field.
    #[tokio::test]
    async fn stop_session_also_stops_the_live_share_observation_chain() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = started_controller(&h, "s1").await;
        assert_eq!(h.runtime.status(), SourceTrackingStatus::Observing);

        controller.stop_session("s1", h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
        assert_eq!(h.runtime.status(), SourceTrackingStatus::WaitingForSource, "stop must also stop the cheap observation chain, not just the visual/registry/overlay state");
    }

    /// Same regression, for `complete_session` — the Phase 9A brief's own "COMPLETION API"
    /// section already called for "perform required runtime cleanup based on current ownership,"
    /// which `finish_session`'s missing `runtime.stop()` call violated for this path too.
    #[tokio::test]
    async fn complete_session_also_stops_the_live_share_observation_chain() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = started_controller(&h, "s1").await;
        assert_eq!(h.runtime.status(), SourceTrackingStatus::Observing);

        controller.complete_session("s1", h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
        assert_eq!(h.runtime.status(), SourceTrackingStatus::WaitingForSource);
    }

    /// A late `stop_session("A", ...)` arriving after Session B has already become the
    /// controller's active session must not stop B's still-running observation chain — the
    /// controller's own `session_id`/`generation` currency check (not the `GuidanceRegistry`-
    /// ownership check alone) is what protects this, since `finish_session`'s very first guard
    /// rejects a session_id that no longer matches the controller's active session before any
    /// cleanup step runs.
    #[tokio::test]
    async fn late_stop_for_a_superseded_session_id_does_not_stop_b_runtime() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = started_controller(&h, "session-b").await;
        assert_eq!(h.runtime.status(), SourceTrackingStatus::Observing);

        // "session-a" was never the controller's active session at all (started_controller only
        // installed "session-b") — this is the harmless-no-op shape a stale/duplicate caller
        // would produce.
        let result = controller.stop_session("session-a", h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
        assert!(result.is_none());
        assert_eq!(h.runtime.status(), SourceTrackingStatus::Observing, "an unrelated session_id's stop must never affect the real active session's runtime");
    }

    #[tokio::test]
    async fn stop_session_on_unknown_session_is_a_harmless_no_op() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = LiveShareSessionController::new();
        let result = controller.stop_session("never-started", h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn complete_session_is_terminal_and_idempotent() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = started_controller(&h, "s1").await;

        let snap = controller.complete_session("s1", h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await.unwrap();
        assert_eq!(snap.status, LiveShareSessionStatus::Completed);
        assert!(LiveShareSessionStatus::Completed.is_terminal());

        // A later stop attempt on an already-completed session must not flip it to Cancelled.
        let after_stop = controller.stop_session("s1", h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await.unwrap();
        assert_eq!(after_stop.status, LiveShareSessionStatus::Completed, "a terminal status must never be overwritten by another terminal status");
    }

    #[tokio::test]
    async fn fail_session_reaches_failed_and_is_terminal() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = started_controller(&h, "s1").await;

        let snap = controller.fail_session("s1", LiveShareStepErrorKind::VisionFailed, h.runtime.clone(), h.registry.clone(), h.overlay.clone()).await.unwrap();
        assert_eq!(snap.status, LiveShareSessionStatus::Failed);
        assert_eq!(snap.last_error_kind, Some(LiveShareStepErrorKind::VisionFailed));
        assert!(LiveShareSessionStatus::Failed.is_terminal());
    }

    // ============================================================================================
    // Provider-switch regression within one session (acceptance 27-29)
    // ============================================================================================

    #[tokio::test]
    async fn local_enhanced_local_stays_within_one_session() {
        let h = build_dual_harness(FakeVisionProvider::new(), FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = started_controller(&h, "s1").await;
        let registry_session_before = h.registry.current().await.unwrap().session_id.clone();

        // A tiny-lifetime overlay (rather than `h.overlay`'s 30s default) so each resolved
        // highlight auto-hides almost immediately: the Phase 8B self-capture-contamination guard
        // otherwise requires a genuinely *new* stable state before the next observation may
        // proceed, which this harness's static `FakeCaptureBackend` frames never produce. Once
        // nothing is showing, `perform_visual_guidance_request` takes the non-excluding path and
        // resolves against the same still-valid stable state — exactly what a fast real-world
        // Local -> Enhanced -> Local sequence over an unchanged screen would also do.
        let overlay_config = OverlayConfig::new(6.0, 10.0, 3.0, Duration::from_millis(1), Duration::from_millis(1), 0, Duration::from_millis(1)).unwrap();
        let overlay = Arc::new(OverlayManager::new(TestOverlayBackend::new(), overlay_config));

        for routing in [VisionRouting::Local, VisionRouting::Enhanced { api_key: Some("k".into()) }, VisionRouting::Local] {
            while overlay.is_showing().await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let snap = controller
                .submit_step("s1", "instr".into(), TargetIntent::new("Developer Mode").unwrap(), h.runtime.clone(), h.coordinate_mapper.clone(), overlay.clone(), routing)
                .await
                .unwrap();
            assert_eq!(snap.session_id, "s1");
            assert_eq!(snap.current_step.unwrap().status, LiveShareStepStatus::Resolved);
        }

        assert_eq!(h.registry.current().await.unwrap().session_id, registry_session_before, "no session restart across a provider switch");
        assert_eq!(h.runtime.current_generation(), 1, "no capture-source/generation restart across a provider switch");
    }

    // ============================================================================================
    // Snapshot privacy (acceptance 44-46)
    // ============================================================================================

    #[tokio::test]
    async fn snapshot_serialization_excludes_unsafe_fields() {
        let h = build_harness(FakeVisionProvider::new(), FakeAxProvider::new(developer_mode_nodes()));
        let controller = started_controller(&h, "s1").await;
        controller
            .submit_step("s1", "instr".into(), TargetIntent::new("Developer Mode").unwrap(), h.runtime.clone(), h.coordinate_mapper.clone(), h.overlay.clone(), VisionRouting::Local)
            .await
            .unwrap();

        let snap = controller.snapshot().await.unwrap();
        let value = serde_json::to_value(&snap).unwrap();
        let obj = value.as_object().unwrap();
        let allowed_keys = ["session_id", "goal", "status", "current_step", "last_error_kind"];
        for key in obj.keys() {
            assert!(allowed_keys.contains(&key.as_str()), "unexpected top-level snapshot field: {key}");
        }
        let json = value.to_string();
        for forbidden in ["api_key", "screenshot", "base64", "ax_tree", "Authorization"] {
            assert!(!json.contains(forbidden), "snapshot JSON must never contain {forbidden}: {json}");
        }
    }
}
