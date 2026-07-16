use crate::commands::chat::DEFAULT_MODEL;
use crate::commands::guidance::SpeechState;
use crate::ollama;
use crate::platform;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

const POLL_INTERVAL_MS: u64 = 1500;

/// How long `stop`/`replace` will wait for a cancelled guidance task to actually exit
/// before giving up and aborting it outright — bounds shutdown against a task stuck on a
/// slow/unresponsive Ollama call.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// What the guidance loop reads each tick — either one window picked up front, or "whatever
/// is currently focused," which follows the user across apps for a full-screen-like experience.
///
/// `Clone` (Phase 9D): `commands::live_share_session::start_live_share_session` needs its own
/// independent copy to build the `PerformGuidanceDecision` closure alongside the one already
/// consumed by `establish_production_guidance_session`.
#[derive(Clone)]
pub enum GuidanceTarget {
    Window { pid: i32, window_title: String },
    FullScreen,
}

#[derive(Serialize, Clone)]
pub struct GuidanceStepPayload {
    /// Identifies which session produced this step — lets the frontend discard events from
    /// a session it has already moved on from (see `GuidanceRegistry::replace`/`stop`, which
    /// guarantee a session's task has fully exited before a new session_id is ever reused).
    pub session_id: String,
    pub say: String,
    pub hint: String,
    pub status: String,
    /// Human-readable current target (e.g. "System Settings — Wi-Fi") — changes over time in
    /// FullScreen mode as the user switches apps, so the frontend re-labels the live session.
    pub target_label: String,
}

#[derive(Deserialize)]
struct LlmStep {
    status: String,
    say: String,
    hint: String,
}

/// Handle for controlling a running guidance session from Tauri commands.
pub struct GuidanceSession {
    pub session_id: String,
    pub stop_flag: Arc<AtomicBool>,
    pub paused: Arc<AtomicBool>,
    pub muted: Arc<AtomicBool>,
    pub last_said: Arc<Mutex<String>>,
}

fn session_cancelled(session: &GuidanceSession) -> bool {
    session.stop_flag.load(Ordering::SeqCst)
}

/// The currently-running backend guidance loop plus the handle needed to wait for (or force)
/// its exit — kept together so a session can never be "stored as active" without also being
/// something `GuidanceRegistry` can deterministically tear down later.
struct ActiveGuidance {
    session: Arc<GuidanceSession>,
    handle: tauri::async_runtime::JoinHandle<()>,
}

/// Owns the single active backend guidance session and enforces "at most one active session"
/// even under concurrent start/stop calls.
///
/// This wraps a `tokio::sync::Mutex`, not a `std::sync::Mutex`. Replacing a session requires
/// holding the lock across an `.await` (while the previous task is cancelled and joined) so
/// that two near-simultaneous `replace` calls can't both observe "nothing active" and both
/// install an untracked session. `tokio::sync::Mutex` is designed for exactly this — awaiting
/// with it held doesn't block an OS/executor thread the way holding a `std::sync::Mutex`
/// guard across an `.await` would.
pub struct GuidanceRegistry {
    inner: tokio::sync::Mutex<Option<ActiveGuidance>>,
    stop_timeout: Duration,
}

impl GuidanceRegistry {
    pub fn new() -> Self {
        Self { inner: tokio::sync::Mutex::new(None), stop_timeout: STOP_TIMEOUT }
    }

    #[cfg(test)]
    fn with_timeout(stop_timeout: Duration) -> Self {
        Self { inner: tokio::sync::Mutex::new(None), stop_timeout }
    }

    /// Stops whatever session is active (if any) and waits for its task to actually exit
    /// before returning. Safe to call repeatedly, including when nothing is active.
    pub async fn stop(&self) {
        let mut guard = self.inner.lock().await;
        if let Some(active) = guard.take() {
            stop_and_join(active, self.stop_timeout).await;
        }
    }

