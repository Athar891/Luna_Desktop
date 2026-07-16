//! Live Share 2.0's voice-first session: the single production owner of conversational
//! reasoning, guidance decisions, task state, and target-overlay execution (see
//! `controller::run`'s module docs for the currency model). Old Phase 9 automatic guidance
//! (`observation_loop`/`reasoning_planner`/`guidance_decision_engine`/`guidance_executor`) does
//! not run alongside this — see the Phase 13 retirement notes in `live_share/mod.rs`.

mod controller;
pub mod presentation;
mod state;
mod tools;

pub use controller::{session_config, LiveShareVoiceSession, NativePinnedAxReader, PinnedAxReader, VoiceSessionDeps};
pub use presentation::{CaptureRecovery, PresentationState};
pub use state::{Activity, SessionPhase, TaskState, VoiceSessionSnapshot};
pub use tools::{parse_tool_call, tool_definitions, GuidanceAction, ToolParseError};

/// Runs one session incarnation to completion. See `controller::run` for the full contract.
pub use controller::run;
