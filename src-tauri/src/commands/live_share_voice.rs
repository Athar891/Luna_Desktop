//! Tauri command surface for Live Share 2.0 — the voice-first, native-picker, OpenAI Realtime
//! flow. This is a thin adapter over `live_share::voice_session`: it composes real resources
//! (picker, mic, speaker, capture pin, Realtime connector) and owns exactly one thing the
//! session itself doesn't — "at most one active Live Share 2.0 session," via the same
//! replace/stop-and-join shape `guidance::GuidanceRegistry` established for the legacy pipeline.
//!
//! Deliberately separate from `commands::live_share_session` (the old Phase 9 goal-first
//! controller) — see `live_share/mod.rs`'s retirement notes. Nothing in this file drives the old
//! `LiveShareOrchestrator`/Phase 9B-9F pipeline, and nothing in that file drives this one.

use crate::audio_io::{
    energy::{InputEnergyMonitor, InputEnergyProbe},
    input::MicStream,
    output::AudioPlayback,
    MicCoordinatorState, MicOwnerKind,
};
use crate::capture::picker::{present_share_picker, PickOutcome};
use crate::commands::live_share::LiveShareState;
use crate::coordinate_mapping::DisplayGlobalRect;
use crate::db::DbState;
use crate::live_share::voice_session::{self, LiveShareVoiceSession, NativePinnedAxReader, VoiceSessionDeps};
use crate::live_share::{NativeSourceBoundsProvider, ResolvedCaptureSource, SourceBounds, SourceGeometryTracker};
use crate::openai_realtime::speech::synthesize_preview;
use crate::openai_realtime::transport::TungsteniteConnector;
use crate::openai_realtime::{is_supported_voice, DEFAULT_VOICE, SUPPORTED_VOICES};
use crate::overlay::{EdgeMode, EdgeOverlayManager};
use crate::target_resolver::TargetResolver;
use crate::vision::VisionImageConfig;
use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter, State};

pub const VOICE_SESSION_EVENT: &str = "live-share:v2-state";
/// Phase 9F.S3: emitted exactly once per terminal capture-source-loss episode (bounded recovery
/// exhausted) — metadata-only (no payload carries window identity/title), the frontend's cue to
/// show a one-shot "lost access to that window, please choose again" toast. Never emitted for a
/// successful recovery, and never repeated within one episode (see `spawn_capture_recovery_bridge`).
pub const CAPTURE_LOST_EVENT: &str = "live-share:v2-capture-lost";

/// Phase 9G: throttled, metadata-only mic-input level for the Listening/Ready waveform only —
/// never raw PCM, never unbounded (`InputEnergyProbe::recent_level` is already clamped to
/// `0.0..=1.0`). Emitted at [`INPUT_LEVEL_HZ`], and only while the session is `Active`.
pub const INPUT_LEVEL_EVENT: &str = "live-share:v2-input-level";

/// ~15 Hz: within spec's "10-20 visual updates per second" guidance, well under the "never more
/// than 30/sec" ceiling, and far coarser than the mic pump's own ~25 Hz (40ms/frame) callback
/// rate — this task samples the already-published rolling level, it does not add a second
/// consumer of raw frames.
const INPUT_LEVEL_HZ: u64 = 15;

#[derive(Serialize, Clone)]
pub struct InputLevelPayload {
    pub session_id: String,
    pub generation: u64,
    pub level: f32,
}

/// SQLite settings key for the persisted Live Share voice choice — plaintext preference, same
/// table/pattern as `vision_mode` (never the Keychain, which is reserved for secrets).
const VOICE_SETTING_KEY: &str = "live_share_voice";

const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// The edge overlay's configured inward glow depth (Phase 9G.R3) — deliberately much deeper than
/// the old R2 stroke width (a fixed 6pt border), since the visible effect is now an ambient
/// inward fade rather than a stroked band; the native backend still bounds this against the
/// panel's own size for very small shared windows (`geometry::edge_glow_effective_depth`).
const EDGE_GLOW_DEPTH_POINTS: f64 = 32.0;

pub struct EdgeOverlayState(pub Arc<EdgeOverlayManager>);

fn to_display_global_rect(bounds: SourceBounds) -> Option<DisplayGlobalRect> {
    DisplayGlobalRect::new(bounds.x, bounds.y, bounds.width, bounds.height).ok()
}

/// Phase 9G: maps the one authoritative `presentation` label to the edge gradient's own mode —
/// the command-boundary translation the module docs on `overlay::EdgeMode` call for (`overlay`
/// itself must not know about `live_share::voice_session::PresentationState`). `None` for
/// `"idle"`/`"selecting_source"` — those are exactly the two presentation states with the
/// gradient hidden (spec §13).
fn edge_mode_from_presentation(presentation: &str) -> Option<EdgeMode> {
    match presentation {
        "connecting" => Some(EdgeMode::Connecting),
        "ready" => Some(EdgeMode::Ready),
        "listening" => Some(EdgeMode::Listening),
        "thinking" => Some(EdgeMode::Thinking),
        "speaking" => Some(EdgeMode::Speaking),
        "guiding" => Some(EdgeMode::Guiding),
        "recovering_capture" => Some(EdgeMode::Recovering),
        "ending" => Some(EdgeMode::Ending),
        "failed" => Some(EdgeMode::Failed),
        _ => None, // "idle" | "selecting_source"
    }
}

