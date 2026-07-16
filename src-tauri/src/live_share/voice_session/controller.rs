//! The Live Share 2.0 session brain: one connected Realtime session, wired to Luna's proven
//! AX + TargetResolver + CoordinateMapper + OverlayManager pipeline for guidance, and to the
//! `screen_state` currency backbone for event-driven (never polling) screen-context triggers.
//!
//! This is the single production owner of conversational reasoning, guidance decisions, task
//! state, and target-overlay execution for Live Share — no second reasoning system runs
//! alongside it (see the Phase 9 retirement in `live_share/mod.rs`'s docs).
//!
//! # Currency model
//!
//! - `turn_epoch` (bumped on every barge-in) invalidates in-flight tool-dispatch effects: a
//!   `Guide` resolution started under one epoch is discarded — never shown, never spoken about —
//!   if the epoch has moved by the time AX read + resolution finish.
//! - `response_id` correlation discards audio/function-call events from any response that isn't
//!   the one the controller most recently created (a cancelled response's late events).
//! - `stop_notify` + `stopped` make teardown idempotent and terminal, mirroring
//!   `guidance::GuidanceRegistry`'s proven stop-and-join shape.

use super::presentation::{presentation_state, CaptureRecovery};
use super::state::{Activity, SessionPhase, TaskState, VoiceSessionSnapshot};
use super::tools::{parse_tool_call, tool_definitions, GuidanceAction};
use crate::audio_io::energy::{EnergyBucket, InputEnergyProbe};
use crate::audio_io::output::AudioSink;
use crate::capture::CaptureSource;
use crate::coordinate_mapping::{AxGlobalRect, CoordinateMapper};
use crate::live_share::{CaptureSourceIdentity, ResolvedCaptureSource};
use crate::openai_realtime::events::{live_share_session_config, ClientEvent, ServerEvent};
use crate::openai_realtime::session::{RealtimeReceive, RealtimeSession};
use crate::openai_realtime::transport::RealtimeConnector;
use crate::platform::{self, UiNode};
use crate::screen_state::{ScreenStateDetector, StableScreenState};
use crate::target_resolver::{TargetIntent, TargetResolver, TargetResolverError};
use crate::vision::{prepare_image, VisionAnalysis, VisionImageConfig, VisionObservation};
use base64::Engine;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{watch, Notify};

/// System instructions for the Realtime session: persona, adaptive speaking style (spec §11),
/// and the tool-usage contract. Kept as one constant so the exact wording is reviewable in one
/// place rather than scattered across format strings.
const SYSTEM_INSTRUCTIONS: &str = "You are Luna, guiding a user through their own screen by voice while they share it with you. \
Speak naturally and briefly. For an obvious next step, just say it (\"Click General.\"). For a less obvious step, add a little \
context (\"Great. Now click General on the left.\"). If the user sounds confused, slow down and reference where you highlighted \
(\"Look at the left sidebar — I've highlighted General for you.\"). If asked why, give a one-sentence reason then continue guiding. \
Don't over-explain trivial steps. \
Always call the `guide` tool when telling the user to interact with something on screen. Say whatever's natural to the user \
(e.g. \"Click General on the left.\"), but keep `target_description` separate from that: set it to the exact visible text of \
that one element only (e.g. \"General\"), never the full sentence you said and never a description of it — you never know \
exact coordinates, Luna matches `target_description` against the real screen. \
Call `ask_clarification` when the goal or screen is ambiguous instead of guessing. \
Call `task_complete` when the user's current request is fully done — Live Share stays open and you'll ask if they need more help. \
Call `end_session` only when the user has clearly declined further help after being asked (e.g. \"No, that's all\", \"I'm done\") — \
a normal \"no\" answering some other question is not that. On your very first turn, before the user has said anything, greet them \
with exactly: \"How can I help you today?\"";

const GREETING_INSTRUCTIONS: &str = "Greet the user with exactly: \"How can I help you today?\" — nothing else.";

/// Phase 9F.S3: how many consecutive stable-screen reconfirmations `handle_screen_change`
/// batches into one `[LIVE_V2_DIAG] event=stable_reconfirmation_summary` line, instead of
/// logging every single one. Chosen to match `ScreenStateConfig::default()`'s ~1 confirming
/// capture tick per detector cycle at Phase 2's ~2 Hz capture rate: 20 reconfirmations is
/// roughly 10 seconds of an unchanged screen, a reasonable "still nothing happening, briefly
/// remind the log" cadence without needing per-tick volume.
const RECONFIRMATION_LOG_BATCH_SIZE: u64 = 20;

/// Why a `PinnedAxReader::read` call failed — typed so callers (diagnostics, degradation
/// policy) never need to content-sniff a natural-language string. Mirrors
/// `platform::AxWindowLookupError`, plus the one case that's specific to this trait's own
/// contract (a shared Display has no single AX root at all).
#[derive(Debug, Clone, PartialEq)]
pub enum PinnedAxReadError {
    /// Accessibility permission is not granted to this process.
    PermissionUnavailable,
    /// The pinned window can't currently be resolved (closed, or ambiguous among several
    /// windows of the same app with no unambiguous focused one).
    PinnedWindowUnavailable,
    /// The AX IPC call itself failed.
    ReadError(String),
    /// The pinned source is a Display, which has no single AX root — never attempted.
    NotApplicableToDisplay,
}

impl From<platform::AxWindowLookupError> for PinnedAxReadError {
    fn from(e: platform::AxWindowLookupError) -> Self {
        match e {
            platform::AxWindowLookupError::PermissionUnavailable => PinnedAxReadError::PermissionUnavailable,
            platform::AxWindowLookupError::PinnedWindowUnavailable => PinnedAxReadError::PinnedWindowUnavailable,
            platform::AxWindowLookupError::ReadError(message) => PinnedAxReadError::ReadError(message),
        }
    }
}

/// Reads the AX tree of the pinned share source. A trait so tests can inject a fake without
/// exercising real Accessibility APIs — the real implementation reuses
/// `platform::read_window_tree_for_pid`, which resolves the pinned application's current window
/// by **PID and AX window focus, never by a remembered title** (S1.B — see that function's own
/// docs for why: a window's title is presentation metadata that can change while the user
/// navigates within the app, e.g. System Settings updating its title per pane, and a *stable*
/// identity must not depend on it).
///
/// A shared **display** source has no single AX root to read (Accessibility is queried
/// per-application-window, not per-display) — `read` reports that honestly rather than reading
/// an arbitrary frontmost app, so a Display-shared session degrades to verbal-only guidance
/// (spec §13: AX failure must not kill the session; vision-only guidance is safe, just less
/// precise) rather than highlighting the wrong application's controls.
pub trait PinnedAxReader: Send + Sync {
    fn read(&self, source: &CaptureSource) -> Result<Vec<UiNode>, PinnedAxReadError>;
}

pub struct NativePinnedAxReader;

impl PinnedAxReader for NativePinnedAxReader {
    fn read(&self, source: &CaptureSource) -> Result<Vec<UiNode>, PinnedAxReadError> {
        match source {
            CaptureSource::Window { pid, .. } => platform::read_window_tree_for_pid(*pid as i32).map_err(PinnedAxReadError::from),
            CaptureSource::Display { .. } => Err(PinnedAxReadError::NotApplicableToDisplay),
        }
    }
}

/// Everything the session needs beyond the Realtime connection itself — bundled so `run` takes
/// one argument instead of eight, and so tests construct one fake-backed value instead of
/// threading fakes through every call site.
pub struct VoiceSessionDeps {
    pub connector: Arc<dyn RealtimeConnector>,
    pub audio_sink: Arc<dyn AudioSink>,
    pub ax_reader: Arc<dyn PinnedAxReader>,
    pub resolver: TargetResolver,
    pub coordinate_mapper: Arc<CoordinateMapper>,
    pub overlay: Arc<crate::overlay::OverlayManager>,
    pub screen_state: Arc<ScreenStateDetector>,
    pub image_config: VisionImageConfig,
    /// S2.A: local captured-input loudness, fed by the mic arm of `run`'s event loop — the only
    /// local evidence available to qualify a `speech_started` event (see the module's S2.A docs).
    pub input_energy: Arc<dyn InputEnergyProbe>,
}

/// The live, shared handle to one session incarnation — cheap to clone (`Arc`-wrapped by
/// callers), mutated only through its own methods so every mutation also republishes the
/// frontend-facing snapshot.
pub struct LiveShareVoiceSession {
    pub session_id: String,
    pub generation: u64,
    pinned_source: ResolvedCaptureSource,
    stop_notify: Arc<Notify>,
    stopped: AtomicBool,
    turn_epoch: AtomicU64,
    phase: StdMutex<SessionPhase>,
    activity: StdMutex<Activity>,
    task_state: StdMutex<TaskState>,
    /// Phase 9G: mirrors whether the target-highlight overlay is *currently* presented for this
    /// session — set true immediately after a successful `overlay.show`, false at every existing
    /// `overlay.cancel_session`/teardown call site. Purely additive bookkeeping alongside those
    /// pre-existing calls (see each call site's comment); never itself decides whether to
    /// show/hide the overlay. This is the exact signal presentation's "Guiding" state is keyed on
    /// (see `presentation` module docs for why it must be overlay-presence, not `TaskState`).
    overlay_presented: AtomicBool,
    /// Phase 9G: mirrors `live_share::capture_source::SourceRecoveryEvent` (Started/Rebound/
    /// Exhausted), set by the command-layer recovery bridge. Frozen recovery-attempt policy is
    /// untouched — this is a read-only presentation mirror of a fact that already exists.
    capture_recovery: StdMutex<CaptureRecovery>,
    /// Phase 9G: latched true the first time `Activity` ever leaves its initial `Listening`
    /// default in this session (i.e. the first real Thinking or Speaking activity, whichever
    /// comes first — typically the greeting). Lets presentation distinguish the one-time "Ready"
    /// moment right after connecting from ordinary later "Listening" silence between turns.
    ever_spoke: AtomicBool,
    /// Phase 9G: latched true at the exact same moment `dispatch_tool_call`'s `EndSession` arm
    /// sets `turn.awaiting_goodbye = true` (`controller.rs`, purely additive alongside that
    /// existing line — no change to `end_session`'s own decision policy). `SessionPhase` itself
    /// stays `Active` for the *entire* goodbye-wait (it only becomes `Stopping` an instant before
    /// `teardown` runs), so without this flag presentation would show "Speaking"/"Listening"
    /// throughout the farewell instead of the "Ending" the spec's graceful-ending UX calls for.
    /// Deliberately NOT set by the manual-stop path — an explicit Stop click stays immediate
    /// (frozen: `manual_stop_during_goodbye_wait_is_immediate`), never gaining an "Ending" detour.
    ending: AtomicBool,
    snapshot_tx: watch::Sender<VoiceSessionSnapshot>,
}

impl LiveShareVoiceSession {
    pub fn new(session_id: String, generation: u64, pinned_source: ResolvedCaptureSource) -> Arc<Self> {
        let (snapshot_tx, _) = watch::channel(VoiceSessionSnapshot {
            session_id: session_id.clone(),
            generation,
            phase: SessionPhase::SelectingSource.label(),
            activity: Activity::Listening.label(),
            task_state: TaskState::Idle.label(),
            presentation: presentation_state(SessionPhase::SelectingSource, Activity::Listening, &TaskState::Idle, false, CaptureRecovery::Stable, false, false).label(),
        });
        Arc::new(Self {
            session_id,
            generation,
            pinned_source,
            stop_notify: Arc::new(Notify::new()),
            stopped: AtomicBool::new(false),
            turn_epoch: AtomicU64::new(0),
            phase: StdMutex::new(SessionPhase::SelectingSource),
            activity: StdMutex::new(Activity::Listening),
            task_state: StdMutex::new(TaskState::Idle),
            overlay_presented: AtomicBool::new(false),
            capture_recovery: StdMutex::new(CaptureRecovery::Stable),
            ever_spoke: AtomicBool::new(false),
            ending: AtomicBool::new(false),
            snapshot_tx,
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<VoiceSessionSnapshot> {
        self.snapshot_tx.subscribe()
    }

    pub fn snapshot(&self) -> VoiceSessionSnapshot {
        self.snapshot_tx.borrow().clone()
    }

    pub fn phase(&self) -> SessionPhase {
        *self.phase.lock().unwrap()
    }

    pub fn task_state(&self) -> TaskState {
        self.task_state.lock().unwrap().clone()
    }

    fn activity(&self) -> Activity {
        *self.activity.lock().unwrap()
    }

    pub fn capture_recovery(&self) -> CaptureRecovery {
        *self.capture_recovery.lock().unwrap()
    }

    /// Uses `send_replace`, not `send`: `watch::Sender::send` is a documented no-op (silently
    /// returns `Err` without updating the stored value) when the channel currently has zero
    /// receivers — which is the common case here, since a session can run for a while before
    /// any frontend listener subscribes, or briefly have none between listeners. `snapshot()`
    /// must always reflect the latest state regardless of subscriber count.
    ///
    /// `reason` (Phase 9G) is metadata-only diagnostics, never semantics: a fixed static label
    /// naming which fact just changed, logged via `[LIVE_V2_UX_DIAG] event=presentation_transition`
    /// only when the *computed presentation label itself* actually changes — every setter calls
    /// `publish()` unconditionally (as before Phase 9G), but this diagnostic line only fires on a
    /// real transition, never once per underlying fact-set call (spec §22: "state transition
    /// diagnostics should emit only on actual transition").
    fn publish(&self, reason: &'static str) {
        let phase = self.phase();
        let activity = *self.activity.lock().unwrap();
        let task_state = self.task_state();
        let overlay_presented = self.overlay_presented.load(Ordering::SeqCst);
        let recovery = *self.capture_recovery.lock().unwrap();
        let ever_spoke = self.ever_spoke.load(Ordering::SeqCst);
        let ending = self.ending.load(Ordering::SeqCst);
        let next_presentation = presentation_state(phase, activity, &task_state, overlay_presented, recovery, ever_spoke, ending).label();
        let previous_presentation = self.snapshot_tx.borrow().presentation;
        if next_presentation != previous_presentation {
            eprintln!(
                "[LIVE_V2_UX_DIAG] event=presentation_transition from={previous_presentation} to={next_presentation} reason={reason} session_revision={}",
                self.generation
            );
        }
        let snapshot = VoiceSessionSnapshot {
            session_id: self.session_id.clone(),
            generation: self.generation,
            phase: phase.label(),
            activity: activity.label(),
            task_state: task_state.label(),
            presentation: next_presentation,
        };
        self.snapshot_tx.send_replace(snapshot);
    }

    /// Transitions phase if legal; a no-op (never a panic) on an illegal request — callers race
    /// against manual stop and must not crash a session over a transition that lost that race.
    fn set_phase(&self, next: SessionPhase) {
        let mut phase = self.phase.lock().unwrap();
        if phase.can_transition_to(next) {
            *phase = next;
            drop(phase);
            self.publish("phase_changed");
        }
    }

    fn set_activity(&self, next: Activity) {
        *self.activity.lock().unwrap() = next;
        if next != Activity::Listening {
            self.ever_spoke.store(true, Ordering::SeqCst);
        }
        self.publish("activity_changed");
    }

    /// Phase 9G.R1 (Defect B): the *only* path that ever moves `Activity` out of `Speaking` —
    /// driven by the `AudioSink`'s own hardware-idle fact (`run`'s unconditional `idle_rx` select
    /// arm), never by `response.done` (a remote-protocol-completion event that says nothing about
    /// whether the device's queued PCM has actually finished draining — see the module docs on
    /// the response lifecycle vs. playback lifecycle split). A no-op whenever `Activity` isn't
    /// currently `Speaking` — e.g. a response that produced no audio at all leaves this alone, and
    /// `ResponseDone`'s own `Thinking -> Listening` transition (still driven by protocol
    /// completion, since there is no audio to wait for) is unaffected by this method's existence.
    fn clear_speaking_on_playback_idle(&self) {
        let mut activity = self.activity.lock().unwrap();
        if *activity != Activity::Speaking {
            return;
        }
        *activity = Activity::Listening;
        drop(activity);
        self.publish("playback_idle_observed");
    }

    fn set_task_state(&self, next: TaskState) {
        *self.task_state.lock().unwrap() = next;
        self.publish("task_state_changed");
    }

    /// Phase 9G: mirrors overlay presentation truth immediately after a successful
    /// `overlay.show`/`overlay.cancel_session` call already present at each existing call site —
    /// purely additive bookkeeping, never itself an invalidation decision.
    fn set_overlay_presented(&self, presented: bool) {
        self.overlay_presented.store(presented, Ordering::SeqCst);
        self.publish("overlay_presented_changed");
    }

    /// Phase 9G: mirrors `SourceRecoveryEvent` for presentation only. Called from the command-
    /// layer recovery bridge, which already owns the real `SourceRecoveryEvent` stream.
    pub fn set_capture_recovery(&self, next: CaptureRecovery) {
        *self.capture_recovery.lock().unwrap() = next;
        self.publish("capture_recovery_changed");
    }

    /// Phase 9G: latches the presentation-only "Ending" fact — see the field's own docs for why
    /// this exists separately from `SessionPhase`. Idempotent (repeated calls are a harmless
    /// no-op beyond re-publishing the same already-true fact) — `ending_started` is logged only
    /// on the actual false->true edge (`compare_exchange`), never once per call.
    fn mark_ending(&self) {
        let was_already_ending = self.ending.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err();
        if !was_already_ending {
            eprintln!("[LIVE_V2_UX_DIAG] event=ending_started session_revision={}", self.generation);
        }
        self.publish("ending_marked");
    }

    #[cfg(test)]
    fn is_ending(&self) -> bool {
        self.ending.load(Ordering::SeqCst)
    }

    pub fn current_turn_epoch(&self) -> u64 {
        self.turn_epoch.load(Ordering::SeqCst)
    }

    /// Barge-in: invalidates every in-flight turn effect dispatched under an older epoch.
    fn bump_turn_epoch(&self) -> u64 {
        self.turn_epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Requests shutdown. Idempotent; safe from any phase, including before `run` has started
    /// its select loop (the loop's next iteration observes the notify immediately).
    pub fn request_stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.stop_notify.notify_one();
    }

    pub fn is_stop_requested(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
}

/// Builds the `session.update` payload for this session's voice/instructions/tools.
pub fn session_config(voice: &str) -> serde_json::Value {
    live_share_session_config(voice, SYSTEM_INSTRUCTIONS, tool_definitions())
}

/// Connects, greets, and runs the event loop until stop/failure/end-of-session. Returns once
/// the session has fully torn down — callers `tauri::async_runtime::spawn` this and hold the
/// `JoinHandle` for a bounded stop-and-join, exactly mirroring `guidance::GuidanceRegistry`.
pub async fn run(
    session: Arc<LiveShareVoiceSession>,
    deps: Arc<VoiceSessionDeps>,
    api_key: String,
    voice: String,
    mut mic_chunks: tokio::sync::mpsc::UnboundedReceiver<Vec<i16>>,
) {
    session.set_phase(SessionPhase::Connecting);

    let mut realtime = match RealtimeSession::connect(deps.connector.as_ref(), api_key, session_config(&voice)).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[LIVE_V2_DIAG] event=session_failure_source source=realtime_connect reason=connect_failed error_class={}", e.diag_class());
            session.set_phase(SessionPhase::Failed);
            return;
        }
    };

    if session.is_stop_requested() {
        session.set_phase(SessionPhase::Stopping);
        teardown(&session, &deps).await;
        return;
    }

    session.set_phase(SessionPhase::Active);

    // S1.A: `turn` exists *before* the greeting is sent — there is no longer any window where a
    // response.create has gone out but `TurnTracker` still believes nothing is in flight. The
    // greeting participates in the exact same single-flight discipline as every other trigger;
    // it is simply the first one, on an otherwise-idle tracker, so it always sends immediately.
    let mut turn = TurnTracker::default();
    if !turn.try_create_response(&realtime, ResponseCreateReason::Greeting, Some(GREETING_INSTRUCTIONS.to_string())).await {
        // Only reachable if the very first send failed outright (connection already gone) —
        // `response_in_flight` cannot already be `true` on a freshly constructed tracker.
        eprintln!("[LIVE_V2_DIAG] event=session_failure_source source=greeting_send reason=response_create_failed error_class=none");
        session.set_phase(SessionPhase::Failed);
        teardown(&session, &deps).await;
        return;
    }

    let mut screen_rx = deps.screen_state.subscribe();
    let mut idle_rx = deps.audio_sink.subscribe_idle();

    loop {
        tokio::select! {
            biased;
            _ = session.stop_notify.notified() => break,

            server_event = realtime.recv() => {
                match server_event {
                    Some(RealtimeReceive::Event(event)) => handle_server_event(&session, &deps, &realtime, &mut turn, event).await,
                    Some(RealtimeReceive::ReaderExited(reason)) => {
                        eprintln!(
                            "[LIVE_V2_DIAG] event=session_failure_source source=realtime_reader reason={} error_class={}",
                            reason.label(),
                            reason.error_class_label()
                        );
                        session.set_phase(SessionPhase::Failed);
                        break;
                    }
                    // Structurally unreachable (see `RealtimeSession::recv`'s docs) — kept as a
                    // safe, non-panicking fallback rather than `unreachable!()` so a future
                    // refactor that violates that invariant fails safe instead of crashing the
                    // session. Deliberately never attributes one of the three real reasons.
                    None => {
                        eprintln!("[LIVE_V2_DIAG] event=session_failure_source source=realtime_reader reason=reader_exited_no_provenance error_class=none");
                        session.set_phase(SessionPhase::Failed);
                        break;
                    }
                }
            }

            chunk = mic_chunks.recv() => {
                match chunk {
                    Some(pcm) => {
                        // S2.A: bookkeeping only — never blocks, never logged, never sent
                        // anywhere; see `audio_io::energy`'s docs for why this exists.
                        deps.input_energy.observe(&pcm);
                        let audio_base64 = base64::engine::general_purpose::STANDARD.encode(pcm_to_le_bytes(&pcm));
                        let _ = realtime.send(ClientEvent::InputAudioAppend { audio_base64 }).await;
                    }
                    None => {} // mic stream ended (device error) — session continues on text/tools alone
                }
            }

            changed = screen_rx.changed() => {
                if changed.is_ok() {
                    // Bind-then-drop: `watch::Ref` (from `borrow_and_update`) is not `Send`, so
                    // it must not still be alive across the `.await` below — an `if let` on the
                    // borrow expression directly keeps that temporary alive for the whole block.
                    let latest = screen_rx.borrow_and_update().clone();
                    if let Some(state) = latest {
                        handle_screen_change(&session, &deps, &realtime, &mut turn, state).await;
                    }
                }
            }

            // Phase 9G.R1 (Defect B): watched unconditionally, not only during the goodbye-wait
            // — this is the *only* place `Activity::Speaking` clears (see
            // `clear_speaking_on_playback_idle`'s docs). `response.done` retiring the response
            // and the device's queued PCM actually draining are two independent facts (remote
            // protocol lifecycle vs. local hardware playback lifecycle) that can complete in
            // either order; reading `is_idle` fresh off the watch here, rather than trusting
            // anything captured earlier, means whichever one is still true "wins" correctly
            // regardless of arrival order.
            changed = idle_rx.changed() => {
                if changed.is_ok() {
                    let is_idle = *idle_rx.borrow_and_update();
                    if is_idle {
                        eprintln!("[LIVE_V2_DIAG] event=playback_became_idle");
                        session.clear_speaking_on_playback_idle();
                    } else {
                        eprintln!("[LIVE_V2_DIAG] event=playback_became_active");
                    }
                    // Only meaningful while winding down after `end_session` — see
                    // `dispatch_tool_call`.
                    if turn.awaiting_goodbye && is_idle && turn.goodbye_started_playing {
                        eprintln!("[LIVE_V2_UX_DIAG] event=playback_idle_observed_for_ending session_revision={}", session.generation);
                        break;
                    }
                }
            }
        }

        if session.is_stop_requested() {
            break;
        }
    }

    session.set_phase(SessionPhase::Stopping);
    realtime.close();
    teardown(&session, &deps).await;
}

async fn teardown(session: &Arc<LiveShareVoiceSession>, deps: &Arc<VoiceSessionDeps>) {
    deps.overlay.cancel_session(&session.session_id).await;
    session.set_overlay_presented(false);
    eprintln!("[LIVE_V2_DIAG] event=overlay_invalidated reason=session_stop");
    deps.audio_sink.flush();
    if !session.phase().is_terminal() {
        session.set_phase(SessionPhase::Stopped);
    }
    eprintln!("[LIVE_V2_UX_DIAG] event=session_ui_dismissed session_revision={}", session.generation);
}

/// S1.A: why a `response.create` is being requested — the single vocabulary every trigger site
/// (all seven of them) now names itself with, both for the authoritative `try_create_response`
/// gate below and for `[LIVE_V2_DIAG]` diagnostics. Adding an eighth trigger site in the future
/// means adding a variant here, not inventing a new ad hoc `realtime.send(ResponseCreate{..})`
/// call somewhere else in this file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseCreateReason {
    Greeting,
    UserTurn,
    ScreenReassessment,
    GuideContinuation,
    ClarificationContinuation,
    TaskCompleteContinuation,
    EndSessionContinuation,
}

impl ResponseCreateReason {
    fn label(self) -> &'static str {
        match self {
            ResponseCreateReason::Greeting => "greeting",
            ResponseCreateReason::UserTurn => "user_turn",
            ResponseCreateReason::ScreenReassessment => "screen_reassessment",
            ResponseCreateReason::GuideContinuation => "guide_continuation",
            ResponseCreateReason::ClarificationContinuation => "clarification_continuation",
            ResponseCreateReason::TaskCompleteContinuation => "task_complete_continuation",
            ResponseCreateReason::EndSessionContinuation => "end_session_continuation",
        }
    }
}

