use crate::commands::chat::OllamaClientState;
use crate::commands::live_share::LiveShareState;
use crate::guidance::{run_guidance_loop, GuidanceRegistry, GuidanceTarget};
use crate::live_share::AppLiveShareRuntime;
use crate::platform::{self, GuidableWindow};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindowBuilder};

pub struct SpeechState(pub Mutex<Option<std::process::Child>>);

/// Owns the single active backend guidance session. See `GuidanceRegistry` for the
/// stop/replace invariants this enforces.
///
/// `Arc`-wrapped (not a bare `GuidanceRegistry`) so `commands::live_share`'s
/// `LiveShareOrchestrator` can be constructed against this *exact* registry instance — Phase 6
/// deliberately treats `GuidanceRegistry` as the single source of session truth, so Phase 7 must
/// never construct a second one. See `lib.rs`'s `setup` for where the same `Arc` is handed to
/// both `GuidanceState` and the Live Share runtime composition.
pub struct GuidanceState(pub Arc<GuidanceRegistry>);

impl GuidanceState {
    pub fn new() -> Self {
        Self(Arc::new(GuidanceRegistry::new()))
    }
}

fn stop_speaking_internal(state: &SpeechState) -> Result<(), String> {
    let mut guard = state.0.lock().map_err(|e| e.to_string())?;
    if let Some(mut child) = guard.take() {
        let _ = child.kill();
    }
    Ok(())
}

/// Callable directly from the guidance loop (not just as a Tauri command).
pub fn speak_now(state: &SpeechState, text: &str) -> Result<(), String> {
    stop_speaking_internal(state)?;
    if text.trim().is_empty() {
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    let child = std::process::Command::new("say").arg(text).spawn().map_err(|e| e.to_string())?;

    #[cfg(target_os = "windows")]
    let child = {
        let escaped = text.replace('\'', "");
        std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!("Add-Type -AssemblyName System.Speech; (New-Object System.Speech.Synthesis.SpeechSynthesizer).Speak('{escaped}')"),
            ])
            .spawn()
            .map_err(|e| e.to_string())?
    };

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let child = std::process::Command::new("espeak").arg(text).spawn().map_err(|e| e.to_string())?;

    *state.0.lock().map_err(|e| e.to_string())? = Some(child);
    Ok(())
}

pub fn stop_speaking_now(state: &SpeechState) -> Result<(), String> {
    stop_speaking_internal(state)
}

#[tauri::command]
pub fn speak(state: State<SpeechState>, text: String) -> Result<(), String> {
    speak_now(&state, &text)
}

/// Speaks and blocks until the OS voice actually finishes — unlike `speak` (fire-and-forget,
/// needed so the guidance loop and mute/stop controls stay responsive), this gives callers an
/// accurate "Luna is done talking" signal instead of guessing a delay from text length, which
/// was cutting off the start of what the user said next (the mic wasn't recording yet).
#[tauri::command]
pub async fn speak_and_wait(text: String) -> Result<(), String> {
    if text.trim().is_empty() {
        return Ok(());
    }

    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "macos")]
        let status = std::process::Command::new("say").arg(&text).status();

        #[cfg(target_os = "windows")]
        let status = {
            let escaped = text.replace('\'', "");
            std::process::Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-Command",
                    &format!("Add-Type -AssemblyName System.Speech; (New-Object System.Speech.Synthesis.SpeechSynthesizer).Speak('{escaped}')"),
                ])
                .status()
        };

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let status = std::process::Command::new("espeak").arg(&text).status();

        status.map(|_| ()).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn stop_speaking(state: State<SpeechState>) -> Result<(), String> {
    stop_speaking_now(&state)
}

#[tauri::command]
pub fn ax_trusted() -> bool {
    platform::ax_trusted()
}

#[tauri::command]
pub fn request_ax_trust() -> bool {
    platform::request_ax_trust()
}

#[tauri::command]
pub fn list_guidable_windows() -> Result<Vec<GuidableWindow>, String> {
    platform::list_guidable_windows()
}