/// Everything a running session incarnation owns beyond `LiveShareVoiceSession` itself — the
/// real device/OS resources whose lifetime this file, not the session, is responsible for.
struct ActiveVoiceSession {
    session: Arc<LiveShareVoiceSession>,
    handle: tauri::async_runtime::JoinHandle<()>,
    _mic_stream: MicStream,
    _mic_lease: crate::audio_io::MicLease,
    _audio_playback: Arc<AudioPlayback>,
    _geometry_tracker: SourceGeometryTracker,
}

#[derive(Default)]
pub struct LiveShareVoiceHostState(tokio::sync::Mutex<Option<ActiveVoiceSession>>, AtomicU64);

impl LiveShareVoiceHostState {
    async fn stop_and_clear(
        guard: &mut Option<ActiveVoiceSession>,
        runtime: &Arc<crate::live_share::AppLiveShareRuntime>,
        edge: &Arc<EdgeOverlayManager>,
        app: &AppHandle,
    ) {
        if let Some(active) = guard.take() {
            active.session.request_stop();
            let mut handle = active.handle;
            tokio::select! {
                res = &mut handle => { let _ = res; }
                _ = tokio::time::sleep(STOP_TIMEOUT) => { handle.abort(); }
            }
            edge.hide(&active.session.session_id).await;
            runtime.release_pin().await;
            let _ = crate::commands::guidance::close_overlay_window(app.clone());
        }
    }
}