    /// Atomically stops any currently active session and installs a new one built by `spawn`.
    /// The whole sequence runs under one lock acquisition, so two callers racing to replace
    /// the active session can never both end up "active" — the second caller's `spawn` simply
    /// waits for the first's stop-and-join to finish before it even starts constructing its
    /// session.
    pub async fn replace<F>(&self, session_id: String, spawn: F) -> Arc<GuidanceSession>
    where
        F: FnOnce(Arc<GuidanceSession>) -> tauri::async_runtime::JoinHandle<()>,
    {
        let mut guard = self.inner.lock().await;
        if let Some(active) = guard.take() {
            stop_and_join(active, self.stop_timeout).await;
        }

        let session = Arc::new(GuidanceSession {
            session_id,
            stop_flag: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            muted: Arc::new(AtomicBool::new(false)),
            last_said: Arc::new(Mutex::new(String::new())),
        });
        let handle = spawn(session.clone());
        *guard = Some(ActiveGuidance { session: session.clone(), handle });
        session
    }

    /// The currently active session, if any — used by pause/mute/replay commands, which only
    /// need to flip a flag or read `last_said` on whatever session is live right now.
    pub async fn current(&self) -> Option<Arc<GuidanceSession>> {
        self.inner.lock().await.as_ref().map(|a| a.session.clone())
    }
}

async fn stop_and_join(active: ActiveGuidance, timeout: Duration) {
    let ActiveGuidance { session, mut handle } = active;
    let sid = session.session_id.clone();
    session.stop_flag.store(true, Ordering::SeqCst);
    eprintln!("guidance cancellation requested session_id={sid}");

    tokio::select! {
        res = &mut handle => {
            match res {
                Ok(()) => eprintln!("guidance task exited session_id={sid}"),
                Err(e) => eprintln!("guidance task join error session_id={sid} error={e}"),
            }
        }
        _ = tokio::time::sleep(timeout) => {
            handle.abort();
            eprintln!("guidance task stop timed out after {timeout:?}, aborted session_id={sid}");
        }
    }
}

fn extract_json(text: &str) -> Option<LlmStep> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    serde_json::from_str(&text[start..=end]).ok()
}

/// Given the raw LLM response text (if the request succeeded at all) and whether the session
/// was cancelled while that request was in flight, decides whether a step should be emitted.
/// Cancellation always wins, even over a well-formed response — a stopped session must not
/// surface a step or speak. Split out from `run_guidance_loop` so this gate is unit-testable
/// without a live Ollama server.
fn resolve_step(raw_response: Option<&str>, cancelled: bool) -> Option<LlmStep> {
    if cancelled {
        return None;
    }
    raw_response.and_then(extract_json)
}

fn hash_of(s: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish()
}

/// One read of the current target — returns the AX summary plus a display label for it.
///
/// `pub(crate)` (Phase 9D): `live_share::guidance_decision_engine`'s command-layer closure
/// (`commands::live_share_session::start_live_share_session`) reuses this exact read rather than
/// re-plumbing the `live_share::` observation pipeline (whose `ReasoningCycle`/`ResolvedTarget`
/// are deliberately privacy-scoped to carry no AX text at all — see that module's own docs).
pub(crate) fn read_target(target: &GuidanceTarget) -> Result<(String, String), String> {
    match target {
        GuidanceTarget::Window { pid, window_title } => platform::read_window_summary(*pid, window_title).map(|s| (window_title.clone(), s)),
        GuidanceTarget::FullScreen => platform::read_focused_window_of_frontmost_app().map(|(w, s)| {
            let label = if w.window_title.is_empty() { w.app_name } else { format!("{} — {}", w.app_name, w.window_title) };
            (label, s)
        }),
    }
}