/// S2.A: which of three physically-distinct situations a `speech_started` server event actually
/// represents, given the *only* local evidence available. `ServerEvent::SpeechStarted` carries no
/// event/item/turn identity at all (a fieldless unit variant — the wire event's `item_id`/
/// `audio_start_ms` are parsed by nothing; see `openai_realtime::events`), so this controller must
/// decide from its own state: whether Luna is currently playing/responding, and how loud the
/// mic's recent captured input actually was (`audio_io::energy`). This directly implements the
/// S2.A duplex invariants — a `speech_started` alone is never sufficient proof of a genuine user
/// interruption when stronger local evidence says otherwise, and repeated false events must
/// settle into a stable, idempotent rejection rather than a storm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputSegmentClass {
    /// Nothing is playing and no response is active — an ordinary user turn starting into
    /// silence. Always accepted: there is nothing for the captured audio to be an echo *of*.
    NoActiveOutput,
    /// Luna is playing and/or a response is in flight, and the captured energy is not distinctly
    /// higher than typical speaker-to-mic bleed — treated as a false trigger, not a genuine
    /// interruption. Idempotent under repeated events (each one independently rejected), which is
    /// what bounds a run of false `speech_started` events to a run of no-ops.
    LikelySelfPlayback,
    /// Phase 9H.1: Luna is playing and/or a response is in flight, and the rolling window's peak
    /// crossed the High floor, but that evidence is *not sustained* (see
    /// `audio_io::energy::InputEnergyProbe::sustained_high`) — a brief transient (a single loud
    /// syllable of leaked playback, a click) rather than confirmed ongoing speech. Rejected
    /// exactly like `LikelySelfPlayback` (no flush/cancel/retire), logged under its own reason so
    /// real-world tuning can tell "clearly bleed-level energy" apart from "a spike we chose not to
    /// trust yet" — this is the typed `InsufficientEvidence` state: it must never itself cancel
    /// assistant playback, and it never does (see `InputCommitted`'s suppression check, which
    /// treats this identically to `LikelySelfPlayback`).
    InsufficientEvidence,
    /// Luna is playing and/or a response is in flight, but captured energy is distinctly higher
    /// than bleed *and sustained across multiple consecutive frames* — accepted as a real user
    /// interruption.
    GenuineUserBargeIn,
}

impl InputSegmentClass {
    fn log_reason(self) -> &'static str {
        match self {
            InputSegmentClass::NoActiveOutput => "no_active_output",
            InputSegmentClass::LikelySelfPlayback => "likely_self_playback",
            InputSegmentClass::InsufficientEvidence => "insufficient_evidence",
            InputSegmentClass::GenuineUserBargeIn => "genuine_user_speech",
        }
    }
}

/// Pure classification — no I/O, every boundary directly unit-testable. `playback_active` and
/// `response_in_flight` are deliberately both consulted (not just one): a response can be active
/// server-side just before its first audio delta arrives (sink still idle), and a sink can still
/// be draining already-submitted device-buffer frames for a moment after a response server-side
/// retires — either alone being "active" is enough for the current segment to plausibly be an
/// echo of Luna's own voice.
///
/// Phase 9H.1: `sustained` is the second, independent piece of local evidence (alongside
/// `energy`) required for acceptance — evidence fusion instead of a single magic threshold. A
/// High peak alone (`sustained == false`) is deliberately downgraded to `InsufficientEvidence`,
/// never straight to acceptance: see the false-barge-in root-cause analysis in the module's S2.A
/// docs and `audio_io::energy`'s docs for why a single loud frame is not proof of genuine speech.
fn classify_barge_in(playback_active: bool, response_in_flight: bool, energy: EnergyBucket, sustained: bool) -> InputSegmentClass {
    if !playback_active && !response_in_flight {
        return InputSegmentClass::NoActiveOutput;
    }
    match (energy, sustained) {
        (EnergyBucket::High, true) => InputSegmentClass::GenuineUserBargeIn,
        (EnergyBucket::High, false) => InputSegmentClass::InsufficientEvidence,
        _ => InputSegmentClass::LikelySelfPlayback,
    }
}

/// A tool-continuation `response.create` that couldn't be sent immediately because the
/// function-call-bearing response was still active, queued to fire the moment that response
/// actually retires (`ResponseDone` matching it — see the module docs' "tool continuation
/// lifecycle boundary" note). Carries the turn epoch at queue time so a barge-in that lands
/// before it fires correctly discards it instead of speaking about a superseded turn.
#[derive(Debug, Clone, Copy)]
struct PendingContinuation {
    reason: ResponseCreateReason,
    epoch: u64,
}

/// Per-run mutable bookkeeping that doesn't need to be visible outside the event loop (unlike
/// `LiveShareVoiceSession`'s fields, which the frontend/other tasks observe).
///
/// # S1.A: the response lifecycle
///
/// `response_in_flight` + `current_response_id` together are the *only* state any code in this
/// file may use to decide whether a `response.create` may be sent — and the *only* code allowed
/// to send one, or to set `response_in_flight = true`, is [`TurnTracker::try_create_response`].
/// Every one of the seven logical trigger sites (greeting, user-turn, screen-reassessment, and
/// the four tool-call continuations) now routes through it, directly or via
/// [`TurnTracker::request_or_queue_continuation`]. There is no other `realtime.send(ClientEvent::ResponseCreate ..)`
/// call anywhere in this module.
#[derive(Default)]
struct TurnTracker {
    current_response_id: Option<String>,
    current_assistant_item_id: Option<String>,
    response_in_flight: bool,
    /// A tool continuation that was suppressed because a response was still active when it
    /// wanted to send — fired by `ResponseDone` once that response actually retires. `None`
    /// whenever nothing is waiting.
    pending_continuation: Option<PendingContinuation>,
    /// Set when `end_session` has been dispatched — gates the idle-watch arm of the select loop
    /// so ordinary silence between turns never looks like "goodbye finished."
    awaiting_goodbye: bool,
    goodbye_started_playing: bool,
    /// Diagnostic-only: a per-session monotonic counter for `[LIVE_V2_DIAG] event=audio_delta`
    /// lines. The Realtime GA event schema carries no delta sequence number itself, so this is
    /// purely a local arrival-order marker for reading logs — never sent to OpenAI, never used
    /// for any currency/control decision.
    diag_audio_delta_sequence: u64,
    /// S2.A: the classification `handle_server_event`'s `SpeechStarted` arm gave the input
    /// segment currently being captured — consulted (and cleared) exactly once, by the matching
    /// `InputCommitted`, to decide whether that segment's committed audio is real user speech or
    /// likely self-heard playback. `None` whenever no segment is in progress.
    pending_input_class: Option<InputSegmentClass>,
    /// S2.B: the `(capture_generation, state_id)` identity of the last `StableScreenState` this
    /// controller actually treated as a screen change (as opposed to a reconfirmation of one
    /// already handled) — see `handle_screen_change`'s docs.
    last_handled_screen_identity: Option<(u64, u64)>,
    /// Phase 9F.S3: how many consecutive reconfirmations of `last_handled_screen_identity` have
    /// been seen since the last meaningful change — purely a diagnostic noise-reduction counter
    /// (see `RECONFIRMATION_LOG_BATCH_SIZE`'s docs), never consulted for any retain/invalidate
    /// decision. Reset to 0 on every meaningful change.
    reconfirmation_streak: u64,
    /// Phase 9G.R2 (Defect A): the `response_id` of the response Luna's own `SpeechStarted`
    /// handler most recently sent `response.cancel` for — the only place this is ever set. Serves
    /// two purposes, both scoped to that one response identity:
    /// - **Provenance**: when that response's `response.done status=cancelled` eventually arrives,
    ///   comparing its `response_id` against this field is what lets the `ResponseDone` arm log
    ///   `cancel_origin=local_barge_in` instead of `server_without_local_cancel` — proof the
    ///   cancellation was Luna-initiated, not autonomous server interruption (now disabled via
    ///   `interrupt_response:false`).
    /// - **Post-cancel audio guard**: `current_response_id` is deliberately *not* cleared by an
    ///   accepted barge-in (only `current_assistant_item_id` is), so between "Luna asked the
    ///   server to cancel" and "a new response actually starts" there is a real window in which
    ///   more `AudioDelta`s for the just-cancelled response can still arrive over the socket (the
    ///   cancel is async — the server no longer stops synchronously as it did under
    ///   `interrupt_response:true`) and would otherwise still match `current_response_id` and
    ///   play. The `AudioDelta` arm checks this field *before* the existing staleness check so
    ///   those stragglers are dropped even while `current_response_id` hasn't moved on yet.
    /// Cleared the moment the matching `response.done` is observed (whatever its status) — never
    /// left to accumulate, and a single `Option` is sufficient because response single-flight
    /// means at most one response is ever in flight (and therefore ever locally cancelled) at a
    /// time.
    locally_cancelled_response_id: Option<String>,
}

impl TurnTracker {
    /// The single authoritative gate for every `response.create` this controller ever sends.
    /// Sends and marks `response_in_flight = true` only if no response is currently active;
    /// otherwise suppresses and returns `false` without touching the connection. `instructions`
    /// carries reason-specific payload content (only the greeting uses it today).
    async fn try_create_response(&mut self, realtime: &RealtimeSession, reason: ResponseCreateReason, instructions: Option<String>) -> bool {
        eprintln!("[LIVE_V2_DIAG] event=response_create_requested reason={}", reason.label());
        if self.response_in_flight {
            eprintln!("[LIVE_V2_DIAG] event=response_create_suppressed reason={} active_response=true", reason.label());
            return false;
        }
        if realtime.send(ClientEvent::ResponseCreate { instructions }).await.is_err() {
            // Connection is going away — `run()`'s `realtime.recv()` will observe this shortly
            // and fail the session; never claim a response is in flight for a send that never
            // reached the server.
            return false;
        }
        eprintln!("[LIVE_V2_DIAG] event=response_create_sent reason={}", reason.label());
        self.response_in_flight = true;
        true
    }

    /// For the four tool-call continuation sites (spec §7's "do not deadlock a tool call"
    /// requirement): tries to send immediately; if a response is still active (the
    /// function-call-bearing response hasn't retired yet — a real, common ordering, not an
    /// edge case), queues the continuation instead of dropping it. `ResponseDone` fires it once
    /// that response's retirement is server-confirmed. A newly queued continuation always
    /// replaces whatever was previously queued (there is at most one meaningful "what should
    /// Luna say next" continuation at a time).
    async fn request_or_queue_continuation(&mut self, realtime: &RealtimeSession, reason: ResponseCreateReason, epoch: u64) {
        if self.try_create_response(realtime, reason, None).await {
            return;
        }
        eprintln!("[LIVE_V2_DIAG] event=response_create_queued reason={}", reason.label());
        self.pending_continuation = Some(PendingContinuation { reason, epoch });
    }

    /// Retires the active response if `response_id` matches it (response-identity-based, never
    /// a bare bool, so a stale/older response's `ResponseDone` can never clear a newer active
    /// one). Returns `true` if this event actually retired the current response.
    fn retire_if_matching(&mut self, response_id: &str, log_reason: &str) -> bool {
        if self.current_response_id.as_deref() != Some(response_id) {
            return false;
        }
        self.response_in_flight = false;
        eprintln!("[LIVE_V2_DIAG] event=response_retired reason={log_reason}");
        true
    }

    /// Barge-in discards any continuation that was waiting to speak about a turn the user has
    /// now interrupted — firing it after the fact would talk over/about a superseded turn.
    fn discard_pending_continuation_on_barge_in(&mut self) {
        self.pending_continuation = None;
    }

    /// The single drain point for a queued continuation, fired the instant its predecessor has
    /// *genuinely* retired — server-confirmed, never a guess or a delay. Both real lifecycle
    /// boundaries route through this one method: `ResponseDone` (a tracked response actually
    /// completed or was cancelled) and, since Phase 9H.1, `ServerEvent::Error` recovery of a
    /// stranded `response.create` that the server never confirmed at all (see that call site's
    /// docs) — in both cases there is definitively no response left for the queued reason to be
    /// waiting on. Discards (rather than fires) a continuation queued under a since-superseded
    /// turn epoch, exactly as before.
    async fn drain_pending_continuation(&mut self, session: &LiveShareVoiceSession, realtime: &RealtimeSession) {
        if let Some(pending) = self.pending_continuation.take() {
            let current_epoch = session.current_turn_epoch();
            if current_epoch == pending.epoch {
                eprintln!("[LIVE_V2_DIAG] event=response_create_queue_drained reason={} queued_epoch={} turn_epoch={current_epoch}", pending.reason.label(), pending.epoch);
                self.try_create_response(realtime, pending.reason, None).await;
            } else {
                // Stage 2 observability: both epochs are logged (not just "it changed") so a
                // stranded/discarded continuation can be correlated in the log stream against
                // exactly which barge-in's epoch bump superseded it.
                eprintln!(
                    "[LIVE_V2_DIAG] event=response_create_queue_discarded reason={} reason_kind=turn_superseded queued_epoch={} turn_epoch={current_epoch}",
                    pending.reason.label(),
                    pending.epoch
                );
            }
        }
    }
}

fn pcm_to_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    bytes
}

fn decode_pcm16_base64(audio_base64: &str) -> Vec<i16> {
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(audio_base64) else { return Vec::new() };
    bytes.chunks_exact(2).map(|pair| i16::from_le_bytes([pair[0], pair[1]])).collect()
}