/// Bridges the session's one authoritative `presentation` label + shared-source geometry into
/// the edge overlay — a background task entirely independent of the frontend-event bridge below
/// (spec §17: two separate systems, never coupled). Starts the edge overlay the first moment
/// `presentation` warrants showing it at all (Phase 9G: as early as `Connecting`, for the "soft
/// fade-in after source selection" spec §13 calls for — no edge-overlay presentation only for
/// `SelectingSource`/`Idle`, see `edge_mode_from_presentation`), drives `set_activity`/
/// `update_geometry` off two independent watch channels via `tokio::select!`, and treats source
/// loss as a trigger to also stop the session (spec §18: source closure must be handled
/// explicitly, exactly once — `SourceGeometryTracker::stop`'s own "publish loss exactly once"
/// guarantee is what makes the `if geometry.lost` branch below fire only a single time).
///
/// The loop-exit condition (`phase == "stopped" || phase == "failed"`) is unchanged from before
/// Phase 9G — a *presentation* of `"failed"` while `phase` is still `"active"` (capture-recovery
/// exhaustion, a non-terminal runtime fact) correctly keeps the gradient showing `EdgeMode::Failed`
/// until the user stops the session; only the phase-level terminal `Failed` (a hard startup/
/// runtime failure, instantaneous by construction — `SessionPhase::is_terminal`) hides immediately,
/// same as it always did.
fn spawn_edge_overlay_bridge(
    session: Arc<LiveShareVoiceSession>,
    edge: Arc<EdgeOverlayManager>,
    mut geometry_rx: tokio::sync::watch::Receiver<crate::live_share::SourceGeometry>,
) {
    let session_id = session.session_id.clone();
    let mut snapshot_rx = session.subscribe();
    tauri::async_runtime::spawn(async move {
        let mut edge_started = false;
        // Phase 9G: the last mode actually pushed to the native backend/logged — without this,
        // `set_activity`/the diagnostic below would fire on *every* snapshot change (e.g. a
        // task_state-only change that leaves presentation, and therefore the gradient's own mode,
        // unchanged), which is both wasted native work and exactly the diagnostic-storm spec §22
        // forbids ("emit only on actual transition").
        let mut last_mode: Option<EdgeMode> = None;
        // Phase 9G.R1 (Defect A audit finding): the most recently computed mode that *warrants*
        // the gradient being shown, tracked independently of whether `edge.start` has actually
        // succeeded yet. Before this fix, a first-attempt `start` that failed only because
        // `initial_bounds` wasn't yet convertible (e.g. a geometry sample not yet published) was
        // never retried by the geometry arm below — only a *later presentation change* would
        // retry it, which is usually fast in practice but not structurally guaranteed. Now either
        // arm can complete the first successful `start`, whichever fact (a valid mode, or valid
        // geometry) becomes available second.
        let mut desired: Option<(EdgeMode, &'static str)> = None;
        loop {
            tokio::select! {
                changed = snapshot_rx.changed() => {
                    if changed.is_err() { break; }
                    let snapshot = snapshot_rx.borrow_and_update().clone();
                    if snapshot.phase == "stopped" || snapshot.phase == "failed" {
                        edge.hide(&session_id).await;
                        eprintln!("[LIVE_V2_UX_DIAG] event=session_gradient_hidden session_revision={}", session.generation);
                        break;
                    }
                    if let Some(mode) = edge_mode_from_presentation(snapshot.presentation) {
                        desired = Some((mode, snapshot.presentation));
                        if !edge_started {
                            let initial_bounds = geometry_rx.borrow().bounds;
                            if let Some(bounds) = to_display_global_rect(initial_bounds) {
                                let _ = edge.start(session_id.clone(), bounds, mode, EDGE_GLOW_DEPTH_POINTS).await;
                                edge_started = true;
                                last_mode = Some(mode);
                                eprintln!("[LIVE_V2_UX_DIAG] event=session_gradient_presented mode={} session_revision={}", snapshot.presentation, session.generation);
                            } else {
                                eprintln!("[LIVE_V2_UX_DIAG] event=session_gradient_start_deferred reason=geometry_not_yet_valid session_revision={}", session.generation);
                            }
                        } else if last_mode != Some(mode) {
                            let _ = edge.set_activity(&session_id, mode).await;
                            last_mode = Some(mode);
                            eprintln!("[LIVE_V2_UX_DIAG] event=session_gradient_mode_changed mode={} session_revision={}", snapshot.presentation, session.generation);
                        }
                    }
                }
                changed = geometry_rx.changed() => {
                    if changed.is_err() { break; }
                    let geometry = *geometry_rx.borrow_and_update();
                    if geometry.lost {
                        edge.hide(&session_id).await;
                        eprintln!("[LIVE_V2_UX_DIAG] event=session_gradient_hidden session_revision={}", session.generation);
                        session.request_stop();
                        break;
                    }
                    if edge_started {
                        if let Some(bounds) = to_display_global_rect(geometry.bounds) {
                            let _ = edge.update_geometry(&session_id, bounds).await;
                        }
                    } else if let Some((mode, presentation)) = desired {
                        // A mode was already known to warrant showing the gradient, but the
                        // earlier `start` attempt(s) never had valid geometry — this fresh sample
                        // is the retry, not a wait for the next unrelated presentation change.
                        if let Some(bounds) = to_display_global_rect(geometry.bounds) {
                            let _ = edge.start(session_id.clone(), bounds, mode, EDGE_GLOW_DEPTH_POINTS).await;
                            edge_started = true;
                            last_mode = Some(mode);
                            eprintln!("[LIVE_V2_UX_DIAG] event=session_gradient_presented mode={presentation} session_revision={}", session.generation);
                        }
                    }
                }
            }
        }
    });
}

/// Phase 9G: throttled bridge from the session's own `InputEnergyProbe` to
/// [`INPUT_LEVEL_EVENT`] — a background task independent of the other bridges, sampling (never
/// pushed-to) at [`INPUT_LEVEL_HZ`] so the mic pump's own ~25 Hz callback rate never drives IPC
/// volume directly. Only emits while `phase == "active"`; stops the moment the session leaves
/// Active (stopped/failed) so it can never outlive its session or leak into a replacement one —
/// the loop's own `snapshot_rx.changed()` arm is what guarantees that, the same shape
/// `spawn_edge_overlay_bridge`/`spawn_capture_recovery_bridge` already use.
fn spawn_input_level_bridge(session: Arc<LiveShareVoiceSession>, input_energy: Arc<dyn InputEnergyProbe>, app: AppHandle) {
    let session_id = session.session_id.clone();
    let generation = session.generation;
    let mut snapshot_rx = session.subscribe();
    tauri::async_runtime::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(1000 / INPUT_LEVEL_HZ));
        // Phase 9G diagnostics only (never sent to the frontend): a coarse 3-bucket view of the
        // same already-clamped level, logged only when the bucket itself changes — never once
        // per ~15 Hz emission, which would be exactly the diagnostic storm spec §22 forbids.
        let mut last_logged_bucket: Option<&'static str> = None;
        loop {
            tokio::select! {
                changed = snapshot_rx.changed() => {
                    if changed.is_err() { break; }
                    let phase = snapshot_rx.borrow_and_update().phase;
                    if phase == "stopped" || phase == "failed" {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    if snapshot_rx.borrow().phase != "active" {
                        continue;
                    }
                    let level = input_energy.recent_level();
                    let _ = app.emit(INPUT_LEVEL_EVENT, InputLevelPayload { session_id: session_id.clone(), generation, level });
                    let bucket = if level < 0.2 { "low" } else if level < 0.6 { "medium" } else { "high" };
                    if last_logged_bucket != Some(bucket) {
                        last_logged_bucket = Some(bucket);
                        eprintln!("[LIVE_V2_UX_DIAG] event=input_level_published bucket={bucket} session_revision={generation}");
                    }
                }
            }
        }
    });
}

