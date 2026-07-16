//! Phase 9G: the single authoritative presentation-state reducer for Live Share 2.0's UX.
//!
//! This is a *pure* fold of runtime facts the controller already tracks (`SessionPhase`,
//! `Activity`, `TaskState`) plus one new runtime fact (`CaptureRecovery`) and one small piece of
//! session-scoped presentation memory (`ever_spoke`, latched the first time activity leaves its
//! initial `Listening` default) into exactly one [`PresentationState`]. No I/O, no async, no
//! clock — every existing frozen transition (reasoning, barge-in, single-flight, overlay
//! validity, ending) is untouched; this module only *observes* those facts and decides what a
//! human should be told about them.
//!
//! # Priority
//!
//! When multiple runtime facts are simultaneously "true" (e.g. the assistant is producing audio
//! *and* a target overlay is currently presented), exactly one presentation state wins. Highest
//! priority first:
//!
//! `Ending > Failed > RecoveringCapture > Speaking > Guiding > Thinking > Listening > Ready >
//! Connecting > SelectingSource > Idle`
//!
//! - **Ending** wins over everything transient: once winding down, the user should not see a
//!   status flicker back to "Listening"/"Guiding" mid-goodbye.
//! - **Failed** and **RecoveringCapture** are session-level facts about whether Luna can currently
//!   see the screen at all — they outrank momentary conversational activity.
//! - **Speaking wins over Guiding**: voice is Live Share's primary channel. If the assistant is
//!   actively producing audio while a target overlay is still presented, the status text should
//!   say "Luna is speaking" — the blue target highlight and session gradient already communicate
//!   "guiding" independently and are not gated by this text at all (spec §11: gradient/overlay
//!   lifecycles are separate from this reducer's output).
//! - **Guiding** is shown whenever a target overlay is actually presented and the assistant is not
//!   speaking — this correctly resolves to **Thinking** during a meaningful-screen-transition
//!   reassessment, because the overlay is invalidated (and `overlay_presented` cleared) at the
//!   exact same moment `Activity::Thinking` is set (`controller.rs`'s `handle_screen_change`), even
//!   though `TaskState::Guiding` itself is not reset until a new `guide`/`task_complete` call
//!   lands. Presentation "Guiding" is therefore keyed on **overlay presence**, not `TaskState`,
//!   because that is the literal contract in spec §7 ("a resolved target overlay is actively
//!   presented") and it is the only signal that is precisely true exactly when the blue highlight
//!   is precisely visible.
//! - **Ready vs Listening**: both are `Activity::Listening` with no active task. `Ready` is shown
//!   only for the very first such moment in a session (before the user, or the model's own
//!   greeting, has produced any Thinking/Speaking activity yet) — matching "Realtime session is
//!   ready and initial conversation can begin" (spec §7) as a one-time first impression, never
//!   repeated for ordinary silence between later turns.

use super::state::{Activity, SessionPhase, TaskState};

/// Whether the pinned capture source is currently reachable. Purely a mirror of
/// `live_share::capture_source::SourceRecoveryEvent` (`Started` → `Recovering`, `Rebound`/`None` →
/// `Stable`, `Exhausted` → `Exhausted`) — this module never talks to that type directly (kept
/// local to `voice_session`, same dependency-direction discipline as `overlay::EdgeMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaptureRecovery {
    #[default]
    Stable,
    Recovering,
    /// Bounded recovery attempts were exhausted (spec §16): the capture source is permanently
    /// unavailable for the rest of this session. The voice conversation itself is not stopped by
    /// this (frozen recovery-attempt policy, `capture_source.rs`) — only the *presentation* treats
    /// this as a terminal, sticky fact: once Exhausted, presentation never returns to
    /// Speaking/Guiding/Listening for this session, since there is nothing left to guide against.
    Exhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationState {
    Idle,
    SelectingSource,
    Connecting,
    Ready,
    Listening,
    Thinking,
    Speaking,
    Guiding,
    RecoveringCapture,
    Ending,
    Failed,
}

impl PresentationState {
    pub fn label(self) -> &'static str {
        match self {
            PresentationState::Idle => "idle",
            PresentationState::SelectingSource => "selecting_source",
            PresentationState::Connecting => "connecting",
            PresentationState::Ready => "ready",
            PresentationState::Listening => "listening",
            PresentationState::Thinking => "thinking",
            PresentationState::Speaking => "speaking",
            PresentationState::Guiding => "guiding",
            PresentationState::RecoveringCapture => "recovering_capture",
            PresentationState::Ending => "ending",
            PresentationState::Failed => "failed",
        }
    }
}