/// The one production seam that establishes "a backend guidance session is now running": installs
/// the real voice/LLM loop (`run_guidance_loop`) as the session's `GuidanceRegistry` task, then
/// starts the Live Share cheap observation chain (Phase 7: frontmost-app tracking →
/// capture-source resolution → capture → screen-state) — idempotent, so this is safe to call even
/// though `GuidanceRegistry::replace` may itself be replacing an already-running session. This
/// never touches vision, AX-for-targets, or resolution; those remain reachable only through
/// `commands::live_share::request_visual_guidance`.
///
/// Shared by `start_guidance` (below) and `commands::live_share_session::start_live_share_session`
/// (Phase 9A.5) — both must establish the *exact same* production session (same `GuidanceRegistry`
/// call, same real voice loop, same runtime start), never two independent, divergent startup
/// paths for what the frontend treats as one user action. `session_id` is generated by the
/// frontend (it owns session identity across every layer — see `guidanceStore.ts`) and threaded
/// through every `guidance:step` event so a caller that has already moved on to a different
/// session can recognize and ignore stale events from this one. `GuidanceRegistry::replace`
/// guarantees any previously active backend session is fully stopped and joined before this one
/// starts, so at most one backend guidance loop is ever running, even under concurrent callers.
pub(crate) async fn establish_production_guidance_session(
    app: AppHandle,
    ollama_client: reqwest::Client,
    guidance_registry: Arc<GuidanceRegistry>,
    runtime: Arc<AppLiveShareRuntime>,
    target: GuidanceTarget,
    goal: String,
    session_id: String,
) {
    let log_sid = session_id.clone();
    guidance_registry
        .replace(session_id, move |session| tauri::async_runtime::spawn(run_guidance_loop(app, ollama_client, target, goal, session)))
        .await;
    runtime.start().await;
    eprintln!("guidance session started session_id={log_sid}");
}

/// Phase 9E: the Live Share production establishment path. Installs `GuidanceRegistry`'s session-
/// identity/pause/mute/stop-flag bookkeeping (shared infrastructure with `start_guidance`, below)
/// WITHOUT the old poll-based `run_guidance_loop`'s own automatic decision-making + speech — the
/// `live_share::` 9B-9E pipeline is now the sole automatic guidance brain for Live Share sessions,
/// and running `run_guidance_loop` alongside it would produce two independent, uncoordinated
/// voices/instructions for the same session. Structurally identical to the test suite's own proven
/// `test_stub_ready` stub (`commands::live_share_session::tests`), promoted to production.
///
/// `start_guidance` (the older, non-Live-Share "Guide me" command, below) is completely unaffected
/// — it keeps calling `establish_production_guidance_session` with the real `run_guidance_loop`
/// exactly as before.
pub(crate) async fn establish_live_share_guidance_identity(guidance_registry: Arc<GuidanceRegistry>, runtime: Arc<AppLiveShareRuntime>, session_id: String) {
    let log_sid = session_id.clone();
    guidance_registry
        .replace(session_id, |session| {
            tauri::async_runtime::spawn(async move {
                while !session.stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            })
        })
        .await;
    runtime.start().await;
    eprintln!("live_share_guidance identity-only session started session_id={log_sid}");
}

/// `pid`/`window_title` both present -> guide that one window; both absent -> "full screen"
/// mode, which follows whatever window is currently focused as the user switches apps.
#[tauri::command]
pub async fn start_guidance(
    app: AppHandle,
    ollama_client: State<'_, OllamaClientState>,
    guidance_state: State<'_, GuidanceState>,
    live_share_state: State<'_, LiveShareState>,
    session_id: String,
    pid: Option<i32>,
    window_title: Option<String>,
    goal: String,
) -> Result<(), String> {
    let target = match (pid, window_title) {
        (Some(pid), Some(window_title)) => GuidanceTarget::Window { pid, window_title },
        _ => GuidanceTarget::FullScreen,
    };
    establish_production_guidance_session(app, ollama_client.0.clone(), guidance_state.0.clone(), live_share_state.runtime.clone(), target, goal, session_id).await;
    Ok(())
}

/// Stops the active backend session (if any) and does not return until its task has actually
/// exited (or been aborted after `GuidanceRegistry`'s bounded timeout) — callers can rely on
/// "no more guidance:step/speech from the old session" the moment this resolves. Safe to call
/// when nothing is active.
///
/// Also tears down Live Share (Phase 7): the session ID is captured from the registry *before*
/// `GuidanceRegistry::stop` removes it (that removal is exactly what makes a session "not
/// current" — see `guidance::GuidanceRegistry`'s docs), so `LiveShareOrchestrator::cancel_session`
/// can still target the right session's in-flight visual observation, without `guidance` ever
/// needing to depend on `live_share` (see the Phase 7 report §30). Phase 8B: `OverlayManager::
/// cancel_session` is called the same way, for the same reason — a highlight belonging to the
/// session being stopped must not remain visible after guidance has ended.
#[tauri::command]
pub async fn stop_guidance(
    guidance_state: State<'_, GuidanceState>,
    speech_state: State<'_, SpeechState>,
    live_share_state: State<'_, LiveShareState>,
) -> Result<(), String> {
    let session_id = guidance_state.0.current().await.map(|s| s.session_id.clone());
    if let Some(session_id) = &session_id {
        // Phase 8C.6: cancel on every already-resolved orchestrator (Local and/or Enhanced) —
        // whichever provider was actually in use when this session's observation started, if
        // any, is cancelled; `cancel_session` is already a safe no-op on an orchestrator with
        // nothing active for this session.
        for orchestrator in live_share_state.runtime.peek_visual_guidance() {
            orchestrator.cancel_session(session_id).await;
        }
        live_share_state.overlay.cancel_session(session_id).await;
    }
    live_share_state.runtime.stop().await;
    guidance_state.0.stop().await;
    stop_speaking_now(&speech_state)
}