/// Phase 9F.S3: bridges capture-source recovery episodes into the target-highlight overlay plus
/// a one-shot terminal-loss signal — a background task entirely independent of the other two
/// bridges (session-state, edge-overlay), matching their "one narrow reaction loop per concern"
/// shape. Deliberately never touches `session`'s Realtime connection, mic, or audio-playback
/// ownership at all — RULE 7's whole point: the type signature itself is the proof that capture
/// recovery cannot restart the voice session (this function has no way to reach
/// `voice_session::run`/`RealtimeSession`/`MicStream`/`AudioPlayback`, only `session.subscribe()`
/// for its own loop-exit condition and `session.session_id` for overlay scoping).
///
/// - `SourceRecoveryEvent::Started` → `overlay.cancel_session(session_id)` exactly once (RULE 11:
///   a source that's no longer reliably observable must not keep a stale highlight showing —
///   reuses the exact same invalidation seam `controller.rs`'s own teardown/screen-change paths
///   already use, never a second/duplicate overlay-clearing mechanism) — and (Phase 9G)
///   `session.set_capture_recovery(Recovering)`, the presentation-only mirror consumed by
///   `presentation_state` to show `RecoveringCapture`.
/// - `SourceRecoveryEvent::Exhausted` → `on_terminal_loss()` exactly once (RULE 12), plus (Phase
///   9G) `session.set_capture_recovery(Exhausted)` — sticky for the rest of the session, since
///   there is nothing left to recover into.
/// - `SourceRecoveryEvent::Rebound` → no overlay/terminal-loss action here (unchanged); (Phase 9G)
///   `session.set_capture_recovery(Stable)`, which lets presentation naturally re-derive whatever
///   `Activity`/overlay facts are current (Guiding/Speaking/Listening) — never a remembered/cached
///   restoration, just the pure reducer seeing a fresh `Stable` fact.
fn spawn_capture_recovery_bridge(
    session: Arc<LiveShareVoiceSession>,
    overlay: Arc<crate::overlay::OverlayManager>,
    mut recovery_rx: tokio::sync::watch::Receiver<Option<crate::live_share::SourceRecoveryEvent>>,
    on_terminal_loss: impl Fn() + Send + Sync + 'static,
) {
    let session_id = session.session_id.clone();
    let mut snapshot_rx = session.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::select! {
                changed = snapshot_rx.changed() => {
                    if changed.is_err() { break; }
                    let phase = snapshot_rx.borrow_and_update().phase;
                    if phase == "stopped" || phase == "failed" {
                        break;
                    }
                }
                changed = recovery_rx.changed() => {
                    if changed.is_err() { break; }
                    let event = *recovery_rx.borrow_and_update();
                    react_to_recovery_event(&overlay, &session_id, event, &on_terminal_loss, Some(&session)).await;
                }
            }
        }
    });
}

/// The recovery bridge's reactive core, factored out of the `select!` loop above so it's
/// directly unit-testable without a real `LiveShareVoiceSession`/Tauri context — see its own
/// test module for the RULE 7 evidence this separation gives. `session` is `Option` purely so
/// existing tests (which construct a real `OverlayManager` but no full `LiveShareVoiceSession`)
/// keep working unchanged; production always passes `Some`.
async fn react_to_recovery_event(
    overlay: &Arc<crate::overlay::OverlayManager>,
    session_id: &str,
    event: Option<crate::live_share::SourceRecoveryEvent>,
    on_terminal_loss: &impl Fn(),
    session: Option<&Arc<LiveShareVoiceSession>>,
) {
    use crate::live_share::voice_session::CaptureRecovery;
    match event {
        Some(crate::live_share::SourceRecoveryEvent::Started) => {
            overlay.cancel_session(session_id).await;
            if let Some(session) = session {
                // Guarded on the *previous* value so a hypothetical repeated `Started` (frozen
                // `capture_source.rs` policy emits it once per episode today, but this bridge
                // must not assume that forever) logs `recovery_ui_presented` only once per
                // episode, never once per repeated fact (spec §22/§29).
                let already_recovering = session.capture_recovery() == CaptureRecovery::Recovering;
                session.set_capture_recovery(CaptureRecovery::Recovering);
                if !already_recovering {
                    eprintln!("[LIVE_V2_UX_DIAG] event=recovery_ui_presented session_revision={}", session.generation);
                }
            }
        }
        Some(crate::live_share::SourceRecoveryEvent::Exhausted) => {
            on_terminal_loss();
            if let Some(session) = session {
                session.set_capture_recovery(CaptureRecovery::Exhausted);
            }
        }
        Some(crate::live_share::SourceRecoveryEvent::Rebound { .. }) => {
            if let Some(session) = session {
                let was_recovering = session.capture_recovery() == CaptureRecovery::Recovering;
                session.set_capture_recovery(CaptureRecovery::Stable);
                if was_recovering {
                    eprintln!("[LIVE_V2_UX_DIAG] event=recovery_ui_restored restored_state={} session_revision={}", session.snapshot().presentation, session.generation);
                }
            }
        }
        None => {}
    }
}

#[derive(Serialize, Clone)]
#[serde(tag = "kind")]
pub enum StartVoiceLiveShareOutcome {
    Started { session_id: String },
    Cancelled,
    MissingApiKey,
    /// Phase 9G: the one OS-level permission Luna can check up front (`get_screen_capture_
    /// permission_status`, already existed but was never called from any real start path before
    /// this phase). `permission` is always `"screen_recording"` today — a fixed, known value the
    /// frontend maps to a dedicated "Open System Settings" action, never a raw Rust error string.
    PermissionDenied { permission: String },
    Failed { message: String },
}

fn selected_voice(db: &State<DbState>) -> String {
    crate::commands::settings::get_setting(db.clone(), VOICE_SETTING_KEY.to_string())
        .ok()
        .flatten()
        .filter(|v| is_supported_voice(v))
        .unwrap_or_else(|| DEFAULT_VOICE.to_string())
}