/// Backend-driven guidance session: re-reads the target's accessibility tree, and only calls
/// the LLM when the visible UI actually changed — keeping this cheap enough to poll
/// continuously without hammering Ollama on a static screen. In FullScreen mode the target
/// itself can change between polls (the user switched apps), which also forces a fresh call.
pub async fn run_guidance_loop(app: AppHandle, ollama_client: reqwest::Client, target: GuidanceTarget, goal: String, session: Arc<GuidanceSession>) {
    let mut last_hash: Option<u64> = None;
    let mut last_label = String::new();
    let mut last_instruction = String::new();

    while !session_cancelled(&session) {
        if session.paused.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS)).await;
            continue;
        }

        let (label, summary) = match read_target(&target) {
            Ok(v) => v,
            Err(e) => {
                if !session_cancelled(&session) {
                    let _ = app.emit(
                        "guidance:step",
                        GuidanceStepPayload {
                            session_id: session.session_id.clone(),
                            say: format!("I lost track of that — {e}"),
                            hint: "Window closed".into(),
                            status: "error".into(),
                            target_label: last_label.clone(),
                        },
                    );
                }
                break;
            }
        };

        let hash = hash_of(&summary);
        let target_changed = label != last_label;
        if last_hash != Some(hash) || target_changed {
            last_hash = Some(hash);
            last_label = label.clone();

            let prompt = format!(
                "You are guiding a user through a live task on their computer screen, speaking to them directly. \
                 Goal: \"{goal}\". Last instruction you gave: \"{last_instruction}\". \
                 Here is the current visible UI, one element per line (from the macOS accessibility tree):\n{summary}\n\n\
                 Decide the single next instruction. Reply with ONLY strict JSON, no other text: \
                 {{\"status\": \"guide\" or \"task_complete\", \"say\": \"<one short spoken sentence, second person>\", \"hint\": \"<same instruction, 8 words or fewer>\"}}"
            );

            let raw = ollama::generate(&ollama_client, DEFAULT_MODEL, &prompt).await.ok();
            let cancelled = session_cancelled(&session);

            match resolve_step(raw.as_deref(), cancelled) {
                Some(step) => {
                    last_instruction = step.say.clone();
                    let done = step.status == "task_complete";
                    let _ = app.emit(
                        "guidance:step",
                        GuidanceStepPayload {
                            session_id: session.session_id.clone(),
                            say: step.say.clone(),
                            hint: step.hint,
                            status: step.status.clone(),
                            target_label: label.clone(),
                        },
                    );

                    *session.last_said.lock().unwrap() = step.say.clone();

                    if session_cancelled(&session) {
                        eprintln!("guidance session cancelled before speech, skipping session_id={}", session.session_id);
                    } else if !session.muted.load(Ordering::SeqCst) {
                        let speech_state = app.state::<SpeechState>();
                        let _ = crate::commands::guidance::speak_now(&speech_state, &step.say);
                    }

                    if done {
                        break;
                    }
                }
                None if cancelled => {
                    eprintln!("guidance session cancelled during analysis, discarding response session_id={}", session.session_id);
                    break;
                }
                None => {
                    // Malformed/unparsable LLM response — unrelated to cancellation, out of
                    // scope for this phase; matches prior behavior (skip this tick).
                }
            }
        }

        if session_cancelled(&session) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for `run_guidance_loop` that just waits for cancellation — lets the registry's
    /// start/stop/replace mechanics be tested without a live Tauri `AppHandle` or Ollama server.
    fn spawn_stub(session: Arc<GuidanceSession>) -> tauri::async_runtime::JoinHandle<()> {
        tauri::async_runtime::spawn(async move {
            while !session_cancelled(&session) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    }

    #[tokio::test]
    async fn start_stop_start_is_deterministic() {
        let registry = GuidanceRegistry::new();

        let a = registry.replace("A".into(), spawn_stub).await;
        assert_eq!(registry.current().await.unwrap().session_id, "A");
        assert!(!session_cancelled(&a));

        registry.stop().await;
        assert!(registry.current().await.is_none());
        assert!(session_cancelled(&a), "stop() must have cancelled A's task");

        let b = registry.replace("B".into(), spawn_stub).await;
        assert_eq!(registry.current().await.unwrap().session_id, "B");
        assert_ne!(a.session_id, b.session_id, "a stopped session id must never be reused");
    }

    #[tokio::test]
    async fn starting_new_session_replaces_and_joins_previous() {
        let registry = GuidanceRegistry::new();
        let a = registry.replace("A".into(), spawn_stub).await;
        assert!(!session_cancelled(&a));

        registry.replace("B".into(), spawn_stub).await;

        // replace() awaits the previous task's exit before returning, so by now A must be
        // both cancelled and actually finished — not merely "asked to stop".
        assert!(session_cancelled(&a));
        assert_eq!(registry.current().await.unwrap().session_id, "B", "only B may be active");
    }

    #[tokio::test]
    async fn concurrent_replace_calls_never_leave_two_active_sessions() {
        let registry = Arc::new(GuidanceRegistry::new());
        registry.replace("A".into(), spawn_stub).await;

        let r1 = registry.clone();
        let r2 = registry.clone();
        let (b, c) = tokio::join!(r1.replace("B".into(), spawn_stub), r2.replace("C".into(), spawn_stub),);

        // Whichever of B/C actually ended up installed, it must be the one and only active
        // session, and the other must have been fully stopped by the losing `replace` call
        // (both `replace` bodies run under the same lock, so this is guaranteed, not timing
        // dependent).
        let current = registry.current().await.unwrap();
        assert!(current.session_id == b.session_id || current.session_id == c.session_id);
        if current.session_id == b.session_id {
            assert!(session_cancelled(&c));
        } else {
            assert!(session_cancelled(&b));
        }
    }

    #[tokio::test]
    async fn stop_is_idempotent_when_nothing_is_active() {
        let registry = GuidanceRegistry::new();
        registry.stop().await;
        registry.stop().await;
        registry.stop().await;
        assert!(registry.current().await.is_none());
    }

    #[tokio::test]
    async fn stop_aborts_a_task_that_never_checks_cancellation() {
        // Simulates a task hung on something that never yields to the stop flag (e.g. a slow
        // network call) — proves stop() still returns, bounded by the timeout, via abort().
        let registry = GuidanceRegistry::with_timeout(Duration::from_millis(50));
        let hung = |_session: Arc<GuidanceSession>| tauri::async_runtime::spawn(async move { tokio::time::sleep(Duration::from_secs(3600)).await });

        registry.replace("A".into(), hung).await;
        registry.stop().await;
        assert!(registry.current().await.is_none());
    }

    #[test]
    fn resolve_step_returns_none_when_cancelled_even_with_a_valid_response() {
        let raw = r#"{"status":"guide","say":"Click Privacy & Security","hint":"Click Privacy & Security"}"#;
        assert!(resolve_step(Some(raw), true).is_none());
    }

    #[test]
    fn resolve_step_parses_a_valid_response_when_not_cancelled() {
        let raw = r#"{"status":"guide","say":"Click Privacy & Security","hint":"Click Privacy & Security"}"#;
        let step = resolve_step(Some(raw), false).expect("well-formed JSON should parse");
        assert_eq!(step.say, "Click Privacy & Security");
        assert_eq!(step.status, "guide");
    }

    #[test]
    fn resolve_step_is_none_when_the_request_itself_failed() {
        assert!(resolve_step(None, false).is_none());
    }

    #[test]
    fn session_cancelled_reflects_the_stop_flag() {
        let session = Arc::new(GuidanceSession {
            session_id: "s".into(),
            stop_flag: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            muted: Arc::new(AtomicBool::new(false)),
            last_said: Arc::new(Mutex::new(String::new())),
        });
        assert!(!session_cancelled(&session));
        session.stop_flag.store(true, Ordering::SeqCst);
        assert!(session_cancelled(&session));
    }
}