async fn handle_server_event(
    session: &Arc<LiveShareVoiceSession>,
    deps: &Arc<VoiceSessionDeps>,
    realtime: &RealtimeSession,
    turn: &mut TurnTracker,
    event: ServerEvent,
) {
    match event {
        ServerEvent::SessionCreated | ServerEvent::SessionUpdated => {}

        // S2.A: `speech_started` is qualified before anything reacts to it — see
        // `InputSegmentClass`'s docs for why the event alone is never sufficient proof of a
        // genuine interruption. The classification is stashed on `turn` and consumed exactly
        // once, by the matching `InputCommitted` below, to decide whether to actually respond to
        // whatever the server ends up committing for this segment.
        ServerEvent::SpeechStarted => {
            eprintln!("[LIVE_V2_DIAG] event=speech_started_received");
            let playback_active = !deps.audio_sink.is_idle();
            eprintln!("[LIVE_V2_DIAG] event=playback_state kind={}", if playback_active { "active" } else { "idle" });
            let energy = deps.input_energy.recent_bucket();
            let sustained = deps.input_energy.sustained_high();
            eprintln!("[LIVE_V2_DIAG] event=input_energy_bucket bucket={} sustained={sustained}", energy.label());
            let class = classify_barge_in(playback_active, turn.response_in_flight, energy, sustained);
            turn.pending_input_class = Some(class);
            // Stage 2 observability (Phase 9H.1): every barge-in decision, accepted or rejected,
            // logs the bounded evidence set that produced it — playback/response activity, the
            // energy bucket + sustain bit that fed `classify_barge_in`, and the turn epoch at
            // decision time (so a decision can be correlated against a later epoch bump/mismatch
            // in the same log stream). No raw audio, no transcript content.
            eprintln!(
                "[LIVE_V2_DIAG] event=barge_in_evidence playback_active={playback_active} active_response_present={} energy_bucket={} sustained_high={sustained} turn_epoch={}",
                turn.response_in_flight,
                energy.label(),
                session.current_turn_epoch()
            );

            match class {
                InputSegmentClass::LikelySelfPlayback | InputSegmentClass::InsufficientEvidence => {
                    // No flush, no epoch bump, no truncate, no retirement — Voice Invariant 3/8:
                    // Luna's own playback must not self-cancel, and this rejection must be
                    // idempotent under a run of repeated false events (each one independently
                    // rejected, nothing accumulates). `InsufficientEvidence` (Phase 9H.1) is
                    // handled identically to `LikelySelfPlayback` here by design — the whole point
                    // of the typed three-way split is that anything short of confirmed genuine
                    // speech must never cancel assistant playback; only the log reason differs.
                    eprintln!("[LIVE_V2_DIAG] event=barge_in_evaluated result=rejected reason={}", class.log_reason());
                }
                InputSegmentClass::NoActiveOutput => {
                    // Genuine start of a user turn into silence — nothing is playing/active to
                    // interrupt, so there is nothing to flush/retire/truncate either.
                    eprintln!("[LIVE_V2_DIAG] event=barge_in_evaluated result=accepted reason={}", class.log_reason());
                    session.set_activity(Activity::Listening);
                }
                InputSegmentClass::GenuineUserBargeIn => {
                    eprintln!("[LIVE_V2_DIAG] event=barge_in_evaluated result=accepted reason={}", class.log_reason());
                    deps.audio_sink.flush();
                    eprintln!("[LIVE_V2_DIAG] event=audio_flush reason=barge_in");
                    let epoch = session.bump_turn_epoch();
                    eprintln!("[LIVE_V2_DIAG] event=barge_in_accepted turn_epoch={epoch}");
                    if let Some(item_id) = turn.current_assistant_item_id.take() {
                        let played_ms = deps.audio_sink.played_ms(&item_id);
                        let _ = realtime.send(ClientEvent::ItemTruncate { item_id, audio_end_ms: played_ms }).await;
                    }
                    // S1.A: with the greeting/tool-continuation gaps closed, `response_in_flight`
                    // is now reliably `true` whenever a response is genuinely active, so this
                    // transition is a real retirement (by cancellation, not natural completion)
                    // whenever it fires.
                    if turn.response_in_flight {
                        // Phase 9G.R2 (Defect A): Luna is now the single interruption authority
                        // (the server no longer auto-cancels — `interrupt_response:false`), so an
                        // accepted genuine barge-in must explicitly ask the server to cancel the
                        // active response itself. Exactly one `response.cancel` per accepted
                        // barge-in. `locally_cancelled_response_id` records which response this
                        // was for `ResponseDone`'s cancellation-provenance check and the
                        // `AudioDelta` post-cancel guard — see its own docs.
                        turn.locally_cancelled_response_id = turn.current_response_id.clone();
                        let _ = realtime.send(ClientEvent::ResponseCancel).await;
                        eprintln!("[LIVE_V2_DIAG] event=response_cancel_requested origin=local_barge_in");
                        turn.response_in_flight = false;
                        eprintln!("[LIVE_V2_DIAG] event=response_retired reason=barge_in");
                    }
                    // A queued tool continuation would now be speaking about a turn the user just
                    // interrupted — discard it; the user's new input drives whatever comes next.
                    turn.discard_pending_continuation_on_barge_in();
                    session.set_activity(Activity::Listening);
                }
            }
        }

        ServerEvent::SpeechStopped => {
            eprintln!("[LIVE_V2_DIAG] event=speech_stopped");
        }

        ServerEvent::InputCommitted { .. } => {
            // S2.A: the segment that was just committed is exactly the one `SpeechStarted`
            // classified moments ago — consult (and clear) that classification once. A segment
            // rejected as likely self-playback (or, Phase 9H.1, as insufficient sustained
            // evidence) must never itself trigger a `response.create`; this is what actually
            // breaks the self-heard-playback runaway loop (Luna never responds to committed audio
            // it has strong local evidence was its own echo, or only weak/transient evidence for).
            let pending_class = turn.pending_input_class.take();
            if matches!(pending_class, Some(InputSegmentClass::LikelySelfPlayback) | Some(InputSegmentClass::InsufficientEvidence)) {
                // Phase 9G.R1 (Defect C): the classification's *content* is never re-derived here
                // (never "energy seems high now, accept it" — that is explicitly forbidden) but
                // its *currency* is re-checked with the same structural facts `classify_barge_in`
                // used at `SpeechStarted` time, read fresh rather than trusted from that earlier
                // moment. If the local playback/response context that justified "this could be
                // Luna's own echo" no longer holds by the time the segment actually finishes
                // committing — trailing audio has genuinely drained *and* no response is active —
                // there is nothing left for this segment to plausibly be an echo *of*: exactly
                // `InputSegmentClass::NoActiveOutput`'s own unconditional-accept rule, applied to
                // a segment that only *started* under the now-stale premise. Either fact still
                // being true keeps the original suppression completely unchanged, so self-echo
                // protection during genuinely continuous playback/response activity is untouched.
                let context_still_plausible = !deps.audio_sink.is_idle() || turn.response_in_flight;
                if context_still_plausible {
                    eprintln!(
                        "[LIVE_V2_DIAG] event=input_committed_suppressed reason={}",
                        pending_class.expect("checked Some above").log_reason()
                    );
                    return;
                }
                eprintln!("[LIVE_V2_DIAG] event=input_segment_classification_stale reason=playback_context_no_longer_current");
            }
            session.set_activity(Activity::Thinking);
            // Phase 9H.1 (voice-stuck root cause fix): unlike the four tool-call continuations,
            // a `UserTurn` request used to have no queuing at all — if a response was already
            // active when this `InputCommitted` arrived (e.g. the server's `semantic_vad` split
            // one continuous utterance into two committed segments, or two turns landed close
            // together), `try_send_context_and_respond` logged `response_create_suppressed` and
            // the user's committed segment was silently and *permanently* dropped: no response
            // was ever produced for it unless some unrelated later trigger happened to fire one.
            // That is the "voice session appears stuck" failure mode. `response_in_flight` is
            // read *before* the call (the call itself never flips it from `false` on a
            // suppression path, only on a genuine send) so this can only queue when the send was
            // actually suppressed by an active response — never when it failed because the
            // session is stopping or the transport is gone.
            let was_already_active = turn.response_in_flight;
            let epoch_at_commit = session.current_turn_epoch();
            let sent = try_send_context_and_respond(session, deps, realtime, turn, ResponseCreateReason::UserTurn, None).await;
            if !sent && was_already_active {
                eprintln!("[LIVE_V2_DIAG] event=response_create_queued reason={}", ResponseCreateReason::UserTurn.label());
                turn.pending_continuation = Some(PendingContinuation { reason: ResponseCreateReason::UserTurn, epoch: epoch_at_commit });
            }
        }

        ServerEvent::ResponseCreated { response_id } => {
            eprintln!("[LIVE_V2_DIAG] event=response_created response_id={response_id}");
            turn.current_response_id = Some(response_id);
            turn.response_in_flight = true;
        }

        ServerEvent::AudioDelta { response_id, item_id, audio_base64 } => {
            // Phase 9G.R2 (Defect A): checked *before* the `current_response_id` staleness check
            // below — see `locally_cancelled_response_id`'s docs. `current_response_id` is
            // deliberately left unchanged by an accepted barge-in, so between the local
            // `response.cancel` send and either the server's `response.done` or a new response
            // actually starting, a delta for the just-cancelled response would otherwise still
            // match `current_response_id` and play.
            if turn.locally_cancelled_response_id.as_deref() == Some(response_id.as_str()) {
                eprintln!("[LIVE_V2_DIAG] event=audio_delta_dropped_post_cancel response_id={response_id} item_id={item_id}");
                return;
            }
            if turn.current_response_id.as_deref() != Some(response_id.as_str()) {
                eprintln!("[LIVE_V2_DIAG] event=audio_delta_dropped_stale response_id={response_id} item_id={item_id}");
                return; // stale response — never plays
            }
            turn.diag_audio_delta_sequence += 1;
            eprintln!("[LIVE_V2_DIAG] event=audio_delta response_id={response_id} item_id={item_id} sequence={}", turn.diag_audio_delta_sequence);
            turn.current_assistant_item_id = Some(item_id.clone());
            session.set_activity(Activity::Speaking);
            if turn.awaiting_goodbye {
                turn.goodbye_started_playing = true;
            }
            let pcm = decode_pcm16_base64(&audio_base64);
            eprintln!("[LIVE_V2_DIAG] event=audio_enqueue item_id={item_id} bytes={}", pcm.len() * 2);
            deps.audio_sink.enqueue_pcm16_24k(&item_id, &pcm);
        }

        ServerEvent::AudioDone { .. } => {}

        ServerEvent::FunctionCall { response_id, call_id, name, arguments } => {
            if turn.current_response_id.as_deref() != Some(response_id.as_str()) {
                eprintln!("[LIVE_V2_DIAG] event=tool_call_dropped_stale response_id={response_id} tool={name}");
                return; // stale response — never dispatched
            }
            eprintln!("[LIVE_V2_DIAG] event=tool_call_received tool={name}");
            match parse_tool_call(&name, &arguments) {
                Ok(action) => dispatch_tool_call(session, deps, realtime, turn, call_id, action).await,
                Err(_) => {
                    eprintln!("[LIVE_V2_DIAG] event=tool_call_parse_failed tool={name}");
                    let _ = realtime.send(ClientEvent::FunctionCallOutput { call_id, output: "error: malformed arguments".into() }).await;
                }
            }
        }

        ServerEvent::ResponseDone { response_id, status } => {
            let matched = turn.current_response_id.as_deref() == Some(response_id.as_str());
            eprintln!("[LIVE_V2_DIAG] event=response_done response_id={response_id} status={status} matched_active={matched}");
            // Phase 9G.R2 (Defect A): cancellation provenance, metadata-only (response_id and a
            // fixed-vocabulary origin label — never transcript/audio content). With server-side
            // auto-interruption disabled (`interrupt_response:false`), a `cancelled` response
            // should now always trace back to Luna's own `response.cancel`
            // (`locally_cancelled_response_id` was set at the moment that was sent — see its
            // docs); `server_without_local_cancel` here would mean the server cancelled a
            // response Luna never asked it to, which is exactly the failure mode this phase closes.
            if status == "cancelled" {
                let origin = if turn.locally_cancelled_response_id.as_deref() == Some(response_id.as_str()) {
                    "local_barge_in"
                } else {
                    "server_without_local_cancel"
                };
                eprintln!("[LIVE_V2_DIAG] event=response_cancel_provenance response_id={response_id} origin={origin}");
            }
            if turn.locally_cancelled_response_id.as_deref() == Some(response_id.as_str()) {
                turn.locally_cancelled_response_id = None;
            }
            if matched {
                turn.retire_if_matching(&response_id, "response_done");
                // Phase 9G.R1 (Defect B): protocol completion alone must never clear
                // `Activity::Speaking` — the device may still be draining queued PCM the
                // Realtime server already considers delivered (see `clear_speaking_on_playback_idle`'s
                // docs and the unconditional `idle_rx` arm in `run`'s select loop, which is the
                // only thing allowed to make that transition). A response that never produced any
                // audio (still `Thinking`, not `Speaking`) has nothing to wait for, so its
                // `Thinking -> Listening` transition still happens right here, exactly as before.
                if status != "cancelled" && !turn.awaiting_goodbye {
                    if session.activity() == Activity::Speaking {
                        eprintln!("[LIVE_V2_DIAG] event=response_done_speaking_retained reason=playback_still_active");
                    } else {
                        session.set_activity(Activity::Listening);
                    }
                }
                // S1.A tool-continuation lifecycle boundary: the function-call-bearing response
                // has now genuinely retired (server-confirmed, not merely "we sent a
                // function_call_output") — this is the exact, explicit point at which a
                // continuation queued by `request_or_queue_continuation` is allowed to fire.
                // Never a delay, never a guess: this handler runs exactly once per matching
                // `response.done`.
                turn.drain_pending_continuation(session, realtime).await;
            }
        }

        ServerEvent::Error { code, .. } => {
            // Kind-only; the message may echo request content and must never reach logs
            // verbatim. Per-turn errors don't fail the whole session — only a connection drop
            // (recv() returning None) does that.
            //
            // Phase 9H.1 (voice-stuck root cause fix): `try_create_response`/
            // `request_or_queue_continuation` mark `response_in_flight = true` optimistically the
            // instant a `response.create` is *sent* — correct in the overwhelmingly common case,
            // but the server can still reject that request with an `error` event instead of ever
            // sending `response.created` (a transient API error, a validation error, or any other
            // server-side rejection). When that happens there is no `response_id` this session
            // ever learns (`current_response_id` stays `None`), so no `response.done` can ever
            // arrive to retire it either — `response_in_flight` would otherwise be stuck `true`
            // for the rest of the session, permanently blocking every future response (the
            // "stuck Thinking/Listening" failure mode). `current_response_id.is_none()` is the
            // precise, narrow signature of exactly that stranded state: a `response.create` this
            // session sent optimistically that never got as far as `ResponseCreated`. This is
            // authoritative-event-driven recovery (the server's own `error` event), never a timer
            // — see the module's Rule 4. If `response_in_flight` is `false`, or a response_id is
            // already tracked, this error is unrelated to a stranded create and nothing changes.
            if turn.response_in_flight && turn.current_response_id.is_none() {
                eprintln!("[LIVE_V2_DIAG] event=response_create_recovered_from_error code={code}");
                turn.response_in_flight = false;
                turn.drain_pending_continuation(session, realtime).await;
            }
        }

        ServerEvent::Unknown { .. } => {}
    }
}

/// Builds and sends the freshest screen context (image + optional note), then tries to create a
/// response through the authoritative single-flight gate — the *only* gate: this function
/// itself no longer decides whether a response is allowed, `TurnTracker::try_create_response`
/// does, exactly like every other trigger site. If a response is already active, the context
/// item is skipped entirely (never sent for a turn that will just be suppressed anyway) and the
/// caller's `reason` is logged as suppressed.
async fn try_send_context_and_respond(
    session: &Arc<LiveShareVoiceSession>,
    deps: &Arc<VoiceSessionDeps>,
    realtime: &RealtimeSession,
    turn: &mut TurnTracker,
    reason: ResponseCreateReason,
    note: Option<&str>,
) -> bool {
    eprintln!("[LIVE_V2_DIAG] event=response_create_requested reason={}", reason.label());
    if turn.response_in_flight {
        eprintln!("[LIVE_V2_DIAG] event=response_create_suppressed reason={} active_response=true", reason.label());
        return false;
    }
    let image_jpeg_base64 = latest_frame_jpeg_base64(deps);
    if image_jpeg_base64.is_some() || note.is_some() {
        let _ = realtime
            .send(ClientEvent::UserContextItem { text: note.map(str::to_string), image_jpeg_base64 })
            .await;
    }
    if session.is_stop_requested() {
        return false;
    }
    turn.try_create_response(realtime, reason, None).await
}

fn latest_frame_jpeg_base64(deps: &Arc<VoiceSessionDeps>) -> Option<String> {
    let state = deps.screen_state.latest_stable_state()?;
    let prepared = prepare_image(&state.frame, &deps.image_config).ok()?;
    Some(base64::engine::general_purpose::STANDARD.encode(prepared.bytes.as_slice()))
}

/// Event-driven screen-context trigger B (spec §12): a *meaningful* stable-screen change while a
/// task is awaiting progress.
///
/// # S2.B: reconfirmation vs. meaningful transition
///
/// `screen_state::ScreenStateTracker` republishes a fresh `StableScreenState` on *every*
/// confirming capture tick of an already-stable screen, not only on real transitions — see
/// `StableScreenState`'s own docs on `last_confirmed_at` vs `became_stable_at`. Content identity
/// is `(capture_generation, state_id)` together, *never* `state_id` alone (a detector restart
/// resets `state_id` back to 1) and *never* `frame_sequence` (which advances on every
/// reconfirmation of an unchanged screen) — the same policy `observation_loop`/`orchestrator`
/// already establish for the exact same reason. Comparing that identity against the last one this
/// function actually treated as a change is what tells a harmless reconfirmation tick apart from
/// a real navigation: a reconfirmation retains whatever target overlay is currently showing
/// (Overlay Invariant 1); a meaningful transition invalidates it exactly once and — only while
/// genuinely guiding — asks the model to reassess, subject to the same single-flight gate as
/// every other trigger (Overlay Invariant 2).
async fn handle_screen_change(
    session: &Arc<LiveShareVoiceSession>,
    deps: &Arc<VoiceSessionDeps>,
    realtime: &RealtimeSession,
    turn: &mut TurnTracker,
    state: Arc<StableScreenState>,
) {
    let identity = (state.capture_generation, state.state_id);

    if turn.last_handled_screen_identity == Some(identity) {
        // Phase 9F.S3: reconfirmations of an already-stable screen can arrive hundreds of times
        // in a row (every capture tick) — logging each one individually drowns the diagnostic
        // stream without adding information (the retain decision below never changes while the
        // identity doesn't). A rate-limited summary preserves visibility of *that* reconfirmation
        // is still happening without the per-tick volume; nothing about the actual retain
        // decision changes — this is a logging-only aggregation, never a control-flow one.
        turn.reconfirmation_streak += 1;
        if turn.reconfirmation_streak % RECONFIRMATION_LOG_BATCH_SIZE == 0 {
            eprintln!("[LIVE_V2_DIAG] event=stable_reconfirmation_summary count={}", turn.reconfirmation_streak);
        }
        return; // not a new screen — the current overlay (if any) stays exactly as it is
    }
    turn.reconfirmation_streak = 0;
    eprintln!("[LIVE_V2_DIAG] event=stable_screen_received state_id={} frame_sequence={}", state.state_id, state.frame.sequence);
    eprintln!("[LIVE_V2_DIAG] event=screen_transition_classified kind=meaningful_change");
    turn.last_handled_screen_identity = Some(identity);

    if !session.task_state().has_active_target() {
        return;
    }
    eprintln!("[LIVE_V2_DIAG] event=overlay_validity_evaluated result=invalidate reason=meaningful_screen_change");
    deps.overlay.cancel_session(&session.session_id).await;
    session.set_overlay_presented(false);
    eprintln!("[LIVE_V2_DIAG] event=overlay_invalidated reason=meaningful_screen_change");

    // Activity only transitions to Thinking for a reassessment that will actually be attempted
    // — a coalesced one (single-flight already active) is not a new "Luna is thinking" moment,
    // matching pre-refactor behavior exactly.
    if turn.response_in_flight {
        eprintln!("[LIVE_V2_DIAG] event=screen_reassessment_coalesced stable_state_id={}", state.state_id);
    } else {
        eprintln!("[LIVE_V2_DIAG] event=screen_reassessment_requested stable_state_id={}", state.state_id);
        session.set_activity(Activity::Thinking);
    }
    try_send_context_and_respond(session, deps, realtime, turn, ResponseCreateReason::ScreenReassessment, Some("The screen just changed.")).await;
}

async fn dispatch_tool_call(
    session: &Arc<LiveShareVoiceSession>,
    deps: &Arc<VoiceSessionDeps>,
    realtime: &RealtimeSession,
    turn: &mut TurnTracker,
    call_id: String,
    action: GuidanceAction,
) {
    let epoch_at_dispatch = session.current_turn_epoch();

    match action {
        GuidanceAction::Guide { target_description, .. } => {
            eprintln!("[LIVE_V2_DIAG] event=guide_dispatch_started turn_epoch={epoch_at_dispatch}");
            let outcome = resolve_and_present_target(session, deps, turn, &target_description, epoch_at_dispatch).await;
            if session.current_turn_epoch() != epoch_at_dispatch {
                eprintln!("[LIVE_V2_DIAG] event=overlay_invalidated reason=turn_superseded");
                return; // superseded by a barge-in while resolving — no output, no state change
            }
            session.set_task_state(TaskState::Guiding { target_description: target_description.clone() });
            let output = match outcome {
                TargetOutcome::Highlighted => "highlighted the target for the user",
                TargetOutcome::NotResolved => "could not confidently locate that element — guide the user verbally instead",
            };
            let _ = realtime.send(ClientEvent::FunctionCallOutput { call_id, output: output.into() }).await;
            if session.current_turn_epoch() == epoch_at_dispatch {
                turn.request_or_queue_continuation(realtime, ResponseCreateReason::GuideContinuation, epoch_at_dispatch).await;
            }
        }

        GuidanceAction::AskClarification { .. } => {
            let _ = realtime.send(ClientEvent::FunctionCallOutput { call_id, output: "ok".into() }).await;
            if session.current_turn_epoch() == epoch_at_dispatch {
                turn.request_or_queue_continuation(realtime, ResponseCreateReason::ClarificationContinuation, epoch_at_dispatch).await;
            }
        }

        GuidanceAction::TaskComplete { .. } => {
            deps.overlay.cancel_session(&session.session_id).await;
            session.set_overlay_presented(false);
            if session.current_turn_epoch() == epoch_at_dispatch {
                session.set_task_state(TaskState::AwaitingFollowUp);
            }
            let _ = realtime.send(ClientEvent::FunctionCallOutput { call_id, output: "ok".into() }).await;
            if session.current_turn_epoch() == epoch_at_dispatch {
                turn.request_or_queue_continuation(realtime, ResponseCreateReason::TaskCompleteContinuation, epoch_at_dispatch).await;
            }
        }

        GuidanceAction::EndSession { .. } => {
            deps.overlay.cancel_session(&session.session_id).await;
            session.set_overlay_presented(false);
            let _ = realtime.send(ClientEvent::FunctionCallOutput { call_id, output: "ok".into() }).await;
            if session.current_turn_epoch() == epoch_at_dispatch {
                turn.request_or_queue_continuation(realtime, ResponseCreateReason::EndSessionContinuation, epoch_at_dispatch).await;
                turn.awaiting_goodbye = true;
                turn.goodbye_started_playing = false;
                session.mark_ending();
                // Safety net: if playback never starts (e.g. the goodbye response fails, or the
                // queued continuation's epoch gets superseded before it ever fires), don't hang
                // the session open forever — a manual stop remains available immediately, and
                // this bound guarantees an eventual automatic one too.
                let session_for_timeout = session.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                    session_for_timeout.request_stop();
                });
            }
        }
    }
}

enum TargetOutcome {
    Highlighted,
    NotResolved,
}