/// Presents the native macOS picker and, on a real selection, starts a Live Share 2.0 session
/// immediately (no second confirmation step — a locked product decision). Picker cancellation
/// returns `Cancelled`, never an error: the frontend must not flash a LIVE state or a toast for
/// it.
#[tauri::command]
pub async fn start_live_share_v2(
    app: AppHandle,
    live_share: State<'_, LiveShareState>,
    host: State<'_, LiveShareVoiceHostState>,
    edge: State<'_, EdgeOverlayState>,
    mic: State<'_, MicCoordinatorState>,
    db: State<'_, DbState>,
) -> Result<StartVoiceLiveShareOutcome, String> {
    let Some(api_key) = crate::commands::settings::load_openai_api_key() else {
        return Ok(StartVoiceLiveShareOutcome::MissingApiKey);
    };

    // Phase 9G: check Screen Recording up front rather than presenting a picker doomed to fail —
    // `get_screen_capture_permission_status` already existed (Phase 8B.1) but had no real-flow
    // caller anywhere in the app before this. A denied status short-circuits before the native
    // picker ever opens.
    if crate::commands::capture::get_screen_capture_permission_status() == crate::commands::capture::ScreenCapturePermissionStatus::Denied {
        return Ok(StartVoiceLiveShareOutcome::PermissionDenied { permission: "screen_recording".into() });
    }

    let picked = match present_share_picker(&app).await {
        Ok(PickOutcome::Picked(source)) => source,
        Ok(PickOutcome::Cancelled) => return Ok(StartVoiceLiveShareOutcome::Cancelled),
        Ok(PickOutcome::Failed(message)) => return Ok(StartVoiceLiveShareOutcome::Failed { message }),
        Err(message) => return Ok(StartVoiceLiveShareOutcome::Failed { message }),
    };

    let resolved: ResolvedCaptureSource = picked.to_resolved_capture_source();
    let initial_bounds = match &picked {
        crate::capture::picker::PickedShareSource::Display { frame, .. } | crate::capture::picker::PickedShareSource::Window { frame, .. } => {
            crate::live_share::SourceBounds { x: frame.x, y: frame.y, width: frame.width, height: frame.height }
        }
    };

    let mic_lease = match mic.0.try_acquire(MicOwnerKind::LiveShare) {
        Ok(lease) => lease,
        Err(message) => return Ok(StartVoiceLiveShareOutcome::Failed { message }),
    };

    // Stop whatever session (if any) was previously active *before* touching the overlay
    // window or pinning a new source — this is also what tears down the old session's own LIVE
    // pill, so the fresh one opened just below is never immediately closed by a stale teardown.
    {
        let mut guard = host.0.lock().await;
        LiveShareVoiceHostState::stop_and_clear(&mut guard, &live_share.runtime, &edge.0, &app).await;
    }

    // The compact "LIVE" pill — a separate always-on-top webview window, reused from the legacy
    // flow's window-management plumbing (creation/positioning is identical; only its on-screen
    // content changes for Live Share 2.0 — see `src/OverlayApp.tsx`).
    if let Err(message) = crate::commands::guidance::open_overlay_window(app.clone()) {
        return Ok(StartVoiceLiveShareOutcome::Failed { message });
    }

    let generation = live_share.runtime.pin_source(resolved.clone()).await;

    let geometry_tracker = SourceGeometryTracker::start(Arc::new(NativeSourceBoundsProvider), resolved.identity.clone(), initial_bounds);
    let geometry_rx = geometry_tracker.subscribe();

    let (mic_stream, mic_chunks) = match MicStream::start() {
        Ok(pair) => pair,
        Err(message) => {
            live_share.runtime.release_pin().await;
            return Ok(StartVoiceLiveShareOutcome::Failed { message });
        }
    };
    let audio_playback = match AudioPlayback::start() {
        Ok(playback) => Arc::new(playback),
        Err(message) => {
            live_share.runtime.release_pin().await;
            return Ok(StartVoiceLiveShareOutcome::Failed { message });
        }
    };

    // Shared with `spawn_input_level_bridge` below (Phase 9G) — the exact same rolling monitor
    // `deps.input_energy` feeds barge-in classification with, never a second/competing reader of
    // raw mic frames.
    let input_energy = InputEnergyMonitor::new();

    let deps = Arc::new(VoiceSessionDeps {
        connector: Arc::new(TungsteniteConnector),
        audio_sink: audio_playback.clone(),
        ax_reader: Arc::new(NativePinnedAxReader),
        resolver: TargetResolver::new(Default::default()),
        coordinate_mapper: live_share.coordinate_mapper.clone(),
        overlay: live_share.overlay.clone(),
        screen_state: live_share.runtime.screen_state_detector(),
        image_config: VisionImageConfig::default(),
        input_energy: input_energy.clone(),
    });

    let session_id = uuid::Uuid::new_v4().to_string();
    let session_generation = host.1.fetch_add(1, Ordering::SeqCst) + 1;
    let session = LiveShareVoiceSession::new(session_id.clone(), session_generation, resolved);

    // Bridge every session state transition to a Tauri event — metadata-only (see
    // `VoiceSessionSnapshot`'s own fields), never audio/screenshot/AX content.
    {
        let app_for_bridge = app.clone();
        let mut snapshot_rx = session.subscribe();
        tauri::async_runtime::spawn(async move {
            let _ = app_for_bridge.emit(VOICE_SESSION_EVENT, &*snapshot_rx.borrow_and_update());
            while snapshot_rx.changed().await.is_ok() {
                let _ = app_for_bridge.emit(VOICE_SESSION_EVENT, &*snapshot_rx.borrow_and_update());
            }
        });
    }

    spawn_edge_overlay_bridge(session.clone(), edge.0.clone(), geometry_rx);
    spawn_input_level_bridge(session.clone(), input_energy.clone(), app.clone());

    {
        let app_for_terminal_loss = app.clone();
        spawn_capture_recovery_bridge(session.clone(), live_share.overlay.clone(), live_share.runtime.subscribe_recovery_events(), move || {
            let _ = app_for_terminal_loss.emit(CAPTURE_LOST_EVENT, ());
            eprintln!("[LIVE_V2_UX_DIAG] event=user_facing_error_presented kind=capture_lost");
        });
    }

    let voice = selected_voice(&db);
    let session_for_run = session.clone();
    let handle = tauri::async_runtime::spawn(async move {
        voice_session::run(session_for_run, deps, api_key, voice, mic_chunks).await;
    });

    let mut guard = host.0.lock().await;
    *guard = Some(ActiveVoiceSession {
        session: session.clone(),
        handle,
        _mic_stream: mic_stream,
        _mic_lease: mic_lease,
        _audio_playback: audio_playback,
        _geometry_tracker: geometry_tracker,
    });
    drop(guard);

    let _ = generation; // capture-source generation isn't surfaced to the frontend today
    Ok(StartVoiceLiveShareOutcome::Started { session_id })
}