// ---- TEMPORARY Phase 8B manual verification scaffolding ----
// Registers a guidance session and starts the Live Share observation chain WITHOUT the real
// speech/LLM goal loop, so `request_visual_guidance` can be exercised directly against the real
// production pipeline (real capture, real Ollama moondream vision, real AX, real overlay) from a
// throwaway debug panel. To be removed once on-device verification is complete.
#[tauri::command]
pub async fn debug_start_overlay_session(guidance_state: State<'_, GuidanceState>, live_share_state: State<'_, LiveShareState>, session_id: String) -> Result<(), String> {
    guidance_state
        .0
        .replace(session_id, |session| {
            tauri::async_runtime::spawn(async move {
                while !session.stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            })
        })
        .await;
    live_share_state.runtime.start().await;
    Ok(())
}

#[tauri::command]
pub async fn debug_stop_overlay_session(guidance_state: State<'_, GuidanceState>, live_share_state: State<'_, LiveShareState>) -> Result<(), String> {
    live_share_state.runtime.stop().await;
    guidance_state.0.stop().await;
    Ok(())
}
// ---- end temporary scaffolding ----

#[tauri::command]
pub async fn set_guidance_paused(guidance_state: State<'_, GuidanceState>, speech_state: State<'_, SpeechState>, paused: bool) -> Result<(), String> {
    if let Some(session) = guidance_state.0.current().await {
        session.paused.store(paused, std::sync::atomic::Ordering::SeqCst);
    }
    if paused {
        stop_speaking_now(&speech_state)?;
    }
    Ok(())
}

#[tauri::command]
pub async fn set_guidance_muted(guidance_state: State<'_, GuidanceState>, speech_state: State<'_, SpeechState>, muted: bool) -> Result<(), String> {
    if let Some(session) = guidance_state.0.current().await {
        session.muted.store(muted, std::sync::atomic::Ordering::SeqCst);
    }
    if muted {
        stop_speaking_now(&speech_state)?;
    }
    Ok(())
}

#[tauri::command]
pub async fn replay_guidance(guidance_state: State<'_, GuidanceState>, speech_state: State<'_, SpeechState>) -> Result<(), String> {
    let text = match guidance_state.0.current().await {
        Some(session) => session.last_said.lock().unwrap().clone(),
        None => String::new(),
    };
    speak_now(&speech_state, &text)
}

const OVERLAY_LABEL: &str = "share-overlay";
const OVERLAY_WIDTH: f64 = 580.0;
const OVERLAY_HEIGHT: f64 = 70.0;

#[tauri::command]
pub fn open_overlay_window(app: AppHandle) -> Result<(), String> {
    if app.get_webview_window(OVERLAY_LABEL).is_some() {
        return Ok(());
    }

    let monitor = app.primary_monitor().map_err(|e| e.to_string())?.ok_or("No monitor detected.")?;
    let scale = monitor.scale_factor();
    let size = monitor.size();
    let (screen_w, screen_h) = (size.width as f64 / scale, size.height as f64 / scale);
    let x = (screen_w - OVERLAY_WIDTH) / 2.0;
    let y = screen_h - OVERLAY_HEIGHT - 40.0;

    WebviewWindowBuilder::new(&app, OVERLAY_LABEL, WebviewUrl::App("index.html#/overlay".into()))
        .title("Luna Overlay")
        .inner_size(OVERLAY_WIDTH, OVERLAY_HEIGHT)
        .position(x, y)
        .transparent(true)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .shadow(false)
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn close_overlay_window(app: AppHandle) -> Result<(), String> {
    if let Some(w) = app.get_webview_window(OVERLAY_LABEL) {
        let _ = w.close();
    }
    Ok(())
}