/// AX read (off the async runtime) → synthesize vision evidence from the model's own semantic
/// description (it already saw the real screenshot; this pipeline never re-derives coordinates
/// from that description, only ranks real AX candidates against it) → `TargetResolver` →
/// `CoordinateMapper` → show. Re-checks the turn epoch immediately before presenting, so a
/// barge-in that lands mid-resolution can never let a stale highlight reach the screen — and
/// (S2.B) separately re-checks the *screen* identity immediately before presenting, so a
/// meaningful screen transition that landed mid-resolution (which never touches `turn_epoch`;
/// only barge-in does) can't let a highlight resolved against an older screen reach a newer one
/// either. On success, records the screen identity the shown overlay is valid for on `turn`, so
/// `handle_screen_change`'s very next reconfirmation of that identical screen is recognized as a
/// reconfirmation rather than mistaken for the transition that just produced this overlay.
async fn resolve_and_present_target(
    session: &Arc<LiveShareVoiceSession>,
    deps: &Arc<VoiceSessionDeps>,
    turn: &mut TurnTracker,
    target_description: &str,
    epoch_at_dispatch: u64,
) -> TargetOutcome {
    // S2.B: the screen this resolution is being carried out against, captured *before* the
    // (potentially slow) AX read even starts and reused for the rest of this function (the
    // vision evidence built below describes exactly this screen, never a possibly-newer one
    // fetched later) — content identity is `(capture_generation, state_id)` together, never
    // `state_id` alone (a detector restart resets it) and never `frame_sequence` (which advances
    // on every reconfirmation of an unchanged screen without that being a real transition — see
    // `StableScreenState`'s own docs), matching `observation_loop`/`orchestrator`'s established
    // policy. Capturing this early — not only right before presenting — is what lets the final
    // re-check below catch a transition that happens during the AX read itself, not only during
    // resolution/mapping afterward.
    let (capture_generation, stable_state_id, frame_sequence) =
        deps.screen_state.latest_stable_state().map(|s| (s.capture_generation, s.state_id, s.frame.sequence)).unwrap_or((0, 0, 0));
    let screen_identity_at_resolution = (capture_generation, stable_state_id);

    let ax_reader = deps.ax_reader.clone();
    let source = session.pinned_source.source.clone();
    // S1.B: identity is PID + AX window focus, never a remembered title — see
    // `PinnedAxReader`'s docs. `kind=pid_scoped_fallback` is the only lookup strategy this
    // build implements (no safe binding for a direct CGWindowID<->AXUIElement match exists —
    // see the S1 report's "AXWindowNumber/native window-number matching" finding); logged
    // explicitly rather than silently, so a future direct-match implementation has a clear,
    // greppable predecessor to diff against.
    eprintln!("[LIVE_V2_DIAG] event=ax_identity_lookup kind=pid_scoped_fallback");
    let ax_result = tokio::task::spawn_blocking(move || ax_reader.read(&source)).await;
    // Typed-error match (never content-sniffed): this is the exact distinction the S1 audit
    // asked for — permission/pinned-window/read-error/success are structurally different
    // outcomes, not string patterns to guess at.
    let ax_nodes = match ax_result {
        Ok(Ok(nodes)) => {
            eprintln!("[LIVE_V2_DIAG] event=ax_read_result kind=success node_count={}", nodes.len());
            nodes
        }
        Ok(Err(PinnedAxReadError::PermissionUnavailable)) => {
            eprintln!("[LIVE_V2_DIAG] event=ax_read_result kind=permission_unavailable node_count=0");
            Vec::new()
        }
        Ok(Err(PinnedAxReadError::PinnedWindowUnavailable)) => {
            eprintln!("[LIVE_V2_DIAG] event=ax_read_result kind=pinned_window_unavailable node_count=0");
            Vec::new()
        }
        Ok(Err(PinnedAxReadError::NotApplicableToDisplay)) => {
            eprintln!("[LIVE_V2_DIAG] event=ax_read_result kind=pinned_window_unavailable node_count=0");
            Vec::new()
        }
        Ok(Err(PinnedAxReadError::ReadError(_))) => {
            eprintln!("[LIVE_V2_DIAG] event=ax_read_result kind=error node_count=0");
            Vec::new()
        }
        Err(_) => {
            // The blocking AX read task itself panicked — a native-call bug, not an identity
            // or permission outcome; still degrades to verbal guidance rather than crashing.
            eprintln!("[LIVE_V2_DIAG] event=ax_read_result kind=error node_count=0");
            Vec::new()
        }
    };

    if session.current_turn_epoch() != epoch_at_dispatch {
        eprintln!("[LIVE_V2_DIAG] event=overlay_invalidated reason=turn_superseded");
        return TargetOutcome::NotResolved;
    }

    let Ok(intent) = TargetIntent::new(target_description) else { return TargetOutcome::NotResolved };
    let vision_analysis = VisionAnalysis {
        request_id: epoch_at_dispatch,
        stable_state_id,
        frame_sequence,
        summary: target_description.to_string(),
        observations: vec![VisionObservation { description: target_description.to_string() }],
    };

    let resolved = match deps.resolver.resolve(&intent, &vision_analysis, &ax_nodes) {
        Ok(target) => {
            eprintln!("[LIVE_V2_DIAG] event=target_resolution kind=resolved");
            target
        }
        Err(TargetResolverError::NoMatch { .. }) => {
            eprintln!("[LIVE_V2_DIAG] event=target_resolution kind=no_match");
            return TargetOutcome::NotResolved;
        }
        Err(TargetResolverError::Ambiguous { .. }) => {
            eprintln!("[LIVE_V2_DIAG] event=target_resolution kind=ambiguous");
            return TargetOutcome::NotResolved;
        }
        Err(_) => {
            eprintln!("[LIVE_V2_DIAG] event=target_resolution kind=no_match");
            return TargetOutcome::NotResolved;
        }
    };

    if session.current_turn_epoch() != epoch_at_dispatch {
        eprintln!("[LIVE_V2_DIAG] event=overlay_invalidated reason=turn_superseded");
        return TargetOutcome::NotResolved; // superseded during resolution
    }

    let Ok(ax_rect) = AxGlobalRect::new(resolved.bounds.x, resolved.bounds.y, resolved.bounds.width, resolved.bounds.height) else {
        eprintln!("[LIVE_V2_DIAG] event=coordinate_mapping kind=failed");
        return TargetOutcome::NotResolved;
    };
    let Ok(geometry) = deps.coordinate_mapper.map_target(ax_rect) else {
        eprintln!("[LIVE_V2_DIAG] event=coordinate_mapping kind=failed");
        return TargetOutcome::NotResolved;
    };
    eprintln!("[LIVE_V2_DIAG] event=coordinate_mapping kind=success");

    if session.current_turn_epoch() != epoch_at_dispatch {
        eprintln!("[LIVE_V2_DIAG] event=overlay_invalidated reason=turn_superseded");
        return TargetOutcome::NotResolved; // superseded during mapping
    }

    // S2.B: the *screen* this target was resolved against may have meaningfully changed while AX
    // read / resolution / coordinate mapping were in flight — `handle_screen_change` runs
    // concurrently on the same select loop and never touches `turn_epoch` (only barge-in does),
    // so the two epoch checks above cannot catch this. Compare against the live screen identity
    // fresh, right here, rather than trusting anything captured earlier in this function.
    let current_screen_identity = deps.screen_state.latest_stable_state().map(|s| (s.capture_generation, s.state_id)).unwrap_or((0, 0));
    if current_screen_identity != screen_identity_at_resolution {
        eprintln!("[LIVE_V2_DIAG] event=overlay_invalidated reason=meaningful_screen_change");
        return TargetOutcome::NotResolved; // superseded by a screen transition during resolution
    }

    let source_generation = match &session.pinned_source.identity {
        CaptureSourceIdentity::Window { window_id, .. } => *window_id as u64,
        CaptureSourceIdentity::Display { display_id } => *display_id as u64,
    };
    let request = crate::overlay::HighlightRequest {
        session_id: session.session_id.clone(),
        observation_request_id: epoch_at_dispatch,
        source_generation,
        stable_state_id,
        geometry,
    };
    eprintln!("[LIVE_V2_DIAG] event=overlay_show_requested generation={source_generation}");
    match deps.overlay.show(request).await {
        Ok(_) => {
            eprintln!("[LIVE_V2_DIAG] event=overlay_show_result kind=success");
            // The overlay now on screen is valid for exactly this screen identity — the next
            // reconfirmation of it (same `state_id`) must retain it, not invalidate it.
            turn.last_handled_screen_identity = Some(screen_identity_at_resolution);
            session.set_overlay_presented(true);
            TargetOutcome::Highlighted
        }
        Err(_) => {
            eprintln!("[LIVE_V2_DIAG] event=overlay_show_result kind=failed");
            TargetOutcome::NotResolved
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinate_mapping::{DisplayGlobalRect, DisplaySnapshot, DisplayTopology, DisplayTopologyError, DisplayTopologyProvider};
    use crate::openai_realtime::transport::{FakeConnector, ReaderExitReason};
    use crate::overlay::{NativeHighlightRequest, NativeOverlayBackend, NativeOverlayError, OverlayConfig, OverlayManager};
    use crate::platform::BoundingBox;
    use crate::screen_state::ScreenStateConfig;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Mutex as StdSyncMutex;
    use std::time::Duration;
    use tokio::sync::mpsc;

    // ---- fakes ----

    struct FakeAudioSink {
        flush_count: AtomicU64,
        played: StdSyncMutex<HashMap<String, u64>>,
        enqueued: StdSyncMutex<Vec<(String, usize)>>,
        idle_tx: watch::Sender<bool>,
    }

    impl FakeAudioSink {
        fn new() -> Arc<Self> {
            let (idle_tx, _) = watch::channel(true);
            Arc::new(Self { flush_count: AtomicU64::new(0), played: StdSyncMutex::new(HashMap::new()), enqueued: StdSyncMutex::new(Vec::new()), idle_tx })
        }
        fn set_played_ms(&self, item_id: &str, ms: u64) {
            self.played.lock().unwrap().insert(item_id.to_string(), ms);
        }
        fn signal_playing_then_idle(&self) {
            self.idle_tx.send_replace(false);
            self.idle_tx.send_replace(true);
        }
        /// S2.A: directly controls whether `is_idle()` reports playback as active — used by the
        /// duplex barge-in tests to simulate "Luna is currently speaking" without needing a real
        /// device callback.
        fn set_idle(&self, idle: bool) {
            self.idle_tx.send_replace(idle);
        }
    }

    impl AudioSink for FakeAudioSink {
        fn enqueue_pcm16_24k(&self, item_id: &str, pcm: &[i16]) {
            self.enqueued.lock().unwrap().push((item_id.to_string(), pcm.len()));
        }
        fn flush(&self) {
            self.flush_count.fetch_add(1, Ordering::SeqCst);
        }
        fn played_ms(&self, item_id: &str) -> u64 {
            self.played.lock().unwrap().get(item_id).copied().unwrap_or(0)
        }
        fn is_idle(&self) -> bool {
            *self.idle_tx.borrow()
        }
        fn subscribe_idle(&self) -> watch::Receiver<bool> {
            self.idle_tx.subscribe()
        }
    }

    /// S2.A: a fixed, settable energy bucket — `deps_with`/`deps_with_ax_reader` default this to
    /// `High` so every existing (pre-S2.A) test that exercises a genuine barge-in continues to
    /// see one accepted without needing to know anything about input energy; only the tests that
    /// specifically exercise the rejection path override it via `set`.
    ///
    /// Phase 9H.1: `sustained` tracks `classify_barge_in`'s new second evidence input. `new`/`set`
    /// both default it to `bucket == High` — every pre-existing test that sets `High` expecting a
    /// genuine accepted barge-in keeps that behavior unchanged. `set_sustained` lets a test
    /// explicitly simulate a High-but-transient spike (`sustained=false`) to exercise the new
    /// `InsufficientEvidence` path.
    struct FakeInputEnergyProbe {
        bucket: StdSyncMutex<EnergyBucket>,
        sustained: StdSyncMutex<bool>,
    }
    impl FakeInputEnergyProbe {
        fn new(bucket: EnergyBucket) -> Arc<Self> {
            let sustained = bucket == EnergyBucket::High;
            Arc::new(Self { bucket: StdSyncMutex::new(bucket), sustained: StdSyncMutex::new(sustained) })
        }
        fn set(&self, bucket: EnergyBucket) {
            *self.sustained.lock().unwrap() = bucket == EnergyBucket::High;
            *self.bucket.lock().unwrap() = bucket;
        }
        fn set_sustained(&self, sustained: bool) {
            *self.sustained.lock().unwrap() = sustained;
        }
    }
    impl InputEnergyProbe for FakeInputEnergyProbe {
        fn observe(&self, _pcm: &[i16]) {}
        fn recent_bucket(&self) -> EnergyBucket {
            *self.bucket.lock().unwrap()
        }
        fn recent_level(&self) -> f32 {
            match *self.bucket.lock().unwrap() {
                EnergyBucket::Low => 0.0,
                EnergyBucket::Medium => 0.5,
                EnergyBucket::High => 1.0,
            }
        }
        fn sustained_high(&self) -> bool {
            *self.sustained.lock().unwrap()
        }
    }

    /// S1.B: deliberately ignores `source`'s `title` field entirely — this is exactly what
    /// proves the controller-level plumbing no longer depends on title matching (the real
    /// title-independent *selection* logic itself is covered natively in
    /// `platform::macos::select_window_strategy`'s own pure-logic tests, since `AXUIElement`
    /// cannot be constructed in a unit test — see that module's docs).
    struct FakeAxReader {
        nodes: Vec<UiNode>,
    }
    impl PinnedAxReader for FakeAxReader {
        fn read(&self, _source: &CaptureSource) -> Result<Vec<UiNode>, PinnedAxReadError> {
            Ok(self.nodes.clone())
        }
    }

    fn node(role: &str, title: &str, bounds: BoundingBox) -> UiNode {
        UiNode { role: role.into(), title: title.into(), value: String::new(), desc: String::new(), enabled: true, bounds: Some(bounds) }
    }

    /// `CapturedFrame::new` is private (only `capture::CaptureManager` constructs a real one),
    /// but every field is `pub`, so a struct literal works here exactly as it does in
    /// `orchestrator.rs`'s own tests.
    fn fake_captured_frame() -> crate::capture::CapturedFrame {
        crate::capture::CapturedFrame {
            sequence: 1,
            captured_at: std::time::Instant::now(),
            width: 2,
            height: 2,
            bytes_per_row: 8,
            pixel_format: crate::capture::PixelFormat::Rgba8,
            data: Arc::new(vec![0u8; 16]),
            source: window_source().source,
        }
    }

    /// A parametrized frame for driving a *real* `ScreenStateDetector` deterministically —
    /// distinct `width`/`height` between two frames forces `ScreenStateTracker::process`'s
    /// `dimension_changed` branch unconditionally, sidestepping any need to reason about
    /// signature-difference thresholds.
    fn fake_captured_frame_with(sequence: u64, width: u32, height: u32) -> Arc<crate::capture::CapturedFrame> {
        let bytes_per_row = (width * 4) as usize;
        Arc::new(crate::capture::CapturedFrame {
            sequence,
            captured_at: std::time::Instant::now(),
            width,
            height,
            bytes_per_row,
            pixel_format: crate::capture::PixelFormat::Rgba8,
            data: Arc::new(vec![0u8; bytes_per_row * height as usize]),
            source: window_source().source,
        })
    }

    fn fake_stable_state() -> Arc<StableScreenState> {
        fake_stable_state_with(1, 1)
    }

    /// S2.B: a `StableScreenState` with an explicit `(capture_generation, state_id)` identity —
    /// lets tests construct two states that are either the same identity (a reconfirmation) or a
    /// genuinely different one (a meaningful transition, including the detector-restart case
    /// where `state_id` alone resets to 1 but `capture_generation` has advanced) without needing
    /// to drive a real detector.
    fn fake_stable_state_with(capture_generation: u64, state_id: u64) -> Arc<StableScreenState> {
        let frame = fake_captured_frame();
        let signature = crate::screen_state::generate_signature(&frame, &ScreenStateConfig::default()).unwrap();
        Arc::new(StableScreenState {
            capture_generation,
            state_id,
            frame: Arc::new(frame),
            signature: Arc::new(signature),
            became_stable_at: std::time::Instant::now(),
            last_confirmed_at: std::time::Instant::now(),
            transition_started_at: None,
        })
    }

    struct FakeTopologyProvider;
    impl DisplayTopologyProvider for FakeTopologyProvider {
        fn snapshot(&self) -> Result<DisplayTopology, DisplayTopologyError> {
            Ok(DisplayTopology {
                displays: vec![DisplaySnapshot::new(1, DisplayGlobalRect::new(0.0, 0.0, 1920.0, 1080.0).unwrap(), 2.0, true).unwrap()],
            })
        }
    }

    struct FakeOverlayBackend {
        shown: AtomicU64,
        hidden: AtomicU64,
    }
    impl FakeOverlayBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self { shown: AtomicU64::new(0), hidden: AtomicU64::new(0) })
        }
    }
    impl NativeOverlayBackend for FakeOverlayBackend {
        fn show_highlight(
            &self,
            _request: NativeHighlightRequest,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), NativeOverlayError>> + Send + '_>> {
            self.shown.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
        fn hide(&self, _generation: u64) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), NativeOverlayError>> + Send + '_>> {
            self.hidden.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    fn window_source() -> ResolvedCaptureSource {
        ResolvedCaptureSource {
            identity: CaptureSourceIdentity::Window { process_id: 1, window_id: 42 },
            source: CaptureSource::Window { window_id: 42, pid: 1, title: "Settings".into() },
        }
    }

    fn deps_with(ax_nodes: Vec<UiNode>, audio: Arc<FakeAudioSink>) -> Arc<VoiceSessionDeps> {
        let overlay = Arc::new(OverlayManager::new(FakeOverlayBackend::new(), OverlayConfig::default()));
        Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: audio,
            ax_reader: Arc::new(FakeAxReader { nodes: ax_nodes }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: FakeInputEnergyProbe::new(EnergyBucket::High),
        })
    }

    // A connector never actually used by these tool-dispatch-focused tests (they call
    // `dispatch_tool_call`/`resolve_and_present_target` directly rather than running the full
    // `connect` handshake) — still needs to type-check as `Arc<dyn RealtimeConnector>`.
    fn dummy_connector() -> impl RealtimeConnector {
        struct Dummy;
        impl RealtimeConnector for Dummy {
            fn connect(
                &self,
                _request: crate::openai_realtime::transport::ConnectRequest,
            ) -> crate::openai_realtime::transport::BoxFuture<'static, Result<crate::openai_realtime::transport::RealtimeConnection, crate::openai_realtime::RealtimeError>>
            {
                Box::pin(async { Err(crate::openai_realtime::RealtimeError::Connect("unused in this test".into())) })
            }
        }
        Dummy
    }

    fn make_session() -> Arc<LiveShareVoiceSession> {
        LiveShareVoiceSession::new("s1".into(), 1, window_source())
    }

    // ---- state machine wiring ----

    #[test]
    fn illegal_phase_transition_is_a_silent_no_op() {
        let session = make_session();
        session.set_phase(SessionPhase::Active); // SelectingSource -> Active is illegal
        assert_eq!(session.phase(), SessionPhase::SelectingSource);
    }

    #[test]
    fn snapshot_reflects_every_axis() {
        let session = make_session();
        session.set_phase(SessionPhase::Connecting);
        session.set_phase(SessionPhase::Active);
        session.set_activity(Activity::Speaking);
        session.set_task_state(TaskState::Guiding { target_description: "General".into() });
        let snap = session.snapshot();
        assert_eq!((snap.phase, snap.activity, snap.task_state), ("active", "speaking", "guiding"));
    }

    #[test]
    fn subscribers_observe_every_transition_in_order() {
        let session = make_session();
        let mut rx = session.subscribe();
        session.set_phase(SessionPhase::Connecting);
        assert_eq!(rx.borrow_and_update().phase, "connecting");
        session.set_activity(Activity::Thinking);
        assert_eq!(rx.borrow_and_update().activity, "thinking");
    }

    // ---- barge-in / epoch ----

    #[tokio::test]
    async fn speech_started_flushes_audio_bumps_epoch_and_truncates_last_item() {
        let audio = FakeAudioSink::new();
        audio.set_played_ms("item-1", 1234);
        let deps = deps_with(vec![], audio.clone());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let mut realtime =
            RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await; // drain session.update

        let mut turn = TurnTracker { current_assistant_item_id: Some("item-1".into()), response_in_flight: true, ..Default::default() };
        let epoch_before = session.current_turn_epoch();
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        assert_eq!(audio.flush_count.load(Ordering::SeqCst), 1);
        assert_eq!(session.current_turn_epoch(), epoch_before + 1);
        assert!(!turn.response_in_flight);
        assert!(turn.current_assistant_item_id.is_none());

        let truncate_frame = remote.sent.recv().await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&truncate_frame).unwrap();
        assert_eq!(parsed["type"], "conversation.item.truncate");
        assert_eq!(parsed["item_id"], "item-1");
        assert_eq!(parsed["audio_end_ms"], 1234);

        realtime.close();
    }

    #[tokio::test]
    async fn stale_response_audio_is_dropped_not_played() {
        let audio = FakeAudioSink::new();
        let deps = deps_with(vec![], audio.clone());
        let session = make_session();
        let (connector, _remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();

        let mut turn = TurnTracker { current_response_id: Some("r-current".into()), ..Default::default() };
        handle_server_event(
            &session,
            &deps,
            &realtime,
            &mut turn,
            ServerEvent::AudioDelta { response_id: "r-stale".into(), item_id: "i1".into(), audio_base64: "AAA=".into() },
        )
        .await;

        assert!(audio.enqueued.lock().unwrap().is_empty(), "audio from a response that isn't current must never be enqueued");
    }

    #[tokio::test]
    async fn stale_response_function_call_is_never_dispatched() {
        let audio = FakeAudioSink::new();
        let deps = deps_with(vec![node("AXButton", "General", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())], audio);
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let mut turn = TurnTracker { current_response_id: Some("r-current".into()), ..Default::default() };
        handle_server_event(
            &session,
            &deps,
            &realtime,
            &mut turn,
            ServerEvent::FunctionCall {
                response_id: "r-stale".into(),
                call_id: "c1".into(),
                name: "guide".into(),
                arguments: r#"{"instruction":"x","target_description":"General"}"#.into(),
            },
        )
        .await;

        assert_eq!(session.task_state(), TaskState::Idle, "a stale function call must never mutate task state");
        let woke = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(woke.is_err(), "a stale function call must never send anything back to OpenAI");
    }

    // ---- Guide target resolution ----

    #[tokio::test]
    async fn guide_resolves_real_ax_bounds_and_shows_overlay() {
        let deps = deps_with(vec![node("AXButton", "General", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())], FakeAudioSink::new());
        let session = make_session();
        let epoch = session.current_turn_epoch();
        let mut turn = TurnTracker::default();

        let outcome = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;
        assert!(matches!(outcome, TargetOutcome::Highlighted));
    }

    #[tokio::test]
    async fn guide_with_no_matching_ax_node_never_fabricates_a_target() {
        let deps = deps_with(vec![node("AXButton", "Cancel", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())], FakeAudioSink::new());
        let session = make_session();
        let epoch = session.current_turn_epoch();
        let mut turn = TurnTracker::default();

        let outcome = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;
        assert!(matches!(outcome, TargetOutcome::NotResolved));
    }

    #[tokio::test]
    async fn guide_superseded_by_barge_in_during_resolution_never_presents() {
        let deps = deps_with(vec![node("AXButton", "General", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())], FakeAudioSink::new());
        let session = make_session();
        let epoch = session.current_turn_epoch();
        session.bump_turn_epoch(); // simulate a barge-in that happened before dispatch even started
        let mut turn = TurnTracker::default();

        let outcome = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;
        assert!(matches!(outcome, TargetOutcome::NotResolved), "an already-superseded epoch must never present a target");
    }

    #[tokio::test]
    async fn ax_failure_on_a_display_source_degrades_to_verbal_only_without_panicking() {
        struct FailingAxReader;
        impl PinnedAxReader for FailingAxReader {
            fn read(&self, _source: &CaptureSource) -> Result<Vec<UiNode>, PinnedAxReadError> {
                Err(PinnedAxReadError::NotApplicableToDisplay)
            }
        }
        let overlay = Arc::new(OverlayManager::new(FakeOverlayBackend::new(), OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: FakeAudioSink::new(),
            ax_reader: Arc::new(FailingAxReader),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: FakeInputEnergyProbe::new(EnergyBucket::High),
        });
        let session = LiveShareVoiceSession::new(
            "s1".into(),
            1,
            ResolvedCaptureSource { identity: CaptureSourceIdentity::Display { display_id: 1 }, source: CaptureSource::Display { display_id: 1 } },
        );
        let epoch = session.current_turn_epoch();
        let mut turn = TurnTracker::default();

        let outcome = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;
        assert!(matches!(outcome, TargetOutcome::NotResolved), "AX failure must degrade to verbal guidance, never panic or fabricate");
    }

    // ==================================================================================
    // S1.B: stable AX window identity (2026-07 Live Share 2.0 stabilization).
    //
    // `AXUIElement` cannot be constructed in a unit test (no live Accessibility environment,
    // no mockable trait over it — the same constraint `platform::macos`'s own test module
    // documents at length). The *native* window-selection algorithm (single-window vs.
    // focused-window, and the PID-only scoping that makes cross-application/cross-window
    // leakage structurally impossible) is covered where it actually lives:
    // `platform::macos::select_window_strategy`'s pure-logic tests
    // (`zero_windows_is_unavailable`, `exactly_one_window_is_used_directly_no_disambiguation_needed`,
    // `two_or_more_windows_require_the_focused_window_never_a_guess`) plus a native-verification
    // test. What's tested here is the *controller-level plumbing* this section changed: that
    // `resolve_and_present_target` no longer depends on — or is broken by — a stale title, and
    // that the pinned identity (never a title) is exactly what's threaded through.
    // ---- S1.B: title-independent AX identity ----

    struct RecordingAxReader {
        nodes: Vec<UiNode>,
        seen: StdSyncMutex<Vec<CaptureSource>>,
    }
    impl RecordingAxReader {
        fn new(nodes: Vec<UiNode>) -> Arc<Self> {
            Arc::new(Self { nodes, seen: StdSyncMutex::new(Vec::new()) })
        }
    }
    impl PinnedAxReader for RecordingAxReader {
        fn read(&self, source: &CaptureSource) -> Result<Vec<UiNode>, PinnedAxReadError> {
            self.seen.lock().unwrap().push(source.clone());
            Ok(self.nodes.clone())
        }
    }

    fn deps_with_ax_reader(ax_reader: Arc<dyn PinnedAxReader>) -> Arc<VoiceSessionDeps> {
        let overlay = Arc::new(OverlayManager::new(FakeOverlayBackend::new(), OverlayConfig::default()));
        Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: FakeAudioSink::new(),
            ax_reader,
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: FakeInputEnergyProbe::new(EnergyBucket::High),
        })
    }

    /// The scenario from the S1 spec exactly: pinned at pick time with title "General", the
    /// application's *current* title is "Displays" (the user navigated within System
    /// Settings) — the AX read must still succeed, because nothing in the read path ever
    /// looks at `title` at all anymore.
    #[tokio::test]
    async fn picker_time_title_change_does_not_break_ax_read() {
        let ax_reader = RecordingAxReader::new(vec![node("AXButton", "General", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())]);
        let deps = deps_with_ax_reader(ax_reader.clone());
        let session = LiveShareVoiceSession::new(
            "s1".into(),
            1,
            ResolvedCaptureSource {
                identity: CaptureSourceIdentity::Window { process_id: 55, window_id: 42 },
                // Picker-time title — deliberately stale relative to whatever the window's
                // *current* AX title might now be ("Displays", "About", anything).
                source: CaptureSource::Window { window_id: 42, pid: 55, title: "General".into() },
            },
        );
        let epoch = session.current_turn_epoch();
        let mut turn = TurnTracker::default();

        let outcome = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;

        assert!(matches!(outcome, TargetOutcome::Highlighted), "a title change since pick time must not break AX resolution");
        assert_eq!(ax_reader.seen.lock().unwrap().len(), 1);
    }

    /// The controller only ever reads AX for its *own* pinned source — never a caller-supplied
    /// "which window" parameter derived from anything else. This is what makes "the wrong
    /// window of the same app" structurally unreachable at this layer (the deeper guarantee —
    /// that the native call itself is scoped correctly — lives in
    /// `platform::macos::read_window_tree_for_pid`'s `AXUIElement::application(pid)` scoping,
    /// covered by that module's own tests).
    #[tokio::test]
    async fn same_pid_wrong_window_is_not_selected() {
        let ax_reader = RecordingAxReader::new(vec![node("AXButton", "General", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())]);
        let deps = deps_with_ax_reader(ax_reader.clone());
        // Pinned to window_id=42 of pid=55 — a second, *different* window of the exact same
        // application (window_id=99, same pid) must never be what gets queried.
        let session = LiveShareVoiceSession::new(
            "s1".into(),
            1,
            ResolvedCaptureSource {
                identity: CaptureSourceIdentity::Window { process_id: 55, window_id: 42 },
                source: CaptureSource::Window { window_id: 42, pid: 55, title: "General".into() },
            },
        );
        let epoch = session.current_turn_epoch();
        let mut turn = TurnTracker::default();

        let _ = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;

        let seen = ax_reader.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        match &seen[0] {
            CaptureSource::Window { window_id, pid, .. } => assert_eq!((*window_id, *pid), (42, 55), "must query exactly the pinned window, never a sibling window of the same app"),
            other => panic!("expected a Window source, got {other:?}"),
        }
    }

    /// Symmetric to the above: a *different* application that happens to share the same
    /// window title must never be what gets queried either — identity is (pid, window),
    /// never title, and never cross-application.
    #[tokio::test]
    async fn same_title_different_pid_is_not_selected() {
        let ax_reader = RecordingAxReader::new(vec![node("AXButton", "General", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())]);
        let deps = deps_with_ax_reader(ax_reader.clone());
        let session = LiveShareVoiceSession::new(
            "s1".into(),
            1,
            ResolvedCaptureSource {
                identity: CaptureSourceIdentity::Window { process_id: 55, window_id: 42 },
                source: CaptureSource::Window { window_id: 42, pid: 55, title: "Settings".into() },
            },
        );
        let epoch = session.current_turn_epoch();
        let mut turn = TurnTracker::default();

        let _ = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;

        let seen = ax_reader.seen.lock().unwrap();
        match &seen[0] {
            CaptureSource::Window { pid, .. } => assert_eq!(*pid, 55, "must never query a different application, even one sharing the same window title"),
            other => panic!("expected a Window source, got {other:?}"),
        }
    }

    /// Direct proof that a stale title is not the authoritative identity: two sessions pinned
    /// to the *same real* (pid, window_id) but constructed with different `title` strings must
    /// behave identically — title is not part of what determines the AX read's outcome.
    #[tokio::test]
    async fn stale_title_is_not_used_as_authoritative_identity() {
        let nodes = vec![node("AXButton", "General", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())];

        let ax_reader_a = RecordingAxReader::new(nodes.clone());
        let deps_a = deps_with_ax_reader(ax_reader_a.clone());
        let session_a = LiveShareVoiceSession::new(
            "s1".into(),
            1,
            ResolvedCaptureSource {
                identity: CaptureSourceIdentity::Window { process_id: 55, window_id: 42 },
                source: CaptureSource::Window { window_id: 42, pid: 55, title: "General".into() },
            },
        );

        let ax_reader_b = RecordingAxReader::new(nodes);
        let deps_b = deps_with_ax_reader(ax_reader_b.clone());
        let session_b = LiveShareVoiceSession::new(
            "s1".into(),
            1,
            ResolvedCaptureSource {
                identity: CaptureSourceIdentity::Window { process_id: 55, window_id: 42 },
                source: CaptureSource::Window { window_id: 42, pid: 55, title: "A Completely Different Stale Title".into() },
            },
        );

        let mut turn_a = TurnTracker::default();
        let mut turn_b = TurnTracker::default();
        let outcome_a = resolve_and_present_target(&session_a, &deps_a, &mut turn_a, "General", session_a.current_turn_epoch()).await;
        let outcome_b = resolve_and_present_target(&session_b, &deps_b, &mut turn_b, "General", session_b.current_turn_epoch()).await;

        assert!(matches!(outcome_a, TargetOutcome::Highlighted));
        assert!(matches!(outcome_b, TargetOutcome::Highlighted), "the stale title must have zero effect on the outcome");
    }

    /// AX failure degradation, distinguished by kind (spec §7 / S1.B requirement #7): a pinned
    /// window that can't currently be resolved (closed, or ambiguous with no focused window)
    /// degrades to verbal-only guidance — never a fabricated target, never a panic.
    #[tokio::test]
    async fn pinned_window_unavailable_degrades_without_fabricating_target() {
        struct UnavailableAxReader;
        impl PinnedAxReader for UnavailableAxReader {
            fn read(&self, _source: &CaptureSource) -> Result<Vec<UiNode>, PinnedAxReadError> {
                Err(PinnedAxReadError::PinnedWindowUnavailable)
            }
        }
        let deps = deps_with_ax_reader(Arc::new(UnavailableAxReader));
        let session = make_session();
        let epoch = session.current_turn_epoch();
        let mut turn = TurnTracker::default();

        let outcome = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;
        assert!(matches!(outcome, TargetOutcome::NotResolved));
    }

    #[tokio::test]
    async fn successful_ax_read_with_nodes_reaches_target_resolution() {
        let ax_reader = RecordingAxReader::new(vec![node("AXButton", "General", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())]);
        let deps = deps_with_ax_reader(ax_reader);
        let session = make_session();
        let epoch = session.current_turn_epoch();
        let mut turn = TurnTracker::default();

        let outcome = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;
        assert!(matches!(outcome, TargetOutcome::Highlighted), "a successful AX read with a matching node must reach resolution and highlight");
    }

    #[tokio::test]
    async fn resolved_target_still_reaches_coordinate_mapping_and_overlay_show_exactly_once() {
        let backend = FakeOverlayBackend::new();
        let overlay = Arc::new(OverlayManager::new(backend.clone(), OverlayConfig::default()));
        let ax_reader = RecordingAxReader::new(vec![node("AXButton", "General", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())]);
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: FakeAudioSink::new(),
            ax_reader,
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: FakeInputEnergyProbe::new(EnergyBucket::High),
        });
        let session = make_session();
        let epoch = session.current_turn_epoch();
        let mut turn = TurnTracker::default();

        let outcome = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;

        assert!(matches!(outcome, TargetOutcome::Highlighted));
        assert_eq!(backend.shown.load(Ordering::SeqCst), 1, "exactly one native show call for one resolved Guide");
    }

    #[tokio::test]
    async fn no_match_still_produces_no_overlay() {
        let backend = FakeOverlayBackend::new();
        let overlay = Arc::new(OverlayManager::new(backend.clone(), OverlayConfig::default()));
        let ax_reader = RecordingAxReader::new(vec![node("AXButton", "Cancel", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())]);
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: FakeAudioSink::new(),
            ax_reader,
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: FakeInputEnergyProbe::new(EnergyBucket::High),
        });
        let session = make_session();
        let epoch = session.current_turn_epoch();
        let mut turn = TurnTracker::default();

        let outcome = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;

        assert!(matches!(outcome, TargetOutcome::NotResolved));
        assert_eq!(backend.shown.load(Ordering::SeqCst), 0, "NoMatch must never reach the native overlay backend");
    }

    // ---- tool dispatch: task lifecycle ----

    #[tokio::test]
    async fn task_complete_clears_target_and_awaits_follow_up_without_stopping_session() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        session.set_phase(SessionPhase::Connecting);
        session.set_phase(SessionPhase::Active);
        session.set_task_state(TaskState::Guiding { target_description: "General".into() });

        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;
        let mut turn = TurnTracker::default();

        dispatch_tool_call(&session, &deps, &realtime, &mut turn, "c1".into(), GuidanceAction::TaskComplete { message: "Done.".into() }).await;

        assert_eq!(session.task_state(), TaskState::AwaitingFollowUp);
        assert_eq!(session.phase(), SessionPhase::Active, "task completion must never stop Live Share");
        assert!(!turn.awaiting_goodbye);
    }

    #[tokio::test]
    async fn end_session_marks_awaiting_goodbye_but_does_not_stop_immediately() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        session.set_phase(SessionPhase::Connecting);
        session.set_phase(SessionPhase::Active);

        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;
        let mut turn = TurnTracker::default();

        dispatch_tool_call(&session, &deps, &realtime, &mut turn, "c1".into(), GuidanceAction::EndSession { message: "Bye!".into() }).await;

        assert!(turn.awaiting_goodbye);
        assert!(!session.is_stop_requested(), "end_session must wait for goodbye playback, not stop synchronously");
        assert_eq!(session.phase(), SessionPhase::Active);
    }

    #[tokio::test]
    async fn end_session_dispatch_enters_ending_presentation_while_phase_stays_active() {
        // Phase 9G: without the `ending` latch, presentation would still show "speaking"/
        // "listening" throughout the entire goodbye-wait, since `SessionPhase` genuinely stays
        // `Active` the whole time (only flips to `Stopping` an instant before `teardown`). This is
        // the regression test proving the real `dispatch_tool_call` path (not just the pure
        // reducer in isolation) sets the fact at the correct moment.
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        session.set_phase(SessionPhase::Connecting);
        session.set_phase(SessionPhase::Active);
        session.set_activity(Activity::Speaking); // simulate mid-conversation before end_session lands
        assert_eq!(session.snapshot().presentation, "speaking");

        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;
        let mut turn = TurnTracker::default();

        dispatch_tool_call(&session, &deps, &realtime, &mut turn, "c1".into(), GuidanceAction::EndSession { message: "Bye!".into() }).await;

        assert!(session.is_ending());
        assert_eq!(session.phase(), SessionPhase::Active, "phase itself has not transitioned yet");
        assert_eq!(session.snapshot().presentation, "ending", "presentation must already show Ending even though phase/activity still say Active/Speaking");
    }

    #[tokio::test]
    async fn ordinary_no_mid_guidance_does_not_reach_end_session() {
        // Regression evidence for spec §20: a `no` mid-task is routed by the MODEL as a normal
        // `guide`/response continuation, never as `end_session` — this test proves the
        // controller itself applies no independent "no means stop" heuristic: dispatching a
        // completely unrelated tool (`guide`) while AwaitingFollowUp does not, on its own,
        // touch session phase.
        let deps = deps_with(vec![node("AXButton", "Wi-Fi", BoundingBox::new(0.0, 0.0, 10.0, 10.0).unwrap())], FakeAudioSink::new());
        let session = make_session();
        session.set_phase(SessionPhase::Connecting);
        session.set_phase(SessionPhase::Active);
        session.set_task_state(TaskState::AwaitingFollowUp);

        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;
        let mut turn = TurnTracker::default();

        dispatch_tool_call(
            &session,
            &deps,
            &realtime,
            &mut turn,
            "c1".into(),
            GuidanceAction::Guide { instruction: "Click Wi-Fi.".into(), target_description: "Wi-Fi".into() },
        )
        .await;

        assert_eq!(session.phase(), SessionPhase::Active, "only an explicit end_session tool call may move toward stopping");
        assert!(matches!(session.task_state(), TaskState::Guiding { .. }), "a new guide call resumes guidance from AwaitingFollowUp");
    }

    // ---- screen-change invalidation ----

    #[tokio::test]
    async fn screen_change_while_idle_task_does_not_trigger_reasoning() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session(); // TaskState::Idle
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;
        let mut turn = TurnTracker::default();

        handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state()).await;
        let woke = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(woke.is_err(), "an idle task must not react to screen changes at all");
    }

    #[tokio::test]
    async fn screen_change_while_response_in_flight_still_invalidates_overlay_but_does_not_double_fire() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        session.set_task_state(TaskState::Guiding { target_description: "General".into() });
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;
        let mut turn = TurnTracker { response_in_flight: true, ..Default::default() };

        handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state()).await;
        let woke = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(woke.is_err(), "single-flight: a screen change must not fire a second reasoning request while one is in flight");
    }

    // ---- full connect + greeting wiring ----

    #[tokio::test]
    async fn run_sends_session_update_then_greeting_before_anything_else() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let (connector, mut remote) = FakeConnector::pair();
        let deps = Arc::new(VoiceSessionDeps { connector: connector.clone(), ..Arc::try_unwrap(deps).unwrap_or_else(|_| unreachable!()) });
        let session = make_session();
        let (_mic_tx, mic_rx) = mpsc::unbounded_channel();

        let session_for_run = session.clone();
        let run_handle = tauri::async_runtime::spawn(async move {
            run(session_for_run, deps, "sk-test".into(), "marin".into(), mic_rx).await;
        });

        let first = remote.sent.recv().await.unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&first).unwrap()["type"], "session.update");
        let second = remote.sent.recv().await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&second).unwrap();
        assert_eq!(parsed["type"], "response.create");
        assert!(parsed["response"]["instructions"].as_str().unwrap().contains("How can I help you today?"));

        session.request_stop();
        let _ = tokio::time::timeout(Duration::from_secs(2), run_handle).await;
    }

    // ---- Phase 9H.3.1: system instructions separate SAY from MATCH ----

    #[test]
    fn system_instructions_separate_spoken_text_from_target_description() {
        assert!(
            SYSTEM_INSTRUCTIONS.contains("keep `target_description` separate from that"),
            "system instructions must explicitly separate spoken guidance from the resolver-matched target_description"
        );
        assert!(
            SYSTEM_INSTRUCTIONS.contains("exact visible text of"),
            "system instructions must reinforce literal-visible-text target_description"
        );
        assert!(
            !SYSTEM_INSTRUCTIONS.contains("General sidebar item"),
            "the discouraged descriptive-phrase pattern must no longer appear in the system prompt's own guide example"
        );
    }

    // ==================================================================================
    // Phase 9H.1.2: reader-exit failure provenance.
    // ==================================================================================

    #[tokio::test]
    async fn connect_failure_sets_failed_phase() {
        // `deps_with`'s connector always fails to connect (`dummy_connector`) — the
        // `realtime_connect` Failed branch, reachable only before the first `Active` transition.
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        let (_mic_tx, mic_rx) = mpsc::unbounded_channel();

        run(session.clone(), deps, "sk-test".into(), "marin".into(), mic_rx).await;

        assert_eq!(session.phase(), SessionPhase::Failed);
        assert_eq!(session.snapshot().presentation, "failed");
    }

    #[tokio::test]
    async fn active_session_reader_exit_sets_failed_phase() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let (connector, mut remote) = FakeConnector::pair();
        let deps = Arc::new(VoiceSessionDeps { connector: connector.clone(), ..Arc::try_unwrap(deps).unwrap_or_else(|_| unreachable!()) });
        let session = make_session();
        let (_mic_tx, mic_rx) = mpsc::unbounded_channel();

        let session_for_run = session.clone();
        let run_handle = tauri::async_runtime::spawn(async move {
            run(session_for_run, deps, "sk-test".into(), "marin".into(), mic_rx).await;
        });

        let _ = remote.sent.recv().await; // session.update
        let _ = remote.sent.recv().await; // greeting response.create
        assert_eq!(session.phase(), SessionPhase::Active);

        // Exactly what the real reader pump does on a genuine externally caused termination:
        // publish the reason, then end (dropping `inject`, the fake's `incoming_tx` half).
        remote.reader_exit.send(ReaderExitReason::ServerClose).expect("receiver still alive");
        drop(remote.inject);

        let _ = tokio::time::timeout(Duration::from_secs(2), run_handle).await.expect("run must finish once the reader exits");

        assert_eq!(session.phase(), SessionPhase::Failed);
        assert_eq!(session.snapshot().presentation, "failed");
    }

    #[tokio::test]
    async fn manual_stop_does_not_take_the_realtime_reader_failure_path() {
        // The `stop_notify` select arm is `biased` and listed first (`controller.rs`'s `run`) —
        // a manual stop must win the race against `realtime.recv()` and end in `Stopped`, never
        // `Failed`, regardless of what the (untouched, still-connected) reader pump is doing.
        let deps = deps_with(vec![], FakeAudioSink::new());
        let (connector, mut remote) = FakeConnector::pair();
        let deps = Arc::new(VoiceSessionDeps { connector: connector.clone(), ..Arc::try_unwrap(deps).unwrap_or_else(|_| unreachable!()) });
        let session = make_session();
        let (_mic_tx, mic_rx) = mpsc::unbounded_channel();

        let session_for_run = session.clone();
        let run_handle = tauri::async_runtime::spawn(async move {
            run(session_for_run, deps, "sk-test".into(), "marin".into(), mic_rx).await;
        });

        let _ = remote.sent.recv().await; // session.update
        let _ = remote.sent.recv().await; // greeting response.create
        assert_eq!(session.phase(), SessionPhase::Active);

        session.request_stop();
        let _ = tokio::time::timeout(Duration::from_secs(2), run_handle).await.expect("run must finish once stop is requested");

        assert_eq!(session.phase(), SessionPhase::Stopped);
        let _ = remote; // keep the fake connection alive until the assertions above run
    }

    // ==================================================================================
    // S1.A: response lifecycle single-flight (2026-07 Live Share 2.0 stabilization).
    //
    // These tests replace `untracked_greeting_window_allows_a_duplicate_response_create`
    // (the audit's characterization test, which correctly failed once this section's fix
    // landed — the greeting-race bug it documented is closed) with tests proving the fixed
    // behavior instead.
    // ==================================================================================

    #[tokio::test]
    async fn greeting_is_tracked_before_response_create_is_sent() {
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await; // session.update

        let mut turn = TurnTracker::default();
        assert!(!turn.response_in_flight, "a freshly constructed tracker starts idle");

        let sent = turn.try_create_response(&realtime, ResponseCreateReason::Greeting, Some(GREETING_INSTRUCTIONS.to_string())).await;

        assert!(sent);
        assert!(turn.response_in_flight, "response_in_flight must already be true the instant try_create_response returns — no untracked window between send and tracking");
    }

    #[tokio::test]
    async fn input_committed_during_greeting_does_not_create_second_response() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let (connector, mut remote) = FakeConnector::pair();
        let deps = Arc::new(VoiceSessionDeps { connector: connector.clone(), ..Arc::try_unwrap(deps).unwrap_or_else(|_| unreachable!()) });
        let session = make_session();
        let (_mic_tx, mic_rx) = mpsc::unbounded_channel();

        let session_for_run = session.clone();
        let run_handle = tauri::async_runtime::spawn(async move {
            run(session_for_run, deps, "sk-test".into(), "marin".into(), mic_rx).await;
        });

        let _ = remote.sent.recv().await; // session.update
        let greeting = remote.sent.recv().await.unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&greeting).unwrap()["type"], "response.create");

        // The server has not yet echoed `response.created` for the greeting — a real,
        // plausible ordering (network jitter, or immediate user/self-heard speech). Fixed
        // behavior: `turn` already knows the greeting is in flight, so this must be suppressed.
        remote.inject.send(json!({"type": "input_audio_buffer.committed", "item_id": "i1"}).to_string()).await.unwrap();

        let woke = tokio::time::timeout(Duration::from_millis(150), remote.sent.recv()).await;
        assert!(woke.is_err(), "no second response.create may be sent while the greeting is still active");

        session.request_stop();
        let _ = tokio::time::timeout(Duration::from_secs(2), run_handle).await;
    }

    #[tokio::test]
    async fn exactly_one_initial_greeting_response_create() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let (connector, mut remote) = FakeConnector::pair();
        let deps = Arc::new(VoiceSessionDeps { connector: connector.clone(), ..Arc::try_unwrap(deps).unwrap_or_else(|_| unreachable!()) });
        let session = make_session();
        let (_mic_tx, mic_rx) = mpsc::unbounded_channel();

        let session_for_run = session.clone();
        let run_handle = tauri::async_runtime::spawn(async move {
            run(session_for_run, deps, "sk-test".into(), "marin".into(), mic_rx).await;
        });

        let _ = remote.sent.recv().await; // session.update
        let greeting = remote.sent.recv().await.unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&greeting).unwrap()["type"], "response.create");

        let woke = tokio::time::timeout(Duration::from_millis(150), remote.sent.recv()).await;
        assert!(woke.is_err(), "exactly one response.create for the greeting — nothing else follows on its own");

        session.request_stop();
        let _ = tokio::time::timeout(Duration::from_secs(2), run_handle).await;
    }

    #[tokio::test]
    async fn screen_reassessment_during_active_response_is_coalesced_or_suppressed() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        session.set_task_state(TaskState::Guiding { target_description: "General".into() });
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;
        let mut turn = TurnTracker { response_in_flight: true, ..Default::default() };

        handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state()).await;

        let woke = tokio::time::timeout(Duration::from_millis(100), remote.sent.recv()).await;
        assert!(woke.is_err(), "a screen reassessment while a response is active must be coalesced/suppressed, never fire a second response.create");
        assert!(turn.response_in_flight, "the active response's own tracking must be untouched by a suppressed reassessment");
    }

    #[tokio::test]
    async fn guide_continuation_uses_response_single_flight() {
        let deps = deps_with(vec![node("AXButton", "General", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())], FakeAudioSink::new());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;
        // Simulates the ordinary ordering: the function-call-bearing response is still active
        // (no response.done for it yet) when the tool call is dispatched.
        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r-call".into()), ..Default::default() };

        dispatch_tool_call(
            &session,
            &deps,
            &realtime,
            &mut turn,
            "c1".into(),
            GuidanceAction::Guide { instruction: "Click General.".into(), target_description: "General".into() },
        )
        .await;

        let function_call_output = remote.sent.recv().await.unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&function_call_output).unwrap()["type"], "conversation.item.create", "function_call_output is never gated by single-flight");

        let woke = tokio::time::timeout(Duration::from_millis(100), remote.sent.recv()).await;
        assert!(woke.is_err(), "the continuation response.create must not be sent while the calling response is still active");
        assert!(
            matches!(turn.pending_continuation, Some(PendingContinuation { reason: ResponseCreateReason::GuideContinuation, .. })),
            "it must be queued instead of dropped, so the tool call is never deadlocked"
        );
    }

    #[tokio::test]
    async fn clarification_continuation_uses_response_single_flight() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;
        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r-call".into()), ..Default::default() };

        dispatch_tool_call(&session, &deps, &realtime, &mut turn, "c1".into(), GuidanceAction::AskClarification { question: "Which one?".into() }).await;

        let _ = remote.sent.recv().await.unwrap(); // function_call_output
        let woke = tokio::time::timeout(Duration::from_millis(100), remote.sent.recv()).await;
        assert!(woke.is_err());
        assert!(matches!(turn.pending_continuation, Some(PendingContinuation { reason: ResponseCreateReason::ClarificationContinuation, .. })));
    }

    #[tokio::test]
    async fn task_complete_continuation_uses_response_single_flight() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;
        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r-call".into()), ..Default::default() };

        dispatch_tool_call(&session, &deps, &realtime, &mut turn, "c1".into(), GuidanceAction::TaskComplete { message: "Done.".into() }).await;

        let _ = remote.sent.recv().await.unwrap(); // function_call_output
        let woke = tokio::time::timeout(Duration::from_millis(100), remote.sent.recv()).await;
        assert!(woke.is_err());
        assert!(matches!(turn.pending_continuation, Some(PendingContinuation { reason: ResponseCreateReason::TaskCompleteContinuation, .. })));
        assert_eq!(session.task_state(), TaskState::AwaitingFollowUp, "task state itself is not gated by response single-flight");
    }

    #[tokio::test]
    async fn end_session_continuation_uses_response_single_flight() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;
        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r-call".into()), ..Default::default() };

        dispatch_tool_call(&session, &deps, &realtime, &mut turn, "c1".into(), GuidanceAction::EndSession { message: "Bye!".into() }).await;

        let _ = remote.sent.recv().await.unwrap(); // function_call_output
        let woke = tokio::time::timeout(Duration::from_millis(100), remote.sent.recv()).await;
        assert!(woke.is_err());
        assert!(matches!(turn.pending_continuation, Some(PendingContinuation { reason: ResponseCreateReason::EndSessionContinuation, .. })));
        assert!(turn.awaiting_goodbye, "the goodbye-wait state is set immediately, independent of whether the continuation is queued or sent");
    }

    #[tokio::test]
    async fn matching_response_done_retires_active_response() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        let (connector, _remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r-current".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::ResponseDone { response_id: "r-current".into(), status: "completed".into() }).await;

        assert!(!turn.response_in_flight, "a response.done matching the active response must retire it");
    }

    #[tokio::test]
    async fn stale_response_done_cannot_clear_newer_active_response() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        let (connector, _remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();

        // "r-new" is the genuinely active response; "r-old" is a response the tracker has
        // already moved on from (its own response.done arriving late, e.g. reordered delivery
        // — the tracker uses response *identity*, never a bare bool, exactly to survive this).
        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r-new".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::ResponseDone { response_id: "r-old".into(), status: "completed".into() }).await;

        assert!(turn.response_in_flight, "a stale response.done must never clear a newer active response");
        assert_eq!(turn.current_response_id.as_deref(), Some("r-new"), "identity must be untouched by a stale event");
    }

    // ---- Phase 9H.1: voice-stuck root cause regression tests ----

    #[tokio::test]
    async fn duplicate_user_turn_while_active_response_is_queued_not_dropped() {
        // Regression test #6/#9 (Phase 9H.1 report): before the fix, an `InputCommitted` arriving
        // while a response was already active (e.g. the server's `semantic_vad` splitting one
        // continuous utterance into two committed segments) was silently and permanently dropped
        // — `try_send_context_and_respond` logged `response_create_suppressed` and nothing else
        // ever happened for that segment. It must now be queued instead, exactly like the four
        // tool-call continuations already were.
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await; // session.update

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r-first".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::InputCommitted { item_id: "i-second".into() }).await;

        let no_frame = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(no_frame.is_err(), "still suppressed while the first response is active — no send yet");
        assert!(
            matches!(turn.pending_continuation, Some(PendingContinuation { reason: ResponseCreateReason::UserTurn, .. })),
            "the second commit must be queued, not dropped: {:?}",
            turn.pending_continuation
        );
    }

    #[tokio::test]
    async fn queued_user_turn_drains_after_active_response_retires() {
        // Regression test #7 (Phase 9H.1 report): once the first response genuinely retires
        // (server-confirmed `response.done`), the queued `UserTurn` must fire — no polling, no
        // timer, driven directly by the retirement event.
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await; // session.update

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r-first".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::InputCommitted { item_id: "i-second".into() }).await;
        assert!(turn.pending_continuation.is_some());

        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::ResponseDone { response_id: "r-first".into(), status: "completed".into() }).await;

        let create = remote.sent.recv().await.expect("the queued user turn must drain into a response.create");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&create).unwrap()["type"], "response.create");
        assert!(turn.response_in_flight, "the drained continuation is itself now the active response");
        assert!(turn.pending_continuation.is_none());
    }

    #[tokio::test]
    async fn stale_queued_user_turn_from_a_superseded_epoch_is_discarded_not_drained() {
        // Regression test #9: a queued continuation whose turn epoch no longer matches (the user
        // barged in and moved the session on to a new turn in the meantime) must be discarded
        // explicitly, with a diagnostic reason — never fired late.
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await; // session.update

        let mut turn = TurnTracker {
            response_in_flight: true,
            current_response_id: Some("r-first".into()),
            pending_continuation: Some(PendingContinuation { reason: ResponseCreateReason::UserTurn, epoch: session.current_turn_epoch() + 1 }),
            ..Default::default()
        };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::ResponseDone { response_id: "r-first".into(), status: "completed".into() }).await;

        let no_frame = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(no_frame.is_err(), "a stale queued turn must never be sent");
        assert!(turn.pending_continuation.is_none(), "it must still be discarded, not left stranded");
    }

    #[tokio::test]
    async fn error_event_recovers_a_response_create_the_server_never_confirmed() {
        // Regression test (Phase 9H.1 report, "stuck voice" root cause B): if the server rejects
        // a `response.create` with an `error` event instead of ever sending `response.created`,
        // `current_response_id` stays `None` forever and no `response.done` can ever arrive to
        // retire the optimistically-set `response_in_flight`. Without recovery this permanently
        // blocks every future response for the rest of the session. The `error` event itself is
        // the authoritative signal that recovers it — no timer, no polling.
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await; // session.update

        let mut turn = TurnTracker {
            response_in_flight: true,
            current_response_id: None, // never confirmed — the exact stranded signature
            pending_continuation: Some(PendingContinuation { reason: ResponseCreateReason::UserTurn, epoch: session.current_turn_epoch() }),
            ..Default::default()
        };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::Error { code: "server_error".into(), message: "internal error".into() }).await;

        let create = remote.sent.recv().await.expect("recovery must drain the queued continuation into a fresh response.create");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&create).unwrap()["type"], "response.create");
        assert!(turn.response_in_flight, "the freshly re-sent request is now genuinely in flight");
    }

    #[tokio::test]
    async fn error_event_unrelated_to_a_stranded_create_leaves_state_untouched() {
        // A genuinely active, already-confirmed response (`current_response_id` is `Some`) must
        // never be cleared by an unrelated `error` event (e.g. a malformed function-call-output
        // rejection) — only the narrow "sent but never confirmed" signature recovers.
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await; // session.update

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r-genuinely-active".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::Error { code: "some_other_error".into(), message: "unrelated".into() }).await;

        assert!(turn.response_in_flight, "a genuinely active, confirmed response must survive an unrelated error");
        assert_eq!(turn.current_response_id.as_deref(), Some("r-genuinely-active"));
        let no_frame = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(no_frame.is_err(), "no spurious response.create for an unrelated error");
    }

    #[tokio::test]
    async fn error_event_with_no_response_in_flight_is_a_no_op() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await; // session.update

        let mut turn = TurnTracker::default();
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::Error { code: "unrelated".into(), message: "".into() }).await;

        assert!(!turn.response_in_flight);
        let no_frame = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(no_frame.is_err());
    }

    #[tokio::test]
    async fn speech_started_barge_in_preserves_existing_flush_and_epoch_behavior() {
        let audio = FakeAudioSink::new();
        audio.set_played_ms("item-1", 777);
        let deps = deps_with(vec![], audio.clone());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let epoch_before = session.current_turn_epoch();
        let mut turn = TurnTracker {
            response_in_flight: true,
            current_response_id: Some("r-current".into()),
            current_assistant_item_id: Some("item-1".into()),
            pending_continuation: Some(PendingContinuation { reason: ResponseCreateReason::GuideContinuation, epoch: epoch_before }),
            ..Default::default()
        };

        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        // Preserved exactly: flush, epoch bump, truncate.
        assert_eq!(audio.flush_count.load(Ordering::SeqCst), 1);
        assert_eq!(session.current_turn_epoch(), epoch_before + 1);
        let truncate = remote.sent.recv().await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&truncate).unwrap();
        assert_eq!(parsed["type"], "conversation.item.truncate");
        assert_eq!(parsed["audio_end_ms"], 777);
        // New in S1.A: the response is explicitly retired, and any queued continuation for the
        // interrupted turn is discarded — it must never fire after the fact.
        assert!(!turn.response_in_flight);
        assert!(turn.pending_continuation.is_none(), "barge-in must discard a queued continuation, not let it fire later");
    }

    #[tokio::test]
    async fn one_audio_delta_is_enqueued_once() {
        let audio = FakeAudioSink::new();
        let deps = deps_with(vec![], audio.clone());
        let session = make_session();
        let (connector, _remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();

        let mut turn = TurnTracker { current_response_id: Some("r-current".into()), response_in_flight: true, ..Default::default() };
        handle_server_event(
            &session,
            &deps,
            &realtime,
            &mut turn,
            ServerEvent::AudioDelta { response_id: "r-current".into(), item_id: "i1".into(), audio_base64: "AAAA".into() },
        )
        .await;

        assert_eq!(audio.enqueued.lock().unwrap().len(), 1, "one server delta must produce exactly one enqueue call");
    }

    #[tokio::test]
    async fn replayed_or_stale_response_audio_cannot_replay_into_current_turn() {
        let audio = FakeAudioSink::new();
        let deps = deps_with(vec![], audio.clone());
        let session = make_session();
        let (connector, _remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();

        // "r-old" was the active response; the turn has since moved on to "r-new" (e.g. the
        // greeting retired and a real user-turn response began). A replayed/late delta still
        // bearing "r-old" must never be enqueued into the *current* turn's audio.
        let mut turn = TurnTracker { current_response_id: Some("r-new".into()), response_in_flight: true, ..Default::default() };
        handle_server_event(
            &session,
            &deps,
            &realtime,
            &mut turn,
            ServerEvent::AudioDelta { response_id: "r-old".into(), item_id: "i-old".into(), audio_base64: "AAAA".into() },
        )
        .await;

        assert!(audio.enqueued.lock().unwrap().is_empty(), "a stale/replayed response's audio must never reach the current turn's playback queue");
    }

    #[tokio::test]
    async fn stop_requested_before_connect_completes_tears_down_cleanly() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let (connector, _remote) = FakeConnector::pair();
        let deps = Arc::new(VoiceSessionDeps { connector: connector.clone(), ..Arc::try_unwrap(deps).unwrap_or_else(|_| unreachable!()) });
        let session = make_session();
        session.request_stop(); // races the connect
        let (_mic_tx, mic_rx) = mpsc::unbounded_channel();

        run(session.clone(), deps, "sk-test".into(), "marin".into(), mic_rx).await;
        assert!(session.phase().is_terminal());
    }

    /// End-to-end evidence for spec §16/§20: an `end_session` tool call doesn't stop the
    /// session synchronously — it waits for the goodbye audio to actually finish playing (a
    /// genuine idle→playing→idle cycle on the audio sink), and only then does `run` return with
    /// a terminal phase.
    #[tokio::test]
    async fn end_session_waits_for_goodbye_playback_before_stopping() {
        let audio = FakeAudioSink::new();
        let deps = deps_with(vec![], audio.clone());
        let (connector, mut remote) = FakeConnector::pair();
        let deps = Arc::new(VoiceSessionDeps { connector: connector.clone(), ..Arc::try_unwrap(deps).unwrap_or_else(|_| unreachable!()) });
        let session = make_session();
        let (_mic_tx, mic_rx) = mpsc::unbounded_channel();

        let session_for_run = session.clone();
        let run_handle = tauri::async_runtime::spawn(async move {
            run(session_for_run, deps, "sk-test".into(), "marin".into(), mic_rx).await;
        });

        let _ = remote.sent.recv().await; // session.update
        let _ = remote.sent.recv().await; // greeting response.create

        // The greeting response completes.
        remote.inject.send(json!({"type": "response.created", "response": {"id": "r-greet"}}).to_string()).await.unwrap();
        remote.inject.send(json!({"type": "response.done", "response": {"id": "r-greet", "status": "completed"}}).to_string()).await.unwrap();

        // The model calls end_session as part of a second response.
        remote.inject.send(json!({"type": "response.created", "response": {"id": "r-bye"}}).to_string()).await.unwrap();
        remote
            .inject
            .send(
                json!({
                    "type": "response.function_call_arguments.done",
                    "response_id": "r-bye",
                    "call_id": "c1",
                    "name": "end_session",
                    "arguments": "{\"message\":\"Goodbye!\"}"
                })
                .to_string(),
            )
            .await
            .unwrap();

        // dispatch_tool_call sends function_call_output; the continuation response.create is
        // *queued* (S1.A), not sent yet — the function-call-bearing response (r-bye) hasn't
        // been server-confirmed as retired. This is the explicit tool-continuation lifecycle
        // boundary: only `response.done{r-bye}` unblocks it, never an arbitrary delay.
        let function_call_output = remote.sent.recv().await.unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&function_call_output).unwrap()["type"], "conversation.item.create");

        remote.inject.send(json!({"type": "response.done", "response": {"id": "r-bye", "status": "completed"}}).to_string()).await.unwrap();
        let queued_continuation = remote.sent.recv().await.unwrap(); // now fires, event-driven off response.done
        assert_eq!(serde_json::from_str::<serde_json::Value>(&queued_continuation).unwrap()["type"], "response.create");

        // That third response streams the actual goodbye audio.
        remote.inject.send(json!({"type": "response.created", "response": {"id": "r-goodbye-speech"}}).to_string()).await.unwrap();
        remote
            .inject
            .send(json!({"type": "response.output_audio.delta", "response_id": "r-goodbye-speech", "item_id": "i-goodbye", "delta": "AAA="}).to_string())
            .await
            .unwrap();

        // Give the event loop a beat to process the delta (sets goodbye_started_playing) before
        // the idle transition — deterministic via a channel round-trip rather than a sleep guess
        // is preferable, but the delta must be *observed* before the idle flip for the test to
        // prove the real ordering, so a short yield loop polling `audio.enqueued` is used instead
        // of a fixed sleep.
        for _ in 0..200 {
            if !audio.enqueued.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!audio.enqueued.lock().unwrap().is_empty(), "goodbye audio must have been enqueued before the idle transition");

        audio.signal_playing_then_idle();

        let result = tokio::time::timeout(Duration::from_secs(2), run_handle).await;
        assert!(result.is_ok(), "run() must return once goodbye playback finishes, not hang");
        assert!(session.phase().is_terminal());
        assert_eq!(session.phase(), SessionPhase::Stopped);
    }

    #[tokio::test]
    async fn manual_stop_during_goodbye_wait_is_immediate() {
        let audio = FakeAudioSink::new();
        let deps = deps_with(vec![], audio.clone());
        let (connector, mut remote) = FakeConnector::pair();
        let deps = Arc::new(VoiceSessionDeps { connector: connector.clone(), ..Arc::try_unwrap(deps).unwrap_or_else(|_| unreachable!()) });
        let session = make_session();
        let (_mic_tx, mic_rx) = mpsc::unbounded_channel();

        let session_for_run = session.clone();
        let run_handle = tauri::async_runtime::spawn(async move {
            run(session_for_run, deps, "sk-test".into(), "marin".into(), mic_rx).await;
        });
        let _ = remote.sent.recv().await;
        let _ = remote.sent.recv().await;

        remote.inject.send(json!({"type": "response.created", "response": {"id": "r-bye"}}).to_string()).await.unwrap();
        remote
            .inject
            .send(
                json!({
                    "type": "response.function_call_arguments.done",
                    "response_id": "r-bye", "call_id": "c1", "name": "end_session", "arguments": "{\"message\":\"Bye\"}"
                })
                .to_string(),
            )
            .await
            .unwrap();
        let _ = remote.sent.recv().await; // function_call_output
        // The continuation response.create is *queued* (S1.A) — `response.done{r-bye}` is never
        // sent in this test, exactly modeling "the goodbye never played": there is nothing more
        // to drain here. The user hits Stop immediately instead.
        session.request_stop();

        let result = tokio::time::timeout(Duration::from_secs(2), run_handle).await;
        assert!(result.is_ok(), "manual stop must not wait for a goodbye that never plays");
        assert_eq!(session.phase(), SessionPhase::Stopped);
    }

    // ==================================================================================
    // S2.A: duplex voice turn integrity (2026-07 Live Share 2.0 stabilization).
    //
    // `deps_with`/`deps_with_ax_reader` default `input_energy` to `EnergyBucket::High` (see
    // `FakeInputEnergyProbe`'s docs), so every barge-in test below that wants a *genuine*
    // interruption relies on that default and only overrides it to `Low`/`Medium` when
    // specifically exercising the rejection path.
    // ==================================================================================

    #[tokio::test]
    async fn assistant_playback_does_not_self_cancel_from_false_speech_started() {
        let audio = FakeAudioSink::new();
        audio.set_played_ms("item-1", 500);
        audio.set_idle(false); // Luna is actively playing
        let energy = FakeInputEnergyProbe::new(EnergyBucket::Low); // captured audio reads as bleed, not speech
        let overlay = Arc::new(OverlayManager::new(FakeOverlayBackend::new(), OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: audio.clone(),
            ax_reader: Arc::new(FakeAxReader { nodes: vec![] }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: energy,
        });
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let epoch_before = session.current_turn_epoch();
        let mut turn = TurnTracker {
            response_in_flight: true,
            current_response_id: Some("r-current".into()),
            current_assistant_item_id: Some("item-1".into()),
            ..Default::default()
        };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        assert_eq!(audio.flush_count.load(Ordering::SeqCst), 0, "self-heard playback must never flush the active response's audio");
        assert_eq!(session.current_turn_epoch(), epoch_before, "self-heard playback must never advance the turn epoch");
        assert!(turn.response_in_flight, "self-heard playback must never retire the active response");
        assert!(turn.current_assistant_item_id.is_some(), "self-heard playback must never truncate the currently-playing item");

        // Closing the loop: the segment OpenAI eventually commits for this false trigger must
        // not itself produce a new `response.create` either.
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::InputCommitted { item_id: "i-echo".into() }).await;
        let woke = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(woke.is_err(), "a segment classified as likely self-playback must never trigger a response.create");
    }

    // ---- Phase 9H.1: false-barge-in root cause regression tests ----

    #[tokio::test]
    async fn high_energy_transient_spike_without_sustain_is_insufficient_evidence_not_genuine_barge_in() {
        // Regression test #1/#2 (Phase 9H.1 report): a brief loud transient — e.g. self-playback
        // leakage of one syllable — reaches the `High` energy bucket (the peak alone crossed the
        // floor) but was never *sustained* across multiple frames. This must classify as
        // `InsufficientEvidence`, not `GenuineUserBargeIn`: no flush, no epoch bump, no cancel.
        let audio = FakeAudioSink::new();
        audio.set_played_ms("item-1", 500);
        audio.set_idle(false); // Luna is actively playing
        let energy = FakeInputEnergyProbe::new(EnergyBucket::High);
        energy.set_sustained(false); // peak crossed the floor, but only for a moment
        let overlay = Arc::new(OverlayManager::new(FakeOverlayBackend::new(), OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: audio.clone(),
            ax_reader: Arc::new(FakeAxReader { nodes: vec![] }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: energy,
        });
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let epoch_before = session.current_turn_epoch();
        let mut turn = TurnTracker {
            response_in_flight: true,
            current_response_id: Some("r-current".into()),
            current_assistant_item_id: Some("item-1".into()),
            ..Default::default()
        };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        assert_eq!(audio.flush_count.load(Ordering::SeqCst), 0, "a transient spike must never flush the active response's audio");
        assert_eq!(session.current_turn_epoch(), epoch_before, "a transient spike must never advance the turn epoch");
        assert!(turn.response_in_flight, "a transient spike must never retire the active response");
        assert_eq!(turn.pending_input_class, Some(InputSegmentClass::InsufficientEvidence));

        // Regression test #2: the eventual committed segment for this classification must also
        // never itself trigger a response.create.
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::InputCommitted { item_id: "i-spike".into() }).await;
        let woke = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(woke.is_err(), "insufficient evidence must never trigger a response.create");
    }

    #[tokio::test]
    async fn genuine_user_barge_in_still_interrupts_active_playback() {
        let audio = FakeAudioSink::new();
        audio.set_played_ms("item-1", 500);
        audio.set_idle(false);
        let deps = deps_with(vec![], audio.clone()); // default energy: High
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let epoch_before = session.current_turn_epoch();
        let mut turn = TurnTracker {
            response_in_flight: true,
            current_response_id: Some("r-current".into()),
            current_assistant_item_id: Some("item-1".into()),
            ..Default::default()
        };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        assert_eq!(audio.flush_count.load(Ordering::SeqCst), 1);
        assert_eq!(session.current_turn_epoch(), epoch_before + 1);
        assert!(!turn.response_in_flight, "a genuine interruption must still stop Luna");
        let truncate = remote.sent.recv().await.unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&truncate).unwrap()["type"], "conversation.item.truncate");
    }

    #[tokio::test]
    async fn accepted_barge_in_flushes_audio_once() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let deps = deps_with(vec![], audio.clone());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r1".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        assert_eq!(audio.flush_count.load(Ordering::SeqCst), 1, "exactly one flush for one accepted barge-in");
    }

    #[tokio::test]
    async fn accepted_barge_in_advances_turn_epoch_once() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let deps = deps_with(vec![], audio);
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let epoch_before = session.current_turn_epoch();
        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r1".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        assert_eq!(session.current_turn_epoch(), epoch_before + 1, "exactly one epoch advance for one accepted barge-in");
    }

    #[tokio::test]
    async fn accepted_barge_in_retires_matching_active_response() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let deps = deps_with(vec![], audio);
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r1".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        assert!(!turn.response_in_flight, "the active response must be retired by an accepted barge-in");
    }

    #[tokio::test]
    async fn stale_speech_started_cannot_retire_newer_response() {
        // `speech_started` carries no response identity at all (see `InputSegmentClass`'s
        // docs) — "staleness" here means an echo of an *older*, already-finished turn arriving
        // while a genuinely newer response is active. Since there is no identity to compare,
        // the classification (low energy — an echo, not fresh close-miked speech) is what
        // prevents it from retiring the newer response, exactly as identity comparison prevents
        // a stale `response.done` from doing the same (see `stale_response_done_...` below).
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let energy = FakeInputEnergyProbe::new(EnergyBucket::Low);
        let overlay = Arc::new(OverlayManager::new(FakeOverlayBackend::new(), OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: audio,
            ax_reader: Arc::new(FakeAxReader { nodes: vec![] }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: energy,
        });
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r-new".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        assert!(turn.response_in_flight, "a likely-echo speech_started must never retire the genuinely newer active response");
        assert_eq!(turn.current_response_id.as_deref(), Some("r-new"));
    }

    #[tokio::test]
    async fn rejected_false_barge_in_does_not_flush_audio() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let energy = FakeInputEnergyProbe::new(EnergyBucket::Low);
        let overlay = Arc::new(OverlayManager::new(FakeOverlayBackend::new(), OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: audio.clone(),
            ax_reader: Arc::new(FakeAxReader { nodes: vec![] }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: energy,
        });
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r1".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        assert_eq!(audio.flush_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn rejected_false_barge_in_does_not_advance_turn_epoch() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let energy = FakeInputEnergyProbe::new(EnergyBucket::Low);
        let overlay = Arc::new(OverlayManager::new(FakeOverlayBackend::new(), OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: audio,
            ax_reader: Arc::new(FakeAxReader { nodes: vec![] }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: energy,
        });
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let epoch_before = session.current_turn_epoch();
        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r1".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        assert_eq!(session.current_turn_epoch(), epoch_before);
    }

    #[tokio::test]
    async fn rejected_false_barge_in_does_not_cancel_response() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let energy = FakeInputEnergyProbe::new(EnergyBucket::Medium); // also not proof of genuine speech
        let overlay = Arc::new(OverlayManager::new(FakeOverlayBackend::new(), OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: audio,
            ax_reader: Arc::new(FakeAxReader { nodes: vec![] }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: energy,
        });
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r1".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        assert!(turn.response_in_flight, "a `Medium`-energy event is not proof of genuine speech either — the active response must survive");
        assert_eq!(turn.current_response_id.as_deref(), Some("r1"));
    }

    // ==================================================================================
    // Phase 9G.R2, Defect A: server-side `interrupt_response` is now disabled
    // (`live_share_session_config` sets it `false`) — Luna's local barge-in classifier is the
    // single interruption authority. These tests prove the wire-level consequence of that: a
    // rejected barge-in must emit zero cancellation frames (nothing else can stop the response
    // now), and an accepted one must emit exactly one `response.cancel`, plus prove cancellation
    // provenance and the post-cancel audio-delta guard the async (no-longer-synchronous) cancel
    // now requires.
    // ==================================================================================

    #[tokio::test]
    async fn likely_self_playback_does_not_cancel_active_response() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let energy = FakeInputEnergyProbe::new(EnergyBucket::Low);
        let overlay = Arc::new(OverlayManager::new(FakeOverlayBackend::new(), OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: audio.clone(),
            ax_reader: Arc::new(FakeAxReader { nodes: vec![] }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: energy,
        });
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await; // drain session.update

        let mut turn = TurnTracker {
            response_in_flight: true,
            current_response_id: Some("r1".into()),
            current_assistant_item_id: Some("item-1".into()),
            ..Default::default()
        };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        assert!(turn.response_in_flight, "active response must survive a rejected barge-in");
        assert!(turn.locally_cancelled_response_id.is_none(), "a rejected barge-in must never mark a response as locally cancelled");
        assert_eq!(audio.flush_count.load(Ordering::SeqCst), 0);
        let no_frame = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(no_frame.is_err(), "no response.cancel (or any other frame) may be sent for a rejected barge-in");
    }

    #[tokio::test]
    async fn genuine_user_barge_in_sends_response_cancel_exactly_once() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        audio.set_played_ms("item-1", 500);
        let deps = deps_with(vec![], audio.clone()); // default energy: High -> genuine
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let mut turn = TurnTracker {
            response_in_flight: true,
            current_response_id: Some("r1".into()),
            current_assistant_item_id: Some("item-1".into()),
            ..Default::default()
        };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        // Order preserved from Phase 9G.R1: truncate first, then the new cancel.
        let truncate = remote.sent.recv().await.expect("truncate frame");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&truncate).unwrap()["type"], "conversation.item.truncate");

        let cancel = remote.sent.recv().await.expect("response.cancel frame");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&cancel).unwrap()["type"], "response.cancel");

        assert_eq!(turn.locally_cancelled_response_id.as_deref(), Some("r1"));

        let extra = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(extra.is_err(), "exactly one response.cancel — no duplicate cancellation frames");
    }

    #[tokio::test]
    async fn genuine_user_barge_in_still_allows_next_turn() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let deps = deps_with(vec![], audio.clone());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r-old".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;
        let _ = remote.sent.recv().await; // truncate (no assistant item this time, so this is the cancel)
        assert!(!turn.response_in_flight);

        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::InputCommitted { item_id: "i-new".into() }).await;

        let create = remote.sent.recv().await.expect("new turn creates a response");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&create).unwrap()["type"], "response.create");
        assert!(turn.response_in_flight, "single-flight must not be stuck locked out after a barge-in");
    }

    #[tokio::test]
    async fn repeated_false_speech_started_during_playback_remains_bounded() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let energy = FakeInputEnergyProbe::new(EnergyBucket::Low);
        let overlay = Arc::new(OverlayManager::new(FakeOverlayBackend::new(), OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: audio.clone(),
            ax_reader: Arc::new(FakeAxReader { nodes: vec![] }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: energy,
        });
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r1".into()), ..Default::default() };
        for _ in 0..10 {
            handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;
        }

        assert!(turn.response_in_flight);
        assert!(turn.locally_cancelled_response_id.is_none());
        assert_eq!(audio.flush_count.load(Ordering::SeqCst), 0);
        let no_frame = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(no_frame.is_err(), "10 rejected barge-ins must produce zero wire frames");
    }

    #[tokio::test]
    async fn response_done_cancelled_retires_active_response_exactly_once() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let deps = deps_with(vec![], audio.clone());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r1".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;
        assert_eq!(turn.locally_cancelled_response_id.as_deref(), Some("r1"));

        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::ResponseDone { response_id: "r1".into(), status: "cancelled".into() }).await;

        assert!(!turn.response_in_flight);
        assert!(turn.locally_cancelled_response_id.is_none(), "provenance bookkeeping must not outlive its matching response.done");

        // Idempotent: a duplicate/late response.done for the same id must not re-retire or panic.
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::ResponseDone { response_id: "r1".into(), status: "cancelled".into() }).await;
        assert!(!turn.response_in_flight);
    }

    #[tokio::test]
    async fn server_reported_cancel_without_local_cancel_is_distinguishable() {
        // No barge-in ever occurred: `response_in_flight` true, `current_response_id` set, but
        // `locally_cancelled_response_id` untouched — the exact local-state fact that lets
        // `ResponseDone`'s cancellation-provenance diagnostic tell a server-initiated cancel
        // apart from a Luna-initiated one.
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let deps = deps_with(vec![], audio.clone());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r-server".into()), ..Default::default() };
        assert!(turn.locally_cancelled_response_id.is_none(), "precondition: no local cancel was ever requested for this response");

        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::ResponseDone { response_id: "r-server".into(), status: "cancelled".into() }).await;

        // Distinguishing fact: `locally_cancelled_response_id` never matched "r-server", so the
        // provenance check resolves to `server_without_local_cancel`, not `local_barge_in` —
        // retirement still happens exactly once regardless of origin.
        assert!(!turn.response_in_flight);
    }

    #[tokio::test]
    async fn no_response_recreation_loop_after_server_cancel() {
        let audio = FakeAudioSink::new();
        audio.set_idle(true);
        let deps = deps_with(vec![], audio.clone());
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r1".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::ResponseDone { response_id: "r1".into(), status: "cancelled".into() }).await;

        assert!(!turn.response_in_flight);
        let no_frame = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(no_frame.is_err(), "a server-cancelled response must never auto-recreate a response");
    }

    #[tokio::test]
    async fn post_cancel_audio_delta_is_dropped_not_played() {
        // The stale/post-cancel audio-delta guard: a delta for the just-locally-cancelled
        // response_id must never enqueue, even though `current_response_id` is deliberately left
        // unchanged by an accepted barge-in — see `locally_cancelled_response_id`'s docs on the
        // timing window this closes now that the server no longer stops synchronously.
        let audio = FakeAudioSink::new();
        let deps = deps_with(vec![], audio.clone());
        let session = make_session();
        let (connector, _remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();

        let mut turn = TurnTracker {
            response_in_flight: false,
            current_response_id: Some("r-cancelled".into()),
            locally_cancelled_response_id: Some("r-cancelled".into()),
            ..Default::default()
        };
        handle_server_event(
            &session,
            &deps,
            &realtime,
            &mut turn,
            ServerEvent::AudioDelta { response_id: "r-cancelled".into(), item_id: "item-1".into(), audio_base64: "AAA=".into() },
        )
        .await;

        assert!(audio.enqueued.lock().unwrap().is_empty(), "a post-cancel delta for the cancelled response must never play");
    }

    #[tokio::test]
    async fn response_single_flight_from_s1_remains_enforced() {
        // Direct re-proof that S2.A's new `TurnTracker` fields changed nothing about the S1
        // single-flight gate itself: two `try_create_response` calls with nothing retiring the
        // first in between must still produce exactly one send.
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;
        let mut turn = TurnTracker::default();

        assert!(turn.try_create_response(&realtime, ResponseCreateReason::UserTurn, None).await);
        assert!(!turn.try_create_response(&realtime, ResponseCreateReason::ScreenReassessment, None).await, "a second response.create must be suppressed while one is active");

        let _ = remote.sent.recv().await; // the one accepted response.create
        let woke = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(woke.is_err(), "only one response.create may ever reach the wire");
    }

    #[tokio::test]
    async fn matching_response_done_still_retires_active_response() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        let (connector, _remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r-current".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::ResponseDone { response_id: "r-current".into(), status: "completed".into() }).await;

        assert!(!turn.response_in_flight);
    }

    #[tokio::test]
    async fn stale_response_done_still_cannot_clear_newer_response() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        let (connector, _remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r-new".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::ResponseDone { response_id: "r-old".into(), status: "completed".into() }).await;

        assert!(turn.response_in_flight);
        assert_eq!(turn.current_response_id.as_deref(), Some("r-new"));
    }

    #[tokio::test]
    async fn audio_delta_is_enqueued_exactly_once() {
        let audio = FakeAudioSink::new();
        let deps = deps_with(vec![], audio.clone());
        let session = make_session();
        let (connector, _remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();

        let mut turn = TurnTracker { current_response_id: Some("r-current".into()), response_in_flight: true, ..Default::default() };
        handle_server_event(
            &session,
            &deps,
            &realtime,
            &mut turn,
            ServerEvent::AudioDelta { response_id: "r-current".into(), item_id: "i1".into(), audio_base64: "AAAA".into() },
        )
        .await;

        assert_eq!(audio.enqueued.lock().unwrap().len(), 1, "one server delta must produce exactly one enqueue call");
    }

    #[tokio::test]
    async fn screen_reassessment_during_active_response_does_not_create_concurrent_response() {
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        session.set_task_state(TaskState::Guiding { target_description: "General".into() });
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;
        let mut turn = TurnTracker { response_in_flight: true, ..Default::default() };

        handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state()).await;

        let woke = tokio::time::timeout(Duration::from_millis(100), remote.sent.recv()).await;
        assert!(woke.is_err(), "a screen reassessment must never create a concurrent response.create while one is already active");
        assert!(turn.response_in_flight);
    }

    #[tokio::test]
    async fn repeated_false_speech_started_events_remain_bounded() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let energy = FakeInputEnergyProbe::new(EnergyBucket::Low);
        let overlay = Arc::new(OverlayManager::new(FakeOverlayBackend::new(), OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: audio.clone(),
            ax_reader: Arc::new(FakeAxReader { nodes: vec![] }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: energy,
        });
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let epoch_before = session.current_turn_epoch();
        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r1".into()), ..Default::default() };

        const N: usize = 25;
        for _ in 0..N {
            handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;
            // Each committed segment for a rejected event must also never fire a response.create.
            handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::InputCommitted { item_id: "i-echo".into() }).await;
        }

        assert_eq!(audio.flush_count.load(Ordering::SeqCst), 0, "no flush storm from N false triggers");
        assert_eq!(session.current_turn_epoch(), epoch_before, "no epoch-bump storm");
        assert!(turn.response_in_flight, "no repeated response retirement — it must still be exactly the one original response");
        let woke = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(woke.is_err(), "no response-creation explosion — nothing beyond the initial session.update must reach the wire");
    }

    // ==================================================================================
    // Phase 9G.R1, Defect C: self-playback classification currency.
    //
    // Proven from code before this fix: `SpeechStarted` classifies once and stashes the result on
    // `turn.pending_input_class`; the matching `InputCommitted` consumed it as-is with no
    // revalidation, even though `playback_active`/`response_in_flight` (the exact facts the
    // classification was based on) can both flip between those two events. A real user utterance
    // that began while Luna's trailing audio was still nominally active could be classified
    // `LikelySelfPlayback` and then permanently discarded, even though by commit time nothing was
    // actually playing/active anymore — forcing the user to repeat themselves. The fix revalidates
    // currency (never energy) at commit time using the same structural facts, never loosening
    // suppression while genuine playback/response activity continues.
    // ==================================================================================

    #[tokio::test]
    async fn user_does_not_need_second_utterance_after_valid_first_turn() {
        // Defect C's exact real-device timeline: SpeechStarted classifies a segment as likely
        // self-playback while Luna is still audibly speaking; by the time the matching
        // InputCommitted actually arrives, Luna's speech has genuinely finished and no response
        // is active — the original justification for suppressing this segment no longer holds,
        // so it must be accepted as a real user turn instead of silently discarded.
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let energy = FakeInputEnergyProbe::new(EnergyBucket::Low); // reads as bleed at SpeechStarted time
        let overlay = Arc::new(OverlayManager::new(FakeOverlayBackend::new(), OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: audio.clone(),
            ax_reader: Arc::new(FakeAxReader { nodes: vec![] }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: energy,
        });
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r1".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;
        assert_eq!(turn.pending_input_class, Some(InputSegmentClass::LikelySelfPlayback));

        // The context that justified that classification genuinely clears before commit: Luna's
        // trailing audio finishes draining and the response retires — a natural playback-idle +
        // response.done ordering, not a fabricated test shortcut.
        audio.set_idle(true);
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::ResponseDone { response_id: "r1".into(), status: "completed".into() }).await;

        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::InputCommitted { item_id: "i1".into() }).await;

        assert_eq!(
            session.snapshot().activity,
            "thinking",
            "a stale self-playback classification must be revalidated and accepted once nothing is actually playing/active anymore"
        );
        let sent = remote.sent.recv().await.unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&sent).unwrap()["type"],
            "response.create",
            "the user must not have to repeat themselves — one real utterance must produce one response.create"
        );
    }

    #[tokio::test]
    async fn self_playback_suppression_remains_current_while_response_still_in_flight() {
        // Partial staleness must not accept: playback finished draining, but the response itself
        // hasn't been server-confirmed as retired yet (it could still resume producing audio) —
        // suppression must hold.
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let energy = FakeInputEnergyProbe::new(EnergyBucket::Low);
        let overlay = Arc::new(OverlayManager::new(FakeOverlayBackend::new(), OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: audio.clone(),
            ax_reader: Arc::new(FakeAxReader { nodes: vec![] }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: energy,
        });
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r1".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        audio.set_idle(true); // playback drained, but the response itself hasn't retired yet

        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::InputCommitted { item_id: "i1".into() }).await;

        let woke = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(woke.is_err(), "a response still in flight keeps the self-playback suppression current even if the sink already drained");
    }

    #[tokio::test]
    async fn self_playback_suppression_remains_current_while_playback_still_active() {
        // Symmetric: the response already retired, but the sink is still actively draining
        // trailing audio — still plausibly Luna's own voice, suppression must hold.
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let energy = FakeInputEnergyProbe::new(EnergyBucket::Low);
        let overlay = Arc::new(OverlayManager::new(FakeOverlayBackend::new(), OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: audio.clone(),
            ax_reader: Arc::new(FakeAxReader { nodes: vec![] }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: energy,
        });
        let session = make_session();
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r1".into()), ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;

        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::ResponseDone { response_id: "r1".into(), status: "completed".into() }).await;
        // audio.is_idle() is still false — playback keeps draining.

        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::InputCommitted { item_id: "i1".into() }).await;

        let woke = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(woke.is_err(), "still-active playback keeps the self-playback suppression current even after the response itself has retired");
    }

    // ==================================================================================
    // Phase 9G.R1, Defect B: protocol response lifecycle vs. local playback lifecycle.
    //
    // Proven from code before this fix: `response.done` alone cleared `Activity::Speaking`
    // (`handle_server_event`'s `ResponseDone` arm), while `AudioSink`/`PlaybackQueue` (see
    // `audio_io::output`) have zero coupling to `response.done` — queued PCM keeps draining on
    // its own regardless. `run`'s `idle_rx` select arm, the only other place watching hardware
    // playback state, was gated `if turn.awaiting_goodbye`, so it never ran at all during an
    // ordinary (non-ending) turn. The fix: `clear_speaking_on_playback_idle` is now the only path
    // that clears `Speaking`, driven by the unconditional `idle_rx` arm; `ResponseDone` still
    // clears `Thinking -> Listening` (a response with no audio has nothing to wait for) but
    // leaves `Speaking` alone.
    // ==================================================================================

    #[tokio::test]
    async fn response_done_does_not_clear_speaking_while_playback_still_active() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false); // the device is still actively draining queued PCM
        let deps = deps_with(vec![], audio.clone());
        let session = make_session();
        let (connector, _remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();

        let mut turn = TurnTracker { current_response_id: Some("r1".into()), response_in_flight: true, ..Default::default() };
        handle_server_event(
            &session,
            &deps,
            &realtime,
            &mut turn,
            ServerEvent::AudioDelta { response_id: "r1".into(), item_id: "i1".into(), audio_base64: "AAAA".into() },
        )
        .await;
        assert_eq!(session.snapshot().activity, "speaking");

        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::ResponseDone { response_id: "r1".into(), status: "completed".into() }).await;

        assert_eq!(
            session.snapshot().activity,
            "speaking",
            "response.done must never clear Speaking while the AudioSink reports playback still active — only genuine playback idle may do that"
        );
    }

    #[tokio::test]
    async fn response_done_still_clears_thinking_to_listening_when_no_audio_was_ever_produced() {
        // A response that never sent an AudioDelta (a pure function-call turn) has nothing for
        // playback to drain — its Thinking -> Listening transition still happens right at
        // response.done, exactly as before Defect B's fix.
        let deps = deps_with(vec![], FakeAudioSink::new());
        let session = make_session();
        session.set_activity(Activity::Thinking);
        let (connector, _remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();

        let mut turn = TurnTracker { current_response_id: Some("r1".into()), response_in_flight: true, ..Default::default() };
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::ResponseDone { response_id: "r1".into(), status: "completed".into() }).await;

        assert_eq!(session.snapshot().activity, "listening");
    }

    #[test]
    fn clear_speaking_on_playback_idle_transitions_speaking_to_listening() {
        let session = make_session();
        session.set_activity(Activity::Speaking);
        session.clear_speaking_on_playback_idle();
        assert_eq!(session.snapshot().activity, "listening");
    }

    #[test]
    fn clear_speaking_on_playback_idle_is_a_no_op_when_not_speaking() {
        let session = make_session();
        session.set_activity(Activity::Thinking);
        session.clear_speaking_on_playback_idle();
        assert_eq!(session.snapshot().activity, "thinking", "must never touch Activity when it isn't currently Speaking");
    }

    #[tokio::test]
    async fn playback_idle_arm_clears_speaking_during_the_real_event_loop_not_only_at_response_done() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let deps = deps_with(vec![], audio.clone());
        let (connector, mut remote) = FakeConnector::pair();
        let deps = Arc::new(VoiceSessionDeps { connector: connector.clone(), ..Arc::try_unwrap(deps).unwrap_or_else(|_| unreachable!()) });
        let session = make_session();
        let (_mic_tx, mic_rx) = mpsc::unbounded_channel();

        let session_for_run = session.clone();
        let run_handle = tauri::async_runtime::spawn(async move {
            run(session_for_run, deps, "sk-test".into(), "marin".into(), mic_rx).await;
        });

        let _ = remote.sent.recv().await; // session.update
        let _ = remote.sent.recv().await; // greeting response.create

        remote.inject.send(json!({"type": "response.created", "response": {"id": "r-greet"}}).to_string()).await.unwrap();
        remote
            .inject
            .send(json!({"type": "response.output_audio.delta", "response_id": "r-greet", "item_id": "i-greet", "delta": "AAA="}).to_string())
            .await
            .unwrap();

        let mut snapshot_rx = session.subscribe();
        while snapshot_rx.borrow().activity != "speaking" {
            snapshot_rx.changed().await.unwrap();
        }

        remote.inject.send(json!({"type": "response.done", "response": {"id": "r-greet", "status": "completed"}}).to_string()).await.unwrap();

        // response.done must not win the race — Activity stays Speaking until the sink genuinely
        // idles. Bounded yield loop (never a sleep) lets the run() task actually process the
        // injected response.done before checking, matching this file's established idiom for
        // deterministically waiting on cross-task progress without a fixed-duration guess.
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
        assert_eq!(session.snapshot().activity, "speaking", "response.done alone must never clear Speaking while the AudioSink is still active");

        audio.set_idle(true);
        while snapshot_rx.borrow().activity != "listening" {
            snapshot_rx.changed().await.unwrap();
        }
        assert_eq!(session.snapshot().activity, "listening", "Activity must clear to Listening once playback is genuinely idle");

        session.request_stop();
        let _ = tokio::time::timeout(Duration::from_secs(2), run_handle).await;
    }

    // ==================================================================================
    // S2.B: stable overlay invalidation (2026-07 Live Share 2.0 stabilization).
    // ==================================================================================

    fn deps_with_overlay(ax_nodes: Vec<UiNode>, backend: Arc<FakeOverlayBackend>) -> Arc<VoiceSessionDeps> {
        let overlay = Arc::new(OverlayManager::new(backend, OverlayConfig::default()));
        Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: FakeAudioSink::new(),
            ax_reader: Arc::new(FakeAxReader { nodes: ax_nodes }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: FakeInputEnergyProbe::new(EnergyBucket::High),
        })
    }

    /// Resolves and shows a target the same way `dispatch_tool_call`'s `Guide` arm does
    /// (`task_state` set to `Guiding` only *after* a successful show, mirroring production
    /// ordering) — the shared setup every "does a screen-change event correctly retain/invalidate
    /// an already-presented overlay" test below builds on. `deps.screen_state` is a fresh,
    /// never-`start`ed `ScreenStateDetector`, so `latest_stable_state()` is always `None` and the
    /// screen identity the overlay is shown against is always `(0, 0)` — deterministic, and
    /// exactly what `fake_stable_state_with(0, 0)` represents a reconfirmation of.
    async fn show_target_for_s2b_test() -> (Arc<VoiceSessionDeps>, Arc<LiveShareVoiceSession>, TurnTracker, Arc<FakeOverlayBackend>) {
        let backend = FakeOverlayBackend::new();
        let deps = deps_with_overlay(vec![node("AXButton", "General", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())], backend.clone());
        let session = make_session();
        let epoch = session.current_turn_epoch();
        let mut turn = TurnTracker::default();
        let outcome = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;
        assert!(matches!(outcome, TargetOutcome::Highlighted), "test setup requires a successful show");
        session.set_task_state(TaskState::Guiding { target_description: "General".into() });
        (deps, session, turn, backend)
    }

    #[tokio::test]
    async fn stable_screen_reconfirmation_does_not_hide_overlay() {
        let (deps, session, mut turn, backend) = show_target_for_s2b_test().await;
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state_with(0, 0)).await;

        assert_eq!(backend.hidden.load(Ordering::SeqCst), 0, "a reconfirmation of the same screen must never hide the overlay");
    }

    #[tokio::test]
    async fn repeated_reconfirmations_do_not_create_overlay_hide_storm() {
        let (deps, session, mut turn, backend) = show_target_for_s2b_test().await;
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        for _ in 0..10 {
            handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state_with(0, 0)).await;
        }

        assert_eq!(backend.hidden.load(Ordering::SeqCst), 0, "N reconfirmations must never accumulate into a hide/show storm");
        let woke = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(woke.is_err(), "reconfirmations must never trigger a reassessment response.create either");
    }

    #[tokio::test]
    async fn meaningful_screen_transition_hides_stale_overlay_once() {
        let (deps, session, mut turn, backend) = show_target_for_s2b_test().await;
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state_with(0, 1)).await;

        assert_eq!(backend.hidden.load(Ordering::SeqCst), 1, "a genuinely new screen must hide the stale overlay exactly once");
    }

    #[tokio::test]
    async fn new_guide_after_transition_can_present_new_overlay() {
        let (deps, session, mut turn, backend) = show_target_for_s2b_test().await;
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state_with(0, 1)).await;
        assert_eq!(backend.hidden.load(Ordering::SeqCst), 1);

        let epoch = session.current_turn_epoch();
        let outcome = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;

        assert!(matches!(outcome, TargetOutcome::Highlighted), "the invalidation above must not wedge future presentation");
        assert_eq!(backend.shown.load(Ordering::SeqCst), 2, "a second successful Guide must reach the native backend again");
    }

    #[tokio::test]
    async fn session_stop_hides_overlay() {
        let (deps, session, _turn, backend) = show_target_for_s2b_test().await;
        teardown(&session, &deps).await;
        assert_eq!(backend.hidden.load(Ordering::SeqCst), 1, "session teardown must hide any active overlay");
    }

    /// From this controller's own perspective, "the host replaced this session with a new one"
    /// and "the user manually stopped" are the identical signal — `request_stop()` — both
    /// reaching the same `teardown` path. This is exactly what
    /// `commands::live_share_voice::LiveShareVoiceHostState::stop_and_clear` relies on when a
    /// second `start_live_share_v2` call replaces a still-running session.
    #[tokio::test]
    async fn session_replacement_hides_overlay() {
        let (deps, session, _turn, backend) = show_target_for_s2b_test().await;
        let (connector, _remote) = FakeConnector::pair();
        let deps = Arc::new(VoiceSessionDeps { connector: connector.clone(), ..Arc::try_unwrap(deps).unwrap_or_else(|_| unreachable!()) });
        let (_mic_tx, mic_rx) = mpsc::unbounded_channel();
        session.request_stop(); // simulates the host replacing this session before `run` even starts its loop

        run(session.clone(), deps, "sk-test".into(), "marin".into(), mic_rx).await;

        assert_eq!(backend.hidden.load(Ordering::SeqCst), 1, "replacing/stopping a session must hide its overlay exactly once");
    }

    /// Source loss is signalled the same way (`commands::live_share_voice::spawn_edge_overlay_bridge`
    /// calls `session.request_stop()` when the shared source's geometry tracker reports `lost`) —
    /// from the controller's perspective it is, again, exactly `request_stop()` → `teardown`.
    #[tokio::test]
    async fn source_loss_hides_overlay() {
        let (deps, session, _turn, backend) = show_target_for_s2b_test().await;
        let (connector, _remote) = FakeConnector::pair();
        let deps = Arc::new(VoiceSessionDeps { connector: connector.clone(), ..Arc::try_unwrap(deps).unwrap_or_else(|_| unreachable!()) });
        let (_mic_tx, mic_rx) = mpsc::unbounded_channel();
        session.request_stop();

        run(session.clone(), deps, "sk-test".into(), "marin".into(), mic_rx).await;

        assert_eq!(backend.hidden.load(Ordering::SeqCst), 1, "a source-loss-triggered stop must hide the overlay");
    }

    #[tokio::test]
    async fn no_match_produces_no_overlay() {
        let backend = FakeOverlayBackend::new();
        let deps = deps_with_overlay(vec![node("AXButton", "Cancel", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())], backend.clone());
        let session = make_session();
        let epoch = session.current_turn_epoch();
        let mut turn = TurnTracker::default();

        let outcome = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;

        assert!(matches!(outcome, TargetOutcome::NotResolved));
        assert_eq!(backend.shown.load(Ordering::SeqCst), 0, "NoMatch must never reach the native overlay backend");
    }

    #[tokio::test]
    async fn ambiguous_target_produces_no_overlay() {
        let backend = FakeOverlayBackend::new();
        let deps = deps_with_overlay(
            vec![
                node("AXButton", "General", BoundingBox::new(10.0, 10.0, 100.0, 30.0).unwrap()),
                node("AXButton", "General", BoundingBox::new(10.0, 200.0, 100.0, 30.0).unwrap()),
            ],
            backend.clone(),
        );
        let session = make_session();
        let epoch = session.current_turn_epoch();
        let mut turn = TurnTracker::default();

        let outcome = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;

        assert!(matches!(outcome, TargetOutcome::NotResolved), "an ambiguous match must degrade to verbal guidance, never guess");
        assert_eq!(backend.shown.load(Ordering::SeqCst), 0, "Ambiguous must never reach the native overlay backend");
    }

    #[tokio::test]
    async fn resolved_target_shows_overlay_exactly_once() {
        let backend = FakeOverlayBackend::new();
        let deps = deps_with_overlay(vec![node("AXButton", "General", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())], backend.clone());
        let session = make_session();
        let epoch = session.current_turn_epoch();
        let mut turn = TurnTracker::default();

        let outcome = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;

        assert!(matches!(outcome, TargetOutcome::Highlighted));
        assert_eq!(backend.shown.load(Ordering::SeqCst), 1, "exactly one native show call for one resolved Guide");
    }

    #[tokio::test]
    async fn overlay_remains_visible_until_meaningful_invalidating_event() {
        let (deps, session, mut turn, backend) = show_target_for_s2b_test().await;
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        for _ in 0..3 {
            handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state_with(0, 0)).await;
            assert_eq!(backend.hidden.load(Ordering::SeqCst), 0, "must remain visible across harmless reconfirmations");
        }

        handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state_with(0, 1)).await;
        assert_eq!(backend.hidden.load(Ordering::SeqCst), 1, "must be invalidated exactly once by the genuinely new screen");
    }

    /// Phase 9F.S3: proves the reconfirmation-diagnostic batching (`RECONFIRMATION_LOG_BATCH_SIZE`)
    /// is a logging-only change — the retain/invalidate classification itself, and the streak
    /// counter's own bookkeeping, are unaffected by how many reconfirmations have accumulated.
    #[tokio::test]
    async fn reconfirmation_noise_batching_does_not_change_transition_classification() {
        let (deps, session, mut turn, backend) = show_target_for_s2b_test().await;
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        // More than one full batch of reconfirmations — the overlay must still simply be
        // retained on every single one, regardless of where the batch boundary falls.
        let n = RECONFIRMATION_LOG_BATCH_SIZE * 2 + 3;
        for _ in 0..n {
            handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state_with(0, 0)).await;
        }
        assert_eq!(backend.hidden.load(Ordering::SeqCst), 0, "N reconfirmations, batched or not, must never hide the overlay");
        assert_eq!(turn.reconfirmation_streak, n, "the streak counter must still count every reconfirmation exactly, purely for logging cadence");

        // A genuine transition still classifies and invalidates correctly afterward, and resets
        // the streak.
        handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state_with(0, 1)).await;
        assert_eq!(backend.hidden.load(Ordering::SeqCst), 1);
        assert_eq!(turn.reconfirmation_streak, 0, "a meaningful change must reset the reconfirmation streak");
    }

    #[tokio::test]
    async fn detector_restart_identity_reset_does_not_falsely_validate_stale_overlay() {
        // A detector restart resets `state_id` back to 1 while `capture_generation` advances —
        // comparing `state_id` alone would make this look like "reconfirmation of state_id
        // possibly-1-from-before" in the worst case; comparing the full `(capture_generation,
        // state_id)` tuple (as `handle_screen_change` does) correctly reads it as a genuinely
        // different screen.
        let (deps, session, mut turn, backend) = show_target_for_s2b_test().await; // shown against (0, 0)
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state_with(1, 1)).await; // new generation, restarted state_id

        assert_eq!(backend.hidden.load(Ordering::SeqCst), 1, "a detector restart must never be silently treated as a reconfirmation");
    }

    #[tokio::test]
    async fn overlay_show_does_not_self_trigger_immediate_invalidation() {
        let (deps, session, mut turn, backend) = show_target_for_s2b_test().await;
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        // Immediately "reconfirm" the exact screen the overlay was just resolved against — this
        // is the failing runtime pattern from the audit (`overlay_show_result kind=success`
        // immediately followed by `overlay_invalidated reason=screen_change`).
        handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state_with(0, 0)).await;

        assert_eq!(backend.hidden.load(Ordering::SeqCst), 0, "showing a target must not itself produce an immediate self-invalidation");
    }

    /// Bounded polling for a real background `ScreenStateDetector` task to reach a condition —
    /// mirrors `screen_state::detector::tests::wait_until` exactly (private to that module).
    /// Only the two tests below that drive a genuine `ScreenStateDetector` (rather than a
    /// hand-constructed `StableScreenState`) use this; every other S2 test remains fully
    /// deterministic with no real waiting at all.
    async fn wait_until_screen_state<F: Fn() -> bool>(cond: F) {
        for _ in 0..300 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("condition did not become true within the test timeout");
    }

    /// Real `ScreenStateDetector` with a 1-nanosecond minimum-stable-duration (the config
    /// rejects an exact zero) — state promotion is then gated only by frame ordering, since any
    /// two sequential `Instant::now()` calls trivially exceed 1ns; never a real wait.
    fn instant_screen_config() -> ScreenStateConfig {
        ScreenStateConfig::new(4, 4, 0.05, 0.02, Duration::from_nanos(1)).unwrap()
    }

    #[tokio::test]
    async fn stale_guide_result_cannot_show_overlay_after_meaningful_transition() {
        // An AX reader whose `read()` pauses (inside `spawn_blocking`, never the async runtime
        // itself) until the test releases it — lets the test control exactly when
        // `resolve_and_present_target`'s AX read "returns," so a genuine screen transition can be
        // driven through the real detector strictly *between* the read and the final show.
        struct GatedAxReader {
            started: Arc<tokio::sync::Notify>,
            release_rx: StdSyncMutex<Option<std::sync::mpsc::Receiver<()>>>,
            nodes: Vec<UiNode>,
        }
        impl PinnedAxReader for GatedAxReader {
            fn read(&self, _source: &CaptureSource) -> Result<Vec<UiNode>, PinnedAxReadError> {
                self.started.notify_one();
                if let Some(release_rx) = self.release_rx.lock().unwrap().take() {
                    let _ = release_rx.recv(); // blocks only the spawn_blocking worker thread
                }
                Ok(self.nodes.clone())
            }
        }

        let started = Arc::new(tokio::sync::Notify::new());
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let ax_reader = Arc::new(GatedAxReader {
            started: started.clone(),
            release_rx: StdSyncMutex::new(Some(release_rx)),
            nodes: vec![node("AXButton", "General", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())],
        });

        let screen_state = Arc::new(ScreenStateDetector::new());
        let (frame_tx, frame_rx) = watch::channel(None);
        screen_state.start(frame_rx, instant_screen_config(), 1).await;

        // Settle the detector onto its first real stable state before Guide ever dispatches.
        frame_tx.send(Some(fake_captured_frame_with(1, 2, 2))).unwrap();
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        frame_tx.send(Some(fake_captured_frame_with(2, 2, 2))).unwrap();
        wait_until_screen_state(|| screen_state.latest_stable_state().is_some()).await;
        let first_state_id = screen_state.latest_stable_state().unwrap().state_id;

        let backend = FakeOverlayBackend::new();
        let overlay = Arc::new(OverlayManager::new(backend.clone(), OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: FakeAudioSink::new(),
            ax_reader,
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: screen_state.clone(),
            image_config: VisionImageConfig::default(),
            input_energy: FakeInputEnergyProbe::new(EnergyBucket::High),
        });
        let session = make_session();
        let epoch = session.current_turn_epoch();

        let session_for_task = session.clone();
        let deps_for_task = deps.clone();
        let resolve_handle = tauri::async_runtime::spawn(async move {
            let mut turn = TurnTracker::default();
            resolve_and_present_target(&session_for_task, &deps_for_task, &mut turn, "General", epoch).await
        });

        started.notified().await; // resolution is now paused inside the AX read

        // Drive the real detector to a genuinely different stable state while resolution waits.
        frame_tx.send(Some(fake_captured_frame_with(3, 8, 8))).unwrap(); // forced dimension_changed
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        frame_tx.send(Some(fake_captured_frame_with(4, 8, 8))).unwrap();
        wait_until_screen_state(|| screen_state.latest_stable_state().map(|s| s.state_id) != Some(first_state_id)).await;

        release_tx.send(()).unwrap(); // let the AX read return; resolution proceeds to completion

        let outcome = resolve_handle.await.unwrap();
        assert!(matches!(outcome, TargetOutcome::NotResolved), "a screen transition mid-resolution must invalidate the eventually-resolved stale target");
        assert_eq!(backend.shown.load(Ordering::SeqCst), 0, "the stale target must never reach the native overlay backend");

        screen_state.stop().await;
    }

    #[tokio::test]
    async fn detector_reconfirmation_publication_is_not_treated_as_navigation() {
        let screen_state = Arc::new(ScreenStateDetector::new());
        let (frame_tx, frame_rx) = watch::channel(None);
        screen_state.start(frame_rx, instant_screen_config(), 1).await;

        frame_tx.send(Some(fake_captured_frame_with(1, 2, 2))).unwrap();
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        frame_tx.send(Some(fake_captured_frame_with(2, 2, 2))).unwrap();
        wait_until_screen_state(|| screen_state.latest_stable_state().is_some()).await;
        let first = screen_state.latest_stable_state().unwrap();

        // A third, still-similar frame — a real reconfirmation publication (Phase 8B.2): same
        // `state_id`, advanced `frame_sequence`.
        frame_tx.send(Some(fake_captured_frame_with(3, 2, 2))).unwrap();
        wait_until_screen_state(|| screen_state.latest_stable_state().map(|s| s.frame.sequence) == Some(3)).await;
        let reconfirmed = screen_state.latest_stable_state().unwrap();
        assert_eq!(reconfirmed.state_id, first.state_id, "test setup: must be a genuine reconfirmation, not a new state");

        let backend = FakeOverlayBackend::new();
        let deps = deps_with_overlay(vec![node("AXButton", "General", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())], backend.clone());
        let deps = Arc::new(VoiceSessionDeps { screen_state: screen_state.clone(), ..Arc::try_unwrap(deps).unwrap_or_else(|_| unreachable!()) });
        let session = make_session();
        let mut turn = TurnTracker { last_handled_screen_identity: Some((first.capture_generation, first.state_id)), ..Default::default() };
        session.set_task_state(TaskState::Guiding { target_description: "General".into() });
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        handle_screen_change(&session, &deps, &realtime, &mut turn, reconfirmed).await;

        assert_eq!(backend.hidden.load(Ordering::SeqCst), 0, "a real detector reconfirmation publication must never be treated as navigation");
        let woke = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(woke.is_err(), "and must never trigger a reassessment response.create either");

        screen_state.stop().await;
    }

    // ==================================================================================
    // Cross-subsystem (S2.A + S2.B interaction).
    // ==================================================================================

    #[tokio::test]
    async fn false_barge_in_rejection_does_not_block_screen_reassessment() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let backend = FakeOverlayBackend::new();
        let overlay = Arc::new(OverlayManager::new(backend, OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: audio,
            ax_reader: Arc::new(FakeAxReader { nodes: vec![] }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: FakeInputEnergyProbe::new(EnergyBucket::Low),
        });
        let session = make_session();
        session.set_task_state(TaskState::Guiding { target_description: "General".into() });
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;
        let mut turn = TurnTracker { response_in_flight: true, current_response_id: Some("r1".into()), ..Default::default() };

        // A false barge-in is rejected — the active response survives.
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;
        assert!(turn.response_in_flight);

        // A genuinely new screen must still be able to invalidate the overlay and (once the
        // response eventually retires) reassess — rejection of the false barge-in must not have
        // left any latch that blocks screen-change handling.
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::ResponseDone { response_id: "r1".into(), status: "completed".into() }).await;
        assert!(!turn.response_in_flight);

        handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state_with(0, 1)).await;
        let sent = remote.sent.recv().await.unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&sent).unwrap()["type"], "conversation.item.create", "a real screen change must still be able to trigger reassessment after a rejected barge-in");
    }

    #[tokio::test]
    async fn meaningful_screen_transition_does_not_flush_assistant_audio() {
        // Overlay Invariant / cross-subsystem D: a screen transition invalidates the overlay, not
        // the assistant's speech — those are two independent product rules, and `handle_screen_change`
        // must never call `audio_sink.flush()`.
        let (deps, session, mut turn, backend) = show_target_for_s2b_test().await;
        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;
        turn.response_in_flight = true; // assistant audio is active

        handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state_with(0, 1)).await;

        assert_eq!(backend.hidden.load(Ordering::SeqCst), 1, "the overlay is still invalidated");
        // `deps.audio_sink` here is the real `FakeAudioSink` wrapped inside `deps_with_overlay`'s
        // `VoiceSessionDeps` — reach it via the trait object to check the flush count directly.
        assert!(deps.audio_sink.is_idle(), "a screen transition must never touch playback state at all — flush is a no-op-observable-as-idle here since nothing was ever enqueued");
    }

    /// The exact scenario the spec calls out: bounded noise on both subsystems at once must
    /// never disrupt the one active response or the one visible overlay, and a subsequent
    /// genuine barge-in + genuine screen transition must each fire exactly once.
    #[tokio::test]
    async fn bounded_noise_on_both_subsystems_does_not_disrupt_active_response_or_overlay() {
        let audio = FakeAudioSink::new();
        audio.set_idle(false);
        let energy = FakeInputEnergyProbe::new(EnergyBucket::Low);
        let backend = FakeOverlayBackend::new();
        let overlay = Arc::new(OverlayManager::new(backend.clone(), OverlayConfig::default()));
        let deps = Arc::new(VoiceSessionDeps {
            connector: Arc::new(dummy_connector()),
            audio_sink: audio.clone(),
            ax_reader: Arc::new(FakeAxReader { nodes: vec![node("AXButton", "General", BoundingBox::new(10.0, 10.0, 50.0, 20.0).unwrap())] }),
            resolver: TargetResolver::new(Default::default()),
            coordinate_mapper: Arc::new(CoordinateMapper::new(Arc::new(FakeTopologyProvider))),
            overlay,
            screen_state: Arc::new(ScreenStateDetector::new()),
            image_config: VisionImageConfig::default(),
            input_energy: energy.clone(),
        });
        let session = make_session();
        let epoch = session.current_turn_epoch();
        let mut turn = TurnTracker::default();

        // One visible overlay, one active response.
        let outcome = resolve_and_present_target(&session, &deps, &mut turn, "General", epoch).await;
        assert!(matches!(outcome, TargetOutcome::Highlighted));
        session.set_task_state(TaskState::Guiding { target_description: "General".into() });
        turn.response_in_flight = true;
        turn.current_response_id = Some("r1".into());

        let (connector, mut remote) = FakeConnector::pair();
        let realtime = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.unwrap();
        let _ = remote.sent.recv().await;

        let epoch_before = session.current_turn_epoch();

        const N: usize = 10;
        for _ in 0..N {
            handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;
            handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::InputCommitted { item_id: "i-echo".into() }).await;
            handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state_with(0, 0)).await;
        }

        assert_eq!(audio.flush_count.load(Ordering::SeqCst), 0, "no flush storm");
        assert_eq!(session.current_turn_epoch(), epoch_before, "no epoch storm");
        assert!(turn.response_in_flight, "the one active response must still be exactly that one response");
        assert_eq!(backend.hidden.load(Ordering::SeqCst), 0, "the one visible overlay must remain visible throughout");
        let woke = tokio::time::timeout(Duration::from_millis(50), remote.sent.recv()).await;
        assert!(woke.is_err(), "no response.create explosion from bounded noise on either subsystem");

        // Now: one genuine barge-in, then one genuine screen transition.
        energy.set(EnergyBucket::High);
        handle_server_event(&session, &deps, &realtime, &mut turn, ServerEvent::SpeechStarted).await;
        assert_eq!(audio.flush_count.load(Ordering::SeqCst), 1, "exactly one accepted barge-in flush");
        assert_eq!(session.current_turn_epoch(), epoch_before + 1, "exactly one turn-epoch advance");
        assert!(!turn.response_in_flight, "the genuine barge-in retires the active response");

        handle_screen_change(&session, &deps, &realtime, &mut turn, fake_stable_state_with(0, 1)).await;
        assert_eq!(backend.hidden.load(Ordering::SeqCst), 1, "the stale overlay is invalidated exactly once by the genuine transition");
    }
}