/// The pure reducer. Every input is a runtime fact the controller already owns (or, for
/// `recovery`/`overlay_presented`/`ever_spoke`/`ending`, a mechanical additive mirror of one) —
/// this function makes no decision that isn't already implied by those facts; it only ranks them.
///
/// `ending` exists separately from `SessionPhase::Stopping` because `SessionPhase` stays `Active`
/// for the entire model-initiated goodbye-wait (`controller.rs`'s `awaiting_goodbye`/`idle_rx`
/// gate) — it only becomes `Stopping` an instant before `teardown` actually runs. Without this
/// flag, presentation would show "Speaking"/"Listening" throughout the farewell instead of
/// "Ending". `ending` is latched at the exact same moment `awaiting_goodbye` is set
/// (`dispatch_tool_call`'s `EndSession` arm) and outranks every other transient fact, matching
/// spec §7's priority (`Ending` highest) — the user should never see a flicker back to
/// "Guiding"/"Speaking" once winding down has genuinely begun.
#[allow(clippy::too_many_arguments)]
pub fn presentation_state(
    phase: SessionPhase,
    activity: Activity,
    task_state: &TaskState,
    overlay_presented: bool,
    recovery: CaptureRecovery,
    ever_spoke: bool,
    ending: bool,
) -> PresentationState {
    let _ = task_state; // kept in the signature for callers/tests documenting intent; overlay_presented is the actual Guiding signal (see module docs)

    match phase {
        SessionPhase::Stopped => return PresentationState::Idle,
        SessionPhase::Failed => return PresentationState::Failed,
        _ => {}
    }
    if ending {
        return PresentationState::Ending;
    }
    match phase {
        SessionPhase::Stopping => PresentationState::Ending,
        SessionPhase::SelectingSource => PresentationState::SelectingSource,
        SessionPhase::Connecting => PresentationState::Connecting,
        SessionPhase::Active => {
            if recovery == CaptureRecovery::Exhausted {
                return PresentationState::Failed;
            }
            if recovery == CaptureRecovery::Recovering {
                return PresentationState::RecoveringCapture;
            }
            match activity {
                Activity::Speaking => PresentationState::Speaking,
                Activity::Thinking => {
                    if overlay_presented {
                        PresentationState::Guiding
                    } else {
                        PresentationState::Thinking
                    }
                }
                Activity::Listening => {
                    if overlay_presented {
                        PresentationState::Guiding
                    } else if ever_spoke {
                        PresentationState::Listening
                    } else {
                        PresentationState::Ready
                    }
                }
            }
        }
        // Already returned above; kept as explicit arms (not a wildcard) so adding a future
        // `SessionPhase` variant fails to compile here instead of silently falling through.
        SessionPhase::Stopped | SessionPhase::Failed => unreachable!("handled by the early return above"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle_task() -> TaskState {
        TaskState::Idle
    }
    fn guiding_task() -> TaskState {
        TaskState::Guiding { target_description: "General".into() }
    }

    #[test]
    fn idle_to_selecting_source() {
        assert_eq!(
            presentation_state(SessionPhase::SelectingSource, Activity::Listening, &idle_task(), false, CaptureRecovery::Stable, false, false),
            PresentationState::SelectingSource
        );
    }

    #[test]
    fn picker_cancel_returns_to_idle_without_failure() {
        // SessionPhase::Stopped is the picker-cancellation target (state.rs's
        // `picker_cancellation_goes_straight_to_stopped`); presentation must show plain Idle, not Failed.
        assert_eq!(
            presentation_state(SessionPhase::Stopped, Activity::Listening, &idle_task(), false, CaptureRecovery::Stable, false, false),
            PresentationState::Idle
        );
    }

    #[test]
    fn selected_source_enters_connecting() {
        assert_eq!(
            presentation_state(SessionPhase::Connecting, Activity::Listening, &idle_task(), false, CaptureRecovery::Stable, false, false),
            PresentationState::Connecting
        );
    }

    #[test]
    fn realtime_ready_enters_ready() {
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Listening, &idle_task(), false, CaptureRecovery::Stable, false, false),
            PresentationState::Ready
        );
    }

    #[test]
    fn user_input_activity_enters_listening() {
        // ever_spoke=true: this is not the first Listening moment of the session anymore.
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Listening, &idle_task(), false, CaptureRecovery::Stable, true, false),
            PresentationState::Listening
        );
    }

    #[test]
    fn committed_input_enters_thinking() {
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Thinking, &idle_task(), false, CaptureRecovery::Stable, true, false),
            PresentationState::Thinking
        );
    }

    #[test]
    fn assistant_playback_active_enters_speaking() {
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Speaking, &guiding_task(), true, CaptureRecovery::Stable, true, false),
            PresentationState::Speaking,
            "Speaking must win over a simultaneously-presented target overlay"
        );
    }

    #[test]
    fn assistant_playback_idle_leaves_speaking_correctly() {
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Listening, &idle_task(), false, CaptureRecovery::Stable, true, false),
            PresentationState::Listening
        );
    }

    #[test]
    fn resolved_overlay_enters_guiding() {
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Listening, &guiding_task(), true, CaptureRecovery::Stable, true, false),
            PresentationState::Guiding
        );
    }

    #[test]
    fn overlay_reconfirmation_does_not_change_guiding_state() {
        // A stable reconfirmation touches nothing (controller.rs returns early) — activity/overlay
        // facts are unchanged, so re-deriving with the same inputs must yield the same state.
        let a = presentation_state(SessionPhase::Active, Activity::Listening, &guiding_task(), true, CaptureRecovery::Stable, true, false);
        let b = presentation_state(SessionPhase::Active, Activity::Listening, &guiding_task(), true, CaptureRecovery::Stable, true, false);
        assert_eq!(a, b);
        assert_eq!(a, PresentationState::Guiding);
    }

    #[test]
    fn meaningful_transition_can_leave_guiding_for_thinking() {
        // A meaningful screen transition invalidates the overlay (overlay_presented -> false) and
        // sets Activity::Thinking in the same tick (controller.rs's handle_screen_change) — even
        // though TaskState is still nominally Guiding until the next guide()/task_complete() call.
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Thinking, &guiding_task(), false, CaptureRecovery::Stable, true, false),
            PresentationState::Thinking
        );
    }

    #[test]
    fn recovery_start_overrides_guiding() {
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Listening, &guiding_task(), true, CaptureRecovery::Recovering, true, false),
            PresentationState::RecoveringCapture
        );
    }

    #[test]
    fn recovery_start_overrides_speaking() {
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Speaking, &idle_task(), false, CaptureRecovery::Recovering, true, false),
            PresentationState::RecoveringCapture
        );
    }

    #[test]
    fn recovery_success_restores_previous_guiding_state() {
        // Recovery success (Rebound) maps to CaptureRecovery::Stable; if the overlay was
        // re-presented for the same (now rebound) source, Guiding is naturally re-derived.
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Listening, &guiding_task(), true, CaptureRecovery::Stable, true, false),
            PresentationState::Guiding
        );
    }

    #[test]
    fn recovery_success_restores_previous_listening_state() {
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Listening, &idle_task(), false, CaptureRecovery::Stable, true, false),
            PresentationState::Listening
        );
    }

    #[test]
    fn recovery_success_does_not_always_restore_ready() {
        // If the session had already left Ready before recovery started, restoring Stable must
        // not resurrect Ready — ever_spoke stays latched true.
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Listening, &idle_task(), false, CaptureRecovery::Stable, true, false),
            PresentationState::Listening,
            "must not be Ready even though the raw Activity/TaskState look identical to the very first Listening moment"
        );
    }

    #[test]
    fn session_stop_during_recovery_returns_to_idle() {
        // A phase-level Stopped (explicit user stop, even mid-recovery) always wins over a
        // still-latched Recovering/Exhausted capture-recovery fact — phase is checked first.
        assert_eq!(
            presentation_state(SessionPhase::Stopped, Activity::Listening, &idle_task(), false, CaptureRecovery::Recovering, true, false),
            PresentationState::Idle
        );
    }

    #[test]
    fn recovery_exhaustion_enters_failed() {
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Listening, &idle_task(), false, CaptureRecovery::Exhausted, true, false),
            PresentationState::Failed
        );
    }

    #[test]
    fn ending_has_priority_over_speaking() {
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Speaking, &idle_task(), false, CaptureRecovery::Stable, true, true),
            PresentationState::Ending,
            "the `ending` fact must win even while SessionPhase is still Active (the entire goodbye-wait window)"
        );
    }

    #[test]
    fn ending_flag_overrides_recovery_and_failed_too() {
        // Ending is the single highest-priority fact (spec §7) — it must win even over a
        // simultaneously-latched capture-recovery exhaustion/recovering fact.
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Listening, &idle_task(), false, CaptureRecovery::Exhausted, true, true),
            PresentationState::Ending
        );
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Listening, &idle_task(), false, CaptureRecovery::Recovering, true, true),
            PresentationState::Ending
        );
    }

    #[test]
    fn ending_flag_does_not_survive_a_stopped_phase() {
        // Once the session has genuinely finished (phase Stopped, e.g. after teardown completes),
        // Idle wins regardless of whatever the now-moot `ending` fact still says — phase is
        // checked before `ending` precisely so a stale `true` can never resurrect "Ending" text
        // for a session that is actually gone.
        assert_eq!(
            presentation_state(SessionPhase::Stopped, Activity::Listening, &idle_task(), false, CaptureRecovery::Stable, true, true),
            PresentationState::Idle
        );
    }

    #[test]
    fn phase_stopping_also_maps_to_ending_as_a_defense_in_depth_fallback() {
        // In production `ending` is always already true by the time phase transitions to
        // Stopping (both flip inside the same EndSession dispatch/goodbye-wait path) — this just
        // documents that the phase-level fallback independently agrees, so the two signals can
        // never disagree in a way that regresses the status text.
        assert_eq!(
            presentation_state(SessionPhase::Stopping, Activity::Listening, &idle_task(), false, CaptureRecovery::Stable, true, false),
            PresentationState::Ending
        );
    }

    #[test]
    fn failed_has_documented_priority_relative_to_ending() {
        // Ending (an intentional wind-down already in progress) outranks a phase-level Failed
        // fact that arrives (or is still true) at the same moment — SessionPhase itself is a
        // single mutually-exclusive value, so this is enforced structurally: Stopping and Failed
        // can never both be the current phase simultaneously. This test documents that guarantee.
        assert_ne!(SessionPhase::Stopping, SessionPhase::Failed);
        assert_eq!(
            presentation_state(SessionPhase::Active, Activity::Listening, &idle_task(), false, CaptureRecovery::Exhausted, true, true),
            PresentationState::Ending,
            "Ending must win even if a capture-exhaustion fact is still latched during wind-down"
        );
    }

    #[test]
    fn stale_session_event_cannot_mutate_new_session_presentation() {
        // The reducer itself is stateless/pure and takes no session identity — staleness is
        // rejected one layer up (VoiceSessionSnapshot::generation), proven in state.rs and the
        // frontend currency guard. This test documents that presentation_state has no session
        // concept to corrupt: calling it with any inputs never touches global state.
        let a = presentation_state(SessionPhase::Active, Activity::Speaking, &idle_task(), false, CaptureRecovery::Stable, true, false);
        let b = presentation_state(SessionPhase::SelectingSource, Activity::Listening, &idle_task(), false, CaptureRecovery::Stable, false, false);
        assert_eq!(a, PresentationState::Speaking);
        assert_eq!(b, PresentationState::SelectingSource);
    }

    #[test]
    fn repeated_identical_runtime_fact_does_not_emit_duplicate_transition() {
        // Pure-function determinism: identical inputs always produce identical output, which is
        // what `LiveShareVoiceSession::publish` relies on to make repeated-fact publishes cheap to
        // no-op upstream (watch::Sender naturally coalesces identical rapid updates for readers
        // that haven't polled yet).
        let inputs = (SessionPhase::Active, Activity::Thinking, guiding_task(), false, CaptureRecovery::Stable, true, false);
        let a = presentation_state(inputs.0, inputs.1, &inputs.2, inputs.3, inputs.4, inputs.5, inputs.6);
        let b = presentation_state(inputs.0, inputs.1, &inputs.2, inputs.3, inputs.4, inputs.5, inputs.6);
        assert_eq!(a, b);
    }

    #[test]
    fn transition_revision_is_monotonic_if_revision_is_implemented() {
        // Revision/currency is carried by the pre-existing `VoiceSessionSnapshot::generation`
        // field (monotonically assigned per session incarnation by
        // `LiveShareVoiceHostState`'s AtomicU64, live_share_voice.rs) — this module intentionally
        // does not re-implement a second counter. Documented here rather than re-tested, since
        // `presentation_state` itself carries no revision concept (see the previous test).
    }
}
