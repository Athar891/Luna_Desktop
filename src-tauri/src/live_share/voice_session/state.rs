//! Live Share 2.0 state machine (spec section E): two orthogonal axes rather than one
//! combinatorial mega-enum, because they change for genuinely different reasons and a consumer
//! (the edge overlay) only cares about one of them.
//!
//! - [`SessionPhase`]: the session's own lifecycle — connecting, active, stopping, terminal.
//! - [`Activity`]: what the assistant is doing right now, only meaningful while `Active` — this
//!   is exactly what drives the shared-source edge gradient's Listening/Thinking/Speaking state.
//! - [`TaskState`]: the current guidance task's progress — Idle, mid-guidance with a target, or
//!   awaiting a follow-up decision after completion. Independent of `Activity`: the assistant
//!   can be `Speaking` while `TaskState` is `AwaitingFollowUp`.
//!
//! All transition logic here is pure (no I/O, no async) — the controller is the only thing that
//! decides *when* a transition happens; this module only decides whether it's *legal*.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPhase {
    SelectingSource,
    Connecting,
    Active,
    Stopping,
    Stopped,
    Failed,
}

impl SessionPhase {
    /// Once terminal, a phase can never transition again — the session's generation must be
    /// bumped and a new session started instead. Mirrors `LiveShareSessionStatus::is_terminal`.
    pub fn is_terminal(self) -> bool {
        matches!(self, SessionPhase::Stopped | SessionPhase::Failed)
    }

    pub fn can_transition_to(self, next: SessionPhase) -> bool {
        use SessionPhase::*;
        if self.is_terminal() {
            return false;
        }
        matches!(
            (self, next),
            (SelectingSource, Connecting)
                | (SelectingSource, Stopped) // picker cancelled
                | (SelectingSource, Failed)
                | (Connecting, Active)
                | (Connecting, Failed)
                | (Connecting, Stopping) // manual stop while still connecting
                | (Active, Stopping)
                | (Active, Failed)
                | (Stopping, Stopped)
                | (Stopping, Failed)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Listening,
    Thinking,
    Speaking,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TaskState {
    Idle,
    Guiding { target_description: String },
    AwaitingFollowUp,
}

impl TaskState {
    /// Whether the current state carries a live target overlay that a screen-change or new
    /// guidance decision must invalidate.
    pub fn has_active_target(&self) -> bool {
        matches!(self, TaskState::Guiding { .. })
    }
}

/// One metadata-only snapshot emitted to the frontend on every transition (spec: session/turn
/// ids, state labels — never content). `Serialize` derive lives here since this is the one type
/// in this module that crosses the Tauri event boundary.
///
/// `presentation` (Phase 9G) is the one authoritative UX status label, computed by
/// `presentation::presentation_state` from `phase`/`activity`/`task_state` plus the two
/// additional runtime facts below — it never carries information `phase`/`activity`/`task_state`
/// didn't already have, it only ranks them for display. Frontend code must render `presentation`,
/// never re-derive its own status from `phase`/`activity`/`task_state` combinations.
#[derive(Debug, Clone, serde::Serialize)]
pub struct VoiceSessionSnapshot {
    pub session_id: String,
    pub generation: u64,
    pub phase: &'static str,
    pub activity: &'static str,
    pub task_state: &'static str,
    pub presentation: &'static str,
}

impl SessionPhase {
    pub fn label(self) -> &'static str {
        match self {
            SessionPhase::SelectingSource => "selecting_source",
            SessionPhase::Connecting => "connecting",
            SessionPhase::Active => "active",
            SessionPhase::Stopping => "stopping",
            SessionPhase::Stopped => "stopped",
            SessionPhase::Failed => "failed",
        }
    }
}

impl Activity {
    pub fn label(self) -> &'static str {
        match self {
            Activity::Listening => "listening",
            Activity::Thinking => "thinking",
            Activity::Speaking => "speaking",
        }
    }
}

impl TaskState {
    pub fn label(&self) -> &'static str {
        match self {
            TaskState::Idle => "idle",
            TaskState::Guiding { .. } => "guiding",
            TaskState::AwaitingFollowUp => "awaiting_follow_up",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn happy_path_transitions_are_legal() {
        use SessionPhase::*;
        assert!(SelectingSource.can_transition_to(Connecting));
        assert!(Connecting.can_transition_to(Active));
        assert!(Active.can_transition_to(Stopping));
        assert!(Stopping.can_transition_to(Stopped));
    }

    #[test]
    fn picker_cancellation_goes_straight_to_stopped() {
        assert!(SessionPhase::SelectingSource.can_transition_to(SessionPhase::Stopped));
    }

    #[test]
    fn terminal_phases_accept_no_further_transitions() {
        use SessionPhase::*;
        for terminal in [Stopped, Failed] {
            for next in [SelectingSource, Connecting, Active, Stopping, Stopped, Failed] {
                assert!(!terminal.can_transition_to(next), "{terminal:?} -> {next:?} must be illegal");
            }
        }
    }

    #[test]
    fn cannot_skip_connecting_to_go_directly_active() {
        assert!(!SessionPhase::SelectingSource.can_transition_to(SessionPhase::Active));
    }

    #[test]
    fn cannot_re_enter_selecting_source_once_connecting() {
        assert!(!SessionPhase::Connecting.can_transition_to(SessionPhase::SelectingSource));
    }

    #[test]
    fn manual_stop_while_still_connecting_is_legal() {
        assert!(SessionPhase::Connecting.can_transition_to(SessionPhase::Stopping));
    }

    #[test]
    fn task_state_labels_are_stable_for_frontend_matching() {
        assert_eq!(TaskState::Idle.label(), "idle");
        assert_eq!(TaskState::Guiding { target_description: "x".into() }.label(), "guiding");
        assert_eq!(TaskState::AwaitingFollowUp.label(), "awaiting_follow_up");
    }

    #[test]
    fn only_guiding_carries_an_active_target() {
        assert!(!TaskState::Idle.has_active_target());
        assert!(TaskState::Guiding { target_description: "General".into() }.has_active_target());
        assert!(!TaskState::AwaitingFollowUp.has_active_target());
    }
}