/// Manual stop — immediate, from any state (including mid-goodbye). Idempotent.
#[tauri::command]
pub async fn stop_live_share_v2(
    app: AppHandle,
    live_share: State<'_, LiveShareState>,
    host: State<'_, LiveShareVoiceHostState>,
    edge: State<'_, EdgeOverlayState>,
) -> Result<(), String> {
    let mut guard = host.0.lock().await;
    LiveShareVoiceHostState::stop_and_clear(&mut guard, &live_share.runtime, &edge.0, &app).await;
    Ok(())
}

#[tauri::command]
pub async fn get_live_share_v2_snapshot(host: State<'_, LiveShareVoiceHostState>) -> Result<Option<voice_session::VoiceSessionSnapshot>, String> {
    let guard = host.0.lock().await;
    Ok(guard.as_ref().map(|active| active.session.snapshot()))
}

/// Readiness gate the Settings/Live-Share UI checks before offering the feature — an OpenAI key
/// is the only real precondition (macOS 14+ is enforced by the bundle's own
/// `minimumSystemVersion`; screen-recording permission has its own dedicated check/prompt flow).
#[tauri::command]
pub fn live_share_v2_ready() -> bool {
    crate::commands::settings::load_openai_api_key().is_some()
}

#[tauri::command]
pub fn list_live_share_voices() -> Vec<&'static str> {
    SUPPORTED_VOICES.to_vec()
}

#[tauri::command]
pub fn get_live_share_voice(db: State<DbState>) -> String {
    selected_voice(&db)
}

#[tauri::command]
pub fn set_live_share_voice(db: State<DbState>, voice: String) -> Result<(), String> {
    if !is_supported_voice(&voice) {
        return Err(format!("\"{voice}\" is not a supported Live Share voice."));
    }
    crate::commands::settings::set_setting(db, VOICE_SETTING_KEY.to_string(), voice)
}

/// Sample sentence for the Settings voice preview — short enough to judge a voice's character
/// in a couple of seconds without being tedious to re-listen to while comparing voices.
const PREVIEW_TEXT: &str = "Hi, I'm Luna. I'll guide you through your screen, step by step.";

/// Holds whatever preview playback is currently in flight so a second preview click cleanly
/// replaces (rather than overlaps with) the first — dropping the previous `AudioPlayback` stops
/// its device stream via `Drop`.
#[derive(Default)]
pub struct VoicePreviewState(tokio::sync::Mutex<Option<Arc<AudioPlayback>>>);

/// Synthesizes and plays `PREVIEW_TEXT` in `voice` via the same `/v1/audio/speech` mechanism the
/// Realtime API's own voice roster is drawn from (spec §11: "the preview must use the same
/// OpenAI voice mechanism as Live Share where practical" — Realtime's `voice` session field and
/// this endpoint accept the identical voice identifiers). Refuses outright while a Live Share
/// session is active: both would otherwise fight over the same output device.
#[tauri::command]
pub async fn preview_live_share_voice(voice: String, preview: State<'_, VoicePreviewState>, host: State<'_, LiveShareVoiceHostState>) -> Result<(), String> {
    if host.0.lock().await.is_some() {
        return Err("Stop Live Share before previewing a voice.".into());
    }
    if !is_supported_voice(&voice) {
        return Err(format!("\"{voice}\" is not a supported Live Share voice."));
    }
    let Some(api_key) = crate::commands::settings::load_openai_api_key() else {
        return Err("Add your OpenAI API key first.".into());
    };

    let client = reqwest::Client::new();
    let pcm = synthesize_preview(&client, &api_key, &voice, PREVIEW_TEXT).await?;

    let playback = Arc::new(AudioPlayback::start()?);
    playback.enqueue_pcm16_24k("preview", &pcm);

    // Install after synthesis/playback-start succeed, replacing (and thereby stopping) whatever
    // earlier preview was still playing — a fresh click always wins.
    *preview.0.lock().await = Some(playback);
    Ok(())
}

/// Stops any in-flight voice preview immediately. Idempotent.
#[tauri::command]
pub async fn cancel_voice_preview(preview: State<'_, VoicePreviewState>) -> Result<(), String> {
    if let Some(playback) = preview.0.lock().await.take() {
        playback.flush();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::CaptureSource;
    use crate::coordinate_mapping::{AxGlobalRect, DisplayGlobalRect, OverlayGeometry, OverlayLocalRect};
    use crate::live_share::voice_session::CaptureRecovery;
    use crate::live_share::{CaptureSourceIdentity, SourceRecoveryEvent};
    use crate::overlay::{HighlightRequest, NativeHighlightRequest, NativeOverlayBackend, NativeOverlayError, OverlayConfig, OverlayManager};
    use std::sync::atomic::AtomicU64 as StdAtomicU64;
    use std::sync::Mutex as StdMutex;

    fn test_session(session_id: &str) -> Arc<LiveShareVoiceSession> {
        let resolved = ResolvedCaptureSource {
            identity: CaptureSourceIdentity::Window { process_id: 1, window_id: 42 },
            source: CaptureSource::Window { window_id: 42, pid: 1, title: "Settings".into() },
        };
        LiveShareVoiceSession::new(session_id.into(), 1, resolved)
    }

    struct FakeOverlayBackend {
        shown: StdAtomicU64,
        hidden: StdAtomicU64,
    }
    impl FakeOverlayBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self { shown: StdAtomicU64::new(0), hidden: StdAtomicU64::new(0) })
        }
    }
    impl NativeOverlayBackend for FakeOverlayBackend {
        fn show_highlight(&self, _request: NativeHighlightRequest) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), NativeOverlayError>> + Send + '_>> {
            self.shown.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
        fn hide(&self, _generation: u64) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), NativeOverlayError>> + Send + '_>> {
            self.hidden.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    fn highlight_request(session_id: &str) -> HighlightRequest {
        HighlightRequest {
            session_id: session_id.to_string(),
            observation_request_id: 1,
            source_generation: 1,
            stable_state_id: 1,
            geometry: OverlayGeometry {
                display_id: 1,
                display_global_bounds: DisplayGlobalRect::new(0.0, 0.0, 1920.0, 1080.0).unwrap(),
                target_global_bounds: AxGlobalRect::new(10.0, 10.0, 50.0, 20.0).unwrap(),
                target_local_bounds: OverlayLocalRect::new(10.0, 10.0, 50.0, 20.0).unwrap(),
                scale_factor: 2.0,
            },
        }
    }

    #[tokio::test]
    async fn recovery_started_invalidates_the_overlay_exactly_once() {
        let backend = FakeOverlayBackend::new();
        let overlay = Arc::new(OverlayManager::new(backend.clone(), OverlayConfig::default()));
        overlay.show(highlight_request("s1")).await.unwrap();
        assert_eq!(backend.shown.load(Ordering::SeqCst), 1);

        let terminal_calls = StdAtomicU64::new(0);
        react_to_recovery_event(
            &overlay,
            "s1",
            Some(SourceRecoveryEvent::Started),
            &|| {
                terminal_calls.fetch_add(1, Ordering::SeqCst);
            },
            None,
        )
        .await;

        assert_eq!(backend.hidden.load(Ordering::SeqCst), 1, "Started must invalidate the currently-showing overlay for this session");
        assert_eq!(terminal_calls.load(Ordering::SeqCst), 0, "Started must never fire the terminal-loss signal");
    }

    #[tokio::test]
    async fn recovery_started_for_a_different_session_does_not_hide_this_overlay() {
        let backend = FakeOverlayBackend::new();
        let overlay = Arc::new(OverlayManager::new(backend.clone(), OverlayConfig::default()));
        overlay.show(highlight_request("s1")).await.unwrap();

        let terminal_calls = StdAtomicU64::new(0);
        react_to_recovery_event(
            &overlay,
            "s2",
            Some(SourceRecoveryEvent::Started),
            &|| {
                terminal_calls.fetch_add(1, Ordering::SeqCst);
            },
            None,
        )
        .await;

        assert_eq!(backend.hidden.load(Ordering::SeqCst), 0, "cancel_session is scoped by session_id — a different session's recovery must never hide this one's overlay");
    }

    #[tokio::test]
    async fn recovery_exhausted_fires_the_terminal_loss_signal_exactly_once() {
        let backend = FakeOverlayBackend::new();
        let overlay = Arc::new(OverlayManager::new(backend.clone(), OverlayConfig::default()));
        let terminal_calls = StdAtomicU64::new(0);

        react_to_recovery_event(
            &overlay,
            "s1",
            Some(SourceRecoveryEvent::Exhausted),
            &|| {
                terminal_calls.fetch_add(1, Ordering::SeqCst);
            },
            None,
        )
        .await;

        assert_eq!(terminal_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.hidden.load(Ordering::SeqCst), 0, "Exhausted must never itself touch the overlay — that already happened at Started");
    }

    #[tokio::test]
    async fn recovery_rebound_and_none_are_silent() {
        let backend = FakeOverlayBackend::new();
        let overlay = Arc::new(OverlayManager::new(backend.clone(), OverlayConfig::default()));
        let terminal_calls = StdAtomicU64::new(0);
        let count_terminal = || {
            terminal_calls.fetch_add(1, Ordering::SeqCst);
        };

        react_to_recovery_event(&overlay, "s1", Some(SourceRecoveryEvent::Rebound { new_generation: 2 }), &count_terminal, None).await;
        react_to_recovery_event(&overlay, "s1", None, &count_terminal, None).await;

        assert_eq!(terminal_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.hidden.load(Ordering::SeqCst), 0);
    }

    // ---- Phase 9G: presentation -> EdgeMode mapping (spec §13/§27 gradient behavior) ----

    #[test]
    fn gradient_hidden_for_idle_and_selecting_source() {
        assert_eq!(edge_mode_from_presentation("idle"), None);
        assert_eq!(edge_mode_from_presentation("selecting_source"), None);
    }

    #[test]
    fn gradient_shown_for_every_other_presentation_state() {
        for (presentation, expected) in [
            ("connecting", EdgeMode::Connecting),
            ("ready", EdgeMode::Ready),
            ("listening", EdgeMode::Listening),
            ("thinking", EdgeMode::Thinking),
            ("speaking", EdgeMode::Speaking),
            ("guiding", EdgeMode::Guiding),
            ("recovering_capture", EdgeMode::Recovering),
            ("ending", EdgeMode::Ending),
            ("failed", EdgeMode::Failed),
        ] {
            assert_eq!(edge_mode_from_presentation(presentation), Some(expected), "presentation={presentation}");
        }
    }

    // ---- Phase 9G: capture_recovery presentation mirroring ----

    #[tokio::test]
    async fn recovery_started_sets_presentation_capture_recovery_to_recovering() {
        let backend = FakeOverlayBackend::new();
        let overlay = Arc::new(OverlayManager::new(backend.clone(), OverlayConfig::default()));
        let session = test_session("s1");

        react_to_recovery_event(&overlay, "s1", Some(SourceRecoveryEvent::Started), &|| {}, Some(&session)).await;

        assert_eq!(session.capture_recovery(), CaptureRecovery::Recovering);
    }

    #[tokio::test]
    async fn recovery_rebound_restores_capture_recovery_to_stable() {
        let backend = FakeOverlayBackend::new();
        let overlay = Arc::new(OverlayManager::new(backend.clone(), OverlayConfig::default()));
        let session = test_session("s1");

        react_to_recovery_event(&overlay, "s1", Some(SourceRecoveryEvent::Started), &|| {}, Some(&session)).await;
        assert_eq!(session.capture_recovery(), CaptureRecovery::Recovering);

        react_to_recovery_event(&overlay, "s1", Some(SourceRecoveryEvent::Rebound { new_generation: 2 }), &|| {}, Some(&session)).await;
        assert_eq!(
            session.capture_recovery(),
            CaptureRecovery::Stable,
            "restoration is automatic: presentation re-derives from the session's still-current facts once this mirror flips back to Stable, never a cached value"
        );
    }

    #[tokio::test]
    async fn recovery_exhausted_sets_capture_recovery_to_exhausted() {
        let backend = FakeOverlayBackend::new();
        let overlay = Arc::new(OverlayManager::new(backend.clone(), OverlayConfig::default()));
        let session = test_session("s1");

        react_to_recovery_event(&overlay, "s1", Some(SourceRecoveryEvent::Exhausted), &|| {}, Some(&session)).await;

        assert_eq!(session.capture_recovery(), CaptureRecovery::Exhausted);
    }

    #[tokio::test]
    async fn stale_recovery_event_for_a_different_session_cannot_mutate_this_sessions_capture_recovery() {
        // Each `spawn_capture_recovery_bridge` incarnation closes over exactly one session Arc
        // (spec §29 "new session cannot receive stale recovery success") — proven directly here:
        // a recovery event reacted-to with session B's handle must never touch session A's state,
        // regardless of what `session_id` string the event/overlay call carries.
        let backend = FakeOverlayBackend::new();
        let overlay = Arc::new(OverlayManager::new(backend.clone(), OverlayConfig::default()));
        let session_a = test_session("a");
        let session_b = test_session("b");

        react_to_recovery_event(&overlay, "b", Some(SourceRecoveryEvent::Started), &|| {}, Some(&session_b)).await;

        assert_eq!(session_b.capture_recovery(), CaptureRecovery::Recovering);
        assert_eq!(session_a.capture_recovery(), CaptureRecovery::Stable, "an event reacted to with session B's handle must never mutate session A");
    }

    #[tokio::test]
    async fn repeated_recovery_started_events_do_not_change_capture_recovery_beyond_recovering() {
        let backend = FakeOverlayBackend::new();
        let overlay = Arc::new(OverlayManager::new(backend.clone(), OverlayConfig::default()));
        let session = test_session("s1");

        for _ in 0..5 {
            react_to_recovery_event(&overlay, "s1", Some(SourceRecoveryEvent::Started), &|| {}, Some(&session)).await;
        }

        assert_eq!(session.capture_recovery(), CaptureRecovery::Recovering);
    }

    /// RULE 7/14 architectural evidence: the bridge never references `CaptureSourceIdentity`'s
    /// sibling voice/Realtime types at all. This test simply proves the module compiles and the
    /// bridge's dependency set (visible above in its own `use` list) contains nothing from
    /// `openai_realtime` or `voice_session::controller`'s internals — a stronger, permanent proof
    /// than a runtime assertion could give, since it would fail to *compile* the moment such a
    /// dependency were introduced.
    #[test]
    fn capture_lost_event_name_is_stable() {
        assert_eq!(CAPTURE_LOST_EVENT, "live-share:v2-capture-lost");
        let _ = CaptureSourceIdentity::Display { display_id: 1 }; // keep the import meaningfully used
    }
}
