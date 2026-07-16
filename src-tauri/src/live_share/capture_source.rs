//! Turns frontmost-application activity (`frontmost_app::FrontmostAppTracker`) into a concrete,
//! deduplicated, self-excluding `capture::CaptureSource` for the always-on, cheap capture →
//! screen-state chain — and nothing else. This module never runs vision, never reads an AX tree
//! for *target resolution*, and never calls `TargetResolver`; the one AX read it does perform
//! (see `NativeCaptureSourceResolver`) is solely to disambiguate *which window* of an already-
//! frontmost app to capture, an inherently cheap, once-per-activation operation, not a per-frame
//! or per-observation one.
use crate::capture::{self, CapturableWindow, CaptureConfig, CaptureLossReason, CaptureManager, CaptureRunState, CaptureSource};
use crate::platform;
use crate::screen_state::{ScreenStateConfig, ScreenStateDetector};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{watch, Mutex as AsyncMutex, Notify};

use super::frontmost_app::{FrontmostAppTracker, FrontmostApplication};

const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Phase 9F.S3: how many bounded re-enumeration attempts a lost-but-recoverable pinned source
/// gets before recovery gives up. Three attempts at `SOURCE_RECOVERY_BACKOFF` each means a
/// genuinely transient enumeration miss (the window briefly absent from one `xcap` snapshot,
/// which is the exact class of failure `CaptureError::SourceNotFound`/`SourceUnavailable`
/// documents as possible — see `capture::macos`'s module docs) gets roughly 1.5s of real wall
/// time to resolve itself before Live Share concludes the source is genuinely gone.
const MAX_SOURCE_RECOVERY_ATTEMPTS: u32 = 3;

/// The delay between recovery attempts — deliberately the same cadence as
/// `CaptureConfig::DEFAULT_INTERVAL` (the capture loop's own steady-state tick), not an
/// arbitrarily chosen duration: a re-enumeration sooner than one capture tick apart couldn't
/// possibly observe anything the capture loop itself wouldn't have already seen.
const SOURCE_RECOVERY_BACKOFF: Duration = CaptureConfig::DEFAULT_INTERVAL;

/// Phase 9F.S3: whether a capture-loop self-termination is worth attempting bounded recovery
/// for, given only the typed reason the loop reported (never a string match — see
/// `CaptureLossReason`'s own docs on why it exists). `SourceNotFound`/`SourceUnavailable` are
/// exactly the two reasons `capture::run_capture_loop` already treats as loop-ending (a stale
/// window/display enumeration, or a momentarily-unavailable one, e.g. minimized) — both are
/// plausibly transient. `PermissionDenied` (Screen Recording revoked) and `Other` (a malformed
/// frame, an unsupported source kind, a hard native backend failure) never resolve themselves by
/// re-enumerating a window list, so recovery must never be attempted for them.
fn is_recoverable_capture_loss(reason: CaptureLossReason) -> bool {
    matches!(reason, CaptureLossReason::SourceNotFound | CaptureLossReason::SourceUnavailable)
}

/// Phase 9F.S3: which local evidence a recovered window match was found with — logged as a
/// bounded, metadata-only label (never the actual title), and also lets tests assert *which*
/// tier of the matching priority fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryMatchKind {
    /// Same owning PID *and* an exact normalized-title match — the strongest possible evidence.
    PidAndTitle,
    /// Same owning PID, and exactly one capturable window remains for that PID — unambiguous
    /// even without a title match (e.g. the app renamed its window's title bar text).
    PidOnly,
}

impl RecoveryMatchKind {
    fn label(self) -> &'static str {
        match self {
            RecoveryMatchKind::PidAndTitle => "pid_title",
            RecoveryMatchKind::PidOnly => "pid_only",
        }
    }
}

/// Phase 9F.S3: deterministic logical-window matching — reuses exactly the fields
/// `capture::CapturableWindow`'s real native enumeration already provides (`window_id`, `pid`,
/// `title`), never a new identity struct invented for this (RULE 4: "reuse or extend existing
/// models"). Priority, strongest evidence first, matching `CaptureSourceIdentity`'s own
/// documented stance that title alone is never sufficient (window titles can collide across
/// windows of the same or different apps — see that type's docs):
///
/// 1. Same owning PID *and* an exact title match.
/// 2. Same owning PID, if it is the *only* capturable window left for that PID (no title
///    collision risk — nothing else to confuse it with).
///
/// Anything else — a PID match against multiple ambiguous same-app windows with no title match,
/// or no PID match at all — returns `None`. This deliberately never falls back to matching by
/// title alone (a different application can share the exact same window title), and never
/// guesses (no fuzzy/LLM matching) — an ambiguous or absent match is recovery's signal to try
/// again next attempt, not to pick a plausible-looking window.
fn match_logical_window<'a>(lost_pid: u32, lost_title: &str, candidates: &'a [CapturableWindow]) -> Option<(&'a CapturableWindow, RecoveryMatchKind)> {
    let for_pid: Vec<&CapturableWindow> = candidates.iter().filter(|w| w.pid == lost_pid).collect();
    if let Some(exact) = for_pid.iter().find(|w| w.title == lost_title) {
        return Some((exact, RecoveryMatchKind::PidAndTitle));
    }
    if for_pid.len() == 1 {
        return Some((for_pid[0], RecoveryMatchKind::PidOnly));
    }
    None
}

/// Phase 9F.S3: the lifecycle of one bounded recovery episode, published on
/// [`CaptureSourceCoordinator::subscribe_recovery_events`] so an adapter-layer owner (the Live
/// Share 2.0 voice-session host) can react without polling: invalidate a stale target overlay
/// once at `Started`, and surface exactly one terminal-loss signal to the user at `Exhausted`.
/// Never carries window titles or any other content — `new_generation`/counts only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceRecoveryEvent {
    /// A recoverable loss was detected and bounded recovery is beginning.
    Started,
    /// Recovery matched an equivalent source and rebound capture/screen-state to it.
    Rebound { new_generation: u64 },
    /// Every attempt was exhausted (or the loss was classified terminal outright) with no
    /// successful rebind — Live Share has no visual source anymore.
    Exhausted,
}

/// The strongest native identity `CaptureSource` supports, used for comparison — never `title`
/// alone (see the Phase 7 report §18/§69 for why: window titles can collide across windows of
/// the same or different apps).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureSourceIdentity {
    Display { display_id: u32 },
    Window { process_id: u32, window_id: u32 },
}

#[derive(Debug, Clone)]
pub struct ResolvedCaptureSource {
    pub identity: CaptureSourceIdentity,
    pub source: CaptureSource,
}

#[derive(Debug, thiserror::Error)]
pub enum CaptureSourceResolutionError {
    #[error("failed to enumerate capturable windows: {0}")]
    EnumerationFailed(String),
}

/// Resolves a frontmost application identity into a concrete capture source — `Ok(None)` means
/// "this application has no capturable window right now" (a real, expected outcome — a
/// background/headless app, or one whose windows have all closed — never an error).
pub trait CaptureSourceResolver: Send + Sync {
    fn resolve(&self, app: &FrontmostApplication) -> Result<Option<ResolvedCaptureSource>, CaptureSourceResolutionError>;
}

/// Phase 9F.S3: enumerates every currently capturable window, for recovery's logical-window
/// matching. A separate trait from `CaptureSourceResolver` (which resolves *one application's*
/// window) rather than a new method on it — recovery needs the *whole* candidate list to match
/// against, not a per-app resolution. Injected for the same reason `CaptureSourceResolver` is:
/// `capture::list_capturable_windows` calls live native macOS APIs directly and requires Screen
/// Recording permission, neither of which a unit test can rely on.
pub trait CaptureWindowLister: Send + Sync {
    fn list_windows(&self) -> Result<Vec<CapturableWindow>, CaptureSourceResolutionError>;
}

/// The real production implementation — a thin wrapper over `capture::list_capturable_windows`.
pub struct NativeCaptureWindowLister;

impl CaptureWindowLister for NativeCaptureWindowLister {
    fn list_windows(&self) -> Result<Vec<CapturableWindow>, CaptureSourceResolutionError> {
        capture::list_capturable_windows().map_err(|e| CaptureSourceResolutionError::EnumerationFailed(e.to_string()))
    }
}

#[cfg(target_os = "macos")]
pub use macos::NativeCaptureSourceResolver;
#[cfg(not(target_os = "macos"))]
pub use unsupported::NativeCaptureSourceResolver;

#[cfg(target_os = "macos")]
mod macos {
    use super::*;

    /// Window-identity resolution, preferring the strongest available evidence (Phase 7 report
    /// §12): (1) cross-reference the AX-reported *focused* window title for the frontmost app
    /// (valid here specifically because `app` has just become the system's frontmost
    /// application, so `platform::read_focused_window_tree_of_frontmost_app` genuinely describes
    /// it) against the native capturable-window list, keyed on the real `window_id` that match
    /// produces; (2) if AX is untrusted or the title doesn't match any capturable window, fall
    /// back to the first capturable window belonging to this PID. Tier (2) is a documented
    /// heuristic limitation, not a robust identity — see the Phase 7 report §69.
    pub struct NativeCaptureSourceResolver;

    impl NativeCaptureSourceResolver {
        pub fn new() -> Self {
            Self
        }
    }

    impl Default for NativeCaptureSourceResolver {
        fn default() -> Self {
            Self::new()
        }
    }

    impl CaptureSourceResolver for NativeCaptureSourceResolver {
        fn resolve(&self, app: &FrontmostApplication) -> Result<Option<ResolvedCaptureSource>, CaptureSourceResolutionError> {
            let windows = capture::list_capturable_windows().map_err(|e| CaptureSourceResolutionError::EnumerationFailed(e.to_string()))?;
            let pid = app.process_id as u32;
            let for_pid: Vec<_> = windows.into_iter().filter(|w| w.pid == pid).collect();
            let Some(chosen) = (if let Ok((focused, _nodes)) = platform::read_focused_window_tree_of_frontmost_app() {
                if focused.pid == app.process_id {
                    for_pid.iter().find(|w| w.title == focused.window_title).cloned()
                } else {
                    None
                }
            } else {
                None
            })
            .or_else(|| for_pid.into_iter().next()) else {
                return Ok(None);
            };

            Ok(Some(ResolvedCaptureSource {
                identity: CaptureSourceIdentity::Window { process_id: chosen.pid, window_id: chosen.window_id },
                source: CaptureSource::Window { window_id: chosen.window_id, pid: chosen.pid, title: chosen.title },
            }))
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod unsupported {
    use super::*;

    pub struct NativeCaptureSourceResolver;

    impl NativeCaptureSourceResolver {
        pub fn new() -> Self {
            Self
        }
    }

    impl Default for NativeCaptureSourceResolver {
        fn default() -> Self {
            Self::new()
        }
    }

    impl CaptureSourceResolver for NativeCaptureSourceResolver {
        fn resolve(&self, _app: &FrontmostApplication) -> Result<Option<ResolvedCaptureSource>, CaptureSourceResolutionError> {
            Ok(None)
        }
    }
}

struct ReactionTask {
    stop_notify: Arc<Notify>,
    handle: tauri::async_runtime::JoinHandle<()>,
}

/// Where a source change came from, checked against the pin inside the switch transaction:
/// `Frontmost` changes are vetoed while pinned; `Pin` changes (pin/release, and full coordinator
/// stop) always proceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceChangeOrigin {
    Frontmost,
    Pin,
}

/// Whether the coordinator currently has a real capture source to observe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceTrackingStatus {
    WaitingForSource,
    Observing,
}

/// Owns: frontmost-app reaction, self-exclusion, source resolution, deduplication, the
/// capture-source generation counter, and the actual `CaptureManager`/`ScreenStateDetector`
/// switch transaction. Does **not** own vision, AX-for-targets, or resolution — those remain
/// exclusively reachable through `LiveShareOrchestrator::observe` (see the module docs).
///
/// `generation` exists solely to protect against `screen_state::StableScreenState::state_id`
/// colliding across a capture-source restart (`ScreenStateDetector::start` always constructs a
/// fresh `ScreenStateTracker`, whose `state_id` sequence restarts at 1 — confirmed by direct
/// inspection of `screen_state::detector::run_detector_loop`, not assumed). It increments **only**
/// on a real source identity change or a real invalidation from an existing source — never on a
/// duplicate activation, a Luna self-activation, or a resolution that fails to find a source when
/// none was active already. See the Phase 7 report §17/§21-23.
pub struct CaptureSourceCoordinator {
    luna_pid: i32,
    tracker: Arc<dyn FrontmostAppTracker>,
    resolver: Arc<dyn CaptureSourceResolver>,
    /// Phase 9F.S3: recovery's own re-enumeration seam — see `CaptureWindowLister`'s docs.
    window_lister: Arc<dyn CaptureWindowLister>,
    capture: Arc<CaptureManager>,
    screen_state: Arc<ScreenStateDetector>,
    capture_config: CaptureConfig,
    screen_state_config: ScreenStateConfig,
    generation: AtomicU64,
    /// Live Share 2.0 pinned-source mode: while `true`, frontmost-application activity is
    /// ignored entirely — the capture source is exactly what the user picked in the native
    /// picker and **never** silently switches to another app/window (a locked product rule).
    /// Checked lock-free before reacting to tracker events *and* re-checked under `switch_lock`
    /// inside the switch transaction itself, so a frontmost resolution already in flight when
    /// the pin lands can never override the pinned source.
    pinned: std::sync::atomic::AtomicBool,
    /// Never held across an `.await` on its own — only briefly read/written. The switch
    /// transaction itself (which does `.await` on `capture`/`screen_state` start/stop) is
    /// serialized by `switch_lock` instead, exactly separating "cheap identity state" from
    /// "the async transaction that changes it," matching every other subsystem in this codebase.
    current_identity: StdMutex<Option<CaptureSourceIdentity>>,
    switch_lock: AsyncMutex<()>,
    reaction_task: AsyncMutex<Option<ReactionTask>>,
    /// Publishes every new generation value (Phase 8B) — lets a subscriber react to a
    /// source-generation change event-driven, without polling `current_generation()`. `overlay`
    /// (an adapter-layer concern) is the one real subscriber: it hides a stale highlight the
    /// moment the capture source actually changes, not just at the next explicit request. This
    /// field carries no more information than `generation` itself already does; it only adds a
    /// notification edge on top of the existing counter.
    generation_tx: watch::Sender<u64>,
    /// Phase 9F.S3: publishes every [`SourceRecoveryEvent`] — the adapter-layer's seam for
    /// reacting to a mid-session capture-source recovery episode without owning any recovery
    /// logic itself. `None` is the pre-first-episode sentinel value.
    recovery_events_tx: watch::Sender<Option<SourceRecoveryEvent>>,
}

impl CaptureSourceCoordinator {
    pub fn new(
        tracker: Arc<dyn FrontmostAppTracker>,
        resolver: Arc<dyn CaptureSourceResolver>,
        capture: Arc<CaptureManager>,
        screen_state: Arc<ScreenStateDetector>,
        capture_config: CaptureConfig,
        screen_state_config: ScreenStateConfig,
        window_lister: Arc<dyn CaptureWindowLister>,
    ) -> Self {
        let (generation_tx, _) = watch::channel(0);
        let (recovery_events_tx, _) = watch::channel(None);
        Self {
            luna_pid: std::process::id() as i32,
            tracker,
            resolver,
            window_lister,
            capture,
            screen_state,
            capture_config,
            screen_state_config,
            generation: AtomicU64::new(0),
            pinned: std::sync::atomic::AtomicBool::new(false),
            current_identity: StdMutex::new(None),
            switch_lock: AsyncMutex::new(()),
            reaction_task: AsyncMutex::new(None),
            generation_tx,
            recovery_events_tx,
        }
    }

    #[cfg(test)]
    fn with_luna_pid(
        tracker: Arc<dyn FrontmostAppTracker>,
        resolver: Arc<dyn CaptureSourceResolver>,
        capture: Arc<CaptureManager>,
        screen_state: Arc<ScreenStateDetector>,
        capture_config: CaptureConfig,
        screen_state_config: ScreenStateConfig,
        window_lister: Arc<dyn CaptureWindowLister>,
        luna_pid: i32,
    ) -> Self {
        let mut s = Self::new(tracker, resolver, capture, screen_state, capture_config, screen_state_config, window_lister);
        s.luna_pid = luna_pid;
        s
    }

    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Event-driven subscription to generation changes (Phase 8B) — never polling. A fresh
    /// receiver immediately observes the current generation as its initial value (standard
    /// `watch` semantics), then wakes on every subsequent `bump_generation`.
    pub fn subscribe_generation(&self) -> watch::Receiver<u64> {
        self.generation_tx.subscribe()
    }

    /// Phase 9F.S3: event-driven subscription to capture-source recovery episodes — see
    /// [`SourceRecoveryEvent`]'s docs.
    pub fn subscribe_recovery_events(&self) -> watch::Receiver<Option<SourceRecoveryEvent>> {
        self.recovery_events_tx.subscribe()
    }

    pub fn current_identity(&self) -> Option<CaptureSourceIdentity> {
        self.current_identity.lock().unwrap().clone()
    }

    pub fn status(&self) -> SourceTrackingStatus {
        if self.current_identity().is_some() {
            SourceTrackingStatus::Observing
        } else {
            SourceTrackingStatus::WaitingForSource
        }
    }

    /// Starts the frontmost-app tracker plus this coordinator's own event-driven reaction loop.
    /// Idempotent — starting an already-started coordinator is a safe no-op.
    pub async fn start(self: &Arc<Self>) {
        let mut guard = self.reaction_task.lock().await;
        if guard.is_some() {
            return;
        }

        self.tracker.start().await;
        let mut rx = self.tracker.subscribe();
        // Phase 9F.S3: the same reaction loop also watches the capture loop's own terminal
        // state — a third `select!` arm, not a second background task, so there is exactly one
        // place in this coordinator that reacts to external events (RULE 1: no parallel loop).
        let mut run_state_rx = self.capture.subscribe_run_state();
        let stop_notify = Arc::new(Notify::new());
        let loop_stop_notify = stop_notify.clone();
        let coordinator = self.clone();

        let handle = tauri::async_runtime::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = loop_stop_notify.notified() => break,
                    changed = rx.changed() => {
                        match changed {
                            Ok(()) => {
                                let app = rx.borrow_and_update().clone();
                                coordinator.handle_app_change(app).await;
                            }
                            Err(_) => break,
                        }
                    }
                    changed = run_state_rx.changed() => {
                        match changed {
                            Ok(()) => {
                                let state = *run_state_rx.borrow_and_update();
                                if let CaptureRunState::Finished(Some(reason)) = state {
                                    coordinator.handle_capture_loss(reason).await;
                                }
                            }
                            Err(_) => {} // the CaptureManager outlives this reaction task; never a real close
                        }
                    }
                }
            }
        });

        *guard = Some(ReactionTask { stop_notify, handle });
        eprintln!("capture source coordinator started");
    }

    /// Stops the reaction loop, the frontmost-app tracker, and invalidates any active capture
    /// source (stopping capture/screen-state). Idempotent.
    pub async fn stop(self: &Arc<Self>) {
        let mut guard = self.reaction_task.lock().await;
        if let Some(task) = guard.take() {
            task.stop_notify.notify_one();
            let mut handle = task.handle;
            tokio::select! {
                res = &mut handle => { let _ = res; }
                _ = tokio::time::sleep(STOP_TIMEOUT) => { handle.abort(); }
            }
        }
        self.tracker.stop().await;
        // Full teardown clears any pin — a stopped coordinator observes nothing.
        self.pinned.store(false, Ordering::SeqCst);
        self.invalidate_source(SourceChangeOrigin::Pin).await;
        eprintln!("capture source coordinator stopped");
    }

    /// Performs one on-demand re-resolution against the tracker's last-known frontmost
    /// application — catches same-application window switches (§54 of the Phase 7 spec), which
    /// `NSWorkspaceDidActivateApplicationNotification` cannot report on its own, without any
    /// continuous polling: this runs at most once per call, driven entirely by an explicit
    /// visual-guidance request. A no-op (no restart) if resolution still matches the currently
    /// tracked source. Returns the generation *after* revalidation. While a source is pinned,
    /// this is a pure read — re-resolving against the frontmost app would be exactly the
    /// silent-source-switch the pin exists to prevent.
    pub async fn revalidate_now(&self) -> u64 {
        if self.is_pinned() {
            return self.current_generation();
        }
        let app = self.tracker.subscribe().borrow().clone();
        self.handle_app_change(app).await;
        self.current_generation()
    }

    /// Live Share 2.0: pins the capture chain to a picker-selected source, suspending
    /// frontmost-app following until [`release_pin`](Self::release_pin). Returns the capture
    /// generation now current for the pinned source. Pinning an identity that is already the
    /// active source keeps the running chain (and its generation) — the dedup in `apply_source`
    /// applies to pins exactly as it does to activations.
    pub async fn pin_source(&self, resolved: ResolvedCaptureSource) -> u64 {
        self.pinned.store(true, Ordering::SeqCst);
        self.apply_source(resolved, SourceChangeOrigin::Pin, None).await;
        self.current_generation()
    }

    /// Ends pinned-source mode and stops the capture chain. Frontmost following resumes on the
    /// next real activation event (deliberately not an immediate re-resolution — nothing
    /// outside a Live Share session should start capture as a side effect of ending one).
    pub async fn release_pin(&self) {
        self.pinned.store(false, Ordering::SeqCst);
        self.invalidate_source(SourceChangeOrigin::Pin).await;
    }

    pub fn is_pinned(&self) -> bool {
        self.pinned.load(Ordering::SeqCst)
    }

    async fn handle_app_change(&self, app: Option<FrontmostApplication>) {
        if self.is_pinned() {
            return; // pinned mode: frontmost activity is not a source signal at all
        }
        let Some(app) = app else {
            self.invalidate_source(SourceChangeOrigin::Frontmost).await;
            return;
        };
        if app.process_id == self.luna_pid {
            // Self-exclusion (Phase 7 report §11/§79): Luna becoming frontmost (e.g. the user
            // clicked back into Luna to speak/type) must never replace, restart, or invalidate
            // whatever external source was already being observed.
            return;
        }

        let resolver = self.resolver.clone();
        let app_for_blocking = app.clone();
        let resolved = tokio::task::spawn_blocking(move || resolver.resolve(&app_for_blocking)).await;

        match resolved {
            Ok(Ok(Some(resolved))) => {
                self.apply_source(resolved, SourceChangeOrigin::Frontmost, None).await;
            }
            Ok(Ok(None)) => {
                // A genuinely different external app with no guidable window: per §52, do not
                // keep pretending to observe the previous (now definitely-not-frontmost) app.
                self.invalidate_source(SourceChangeOrigin::Frontmost).await;
            }
            Ok(Err(e)) => {
                eprintln!("capture source resolution failed: {e}");
                self.invalidate_source(SourceChangeOrigin::Frontmost).await;
            }
            Err(e) => {
                eprintln!("capture source resolution task panicked: {e}");
                self.invalidate_source(SourceChangeOrigin::Frontmost).await;
            }
        }
    }

    /// `expected_generation`: `None` for every pre-S3 call site (unchanged behavior). `Some(gen)`
    /// is Phase 9F.S3's race-safety seam for recovery specifically — checked *inside* this same
    /// `switch_lock` critical section (not by the caller beforehand), so a manual pin/release
    /// that lands while a recovery rebind was merely *queued* on the lock (not just before it
    /// was requested) can never be silently overwritten by a stale, late recovery (RULE 9's
    /// second required race).
    async fn apply_source(&self, resolved: ResolvedCaptureSource, origin: SourceChangeOrigin, expected_generation: Option<u64>) -> bool {
        let _guard = self.switch_lock.lock().await;

        if origin == SourceChangeOrigin::Frontmost && self.is_pinned() {
            return false; // a frontmost resolution that was already in flight when the pin landed
        }
        if let Some(expected) = expected_generation {
            if !self.is_pinned() || self.generation.load(Ordering::SeqCst) != expected {
                eprintln!("[LIVE_V2_DIAG] event=capture_recovery_stale_generation");
                return false;
            }
        }

        let unchanged = self.current_identity.lock().unwrap().as_ref() == Some(&resolved.identity);
        if unchanged {
            return false; // deduplicated — see Phase 7 report §15
        }

        self.capture.stop().await;
        self.screen_state.stop().await;
        // Phase 9F.S1: the generation identity for the detector instance about to start is
        // reserved *before* that detector actually starts, and threaded directly into
        // `screen_state.start` so every `StableScreenState` this new detector generation ever
        // publishes is stamped with it from its very first publication — never a separate,
        // later-sampled read that could race against a caller observing a stable state before
        // this bump is visible (see `live_share::orchestrator::ObservationCurrency`'s own docs on
        // why a "read generation, then separately read the stable state" sequence is unsafe).
        let gen = self.bump_generation();
        self.capture.start(resolved.source.clone(), self.capture_config).await;
        let rx = self.capture.subscribe();
        self.screen_state.start(rx, self.screen_state_config, gen).await;

        *self.current_identity.lock().unwrap() = Some(resolved.identity);
        eprintln!("capture source established generation={gen}");
        true
    }

    async fn invalidate_source(&self, origin: SourceChangeOrigin) {
        let _guard = self.switch_lock.lock().await;

        if origin == SourceChangeOrigin::Frontmost && self.is_pinned() {
            return; // pinned sources are only ever released explicitly, never by app activity
        }

        let had_source = self.current_identity.lock().unwrap().take().is_some();
        if had_source {
            self.capture.stop().await;
            self.screen_state.stop().await;
            let gen = self.bump_generation();
            eprintln!("capture source invalidated generation={gen}");
        }
    }

    /// Phase 9F.S3: reacts to a capture loop's own self-termination (see `CaptureRunState`'s
    /// docs) — the coordinator's one entry point for the whole recovery boundary. A no-op
    /// outside pinned Live Share 2.0 sessions: while unpinned, `handle_app_change`'s own
    /// frontmost-driven resolution already owns reacting to source changes, and a capture loop
    /// self-terminating there (e.g. the frontmost app's window closed) needs no special recovery
    /// — the very next activation event resolves a fresh source normally.
    async fn handle_capture_loss(self: &Arc<Self>, reason: CaptureLossReason) {
        if !self.is_pinned() {
            return;
        }
        // The full `CaptureSource` (with title) the *coordinator* recorded is gone the moment
        // `invalidate_source` runs below — read it first via `CaptureManager::current_source`,
        // which (by design — see its own docs) still reports the last-active source even after
        // the loop that was capturing it has already self-terminated.
        let Some(lost_source) = self.capture.current_source().await else {
            return; // nothing was actually being captured — stale/duplicate signal, ignore
        };
        eprintln!("[LIVE_V2_DIAG] event=capture_source_lost reason={}", reason.label());

        // Always invalidate first — capture/screen-state are already stopped (the loop exited on
        // its own); this makes the coordinator's own bookkeeping honest immediately, and bumps
        // the generation so a stale overlay/stable-state can never be mistaken for current even
        // if recovery never succeeds. Clearing `current_identity` here also means a subsequent
        // `apply_source` can never be wrongly deduplicated against the identity that just failed
        // (relevant if the very same window_id reappears on the first recovery attempt).
        self.invalidate_source(SourceChangeOrigin::Pin).await;
        let generation_at_loss = self.current_generation();

        if !is_recoverable_capture_loss(reason) {
            eprintln!("[LIVE_V2_DIAG] event=capture_recovery_exhausted reason=terminal");
            let _ = self.recovery_events_tx.send(Some(SourceRecoveryEvent::Exhausted));
            return;
        }

        self.attempt_recovery(lost_source, generation_at_loss).await;
    }

    /// Phase 9F.S3: the bounded recovery procedure itself — see `MAX_SOURCE_RECOVERY_ATTEMPTS`/
    /// `SOURCE_RECOVERY_BACKOFF`. Re-enumerates real capturable windows via the exact same
    /// `capture::list_capturable_windows` the frontmost-driven resolver already uses (RULE 1: no
    /// second capture manager, no parallel enumeration surface) and matches deterministically
    /// (`match_logical_window`). Every checkpoint re-validates `is_pinned()` +
    /// `current_generation() == generation_at_loss` — a stop, a release, or a fresh manual pin
    /// landing at any point aborts recovery without ever rebinding (RULE 9's two required races).
    async fn attempt_recovery(self: &Arc<Self>, lost_source: CaptureSource, generation_at_loss: u64) {
        let CaptureSource::Window { pid: lost_pid, title: lost_title, .. } = &lost_source else {
            // Display sources: no native display-enumeration primitive is exposed anywhere in
            // this codebase to safely re-verify one exists before rebinding (see the S3 report's
            // documented scope boundary — zero real-device evidence of display loss exists,
            // unlike the window_id cases this phase targets). Recovery is not attempted; this is
            // an explicit, immediate terminal outcome, not a silent gap.
            eprintln!("[LIVE_V2_DIAG] event=capture_recovery_exhausted reason=unsupported_source_kind");
            let _ = self.recovery_events_tx.send(Some(SourceRecoveryEvent::Exhausted));
            return;
        };
        let lost_pid = *lost_pid;

        if !self.is_pinned() || self.current_generation() != generation_at_loss {
            eprintln!("[LIVE_V2_DIAG] event=capture_recovery_stale_generation");
            return;
        }
        eprintln!("[LIVE_V2_DIAG] event=capture_recovery_started");
        let _ = self.recovery_events_tx.send(Some(SourceRecoveryEvent::Started));

        for attempt in 1..=MAX_SOURCE_RECOVERY_ATTEMPTS {
            eprintln!("[LIVE_V2_DIAG] event=capture_recovery_attempt attempt={attempt}");
            tokio::time::sleep(SOURCE_RECOVERY_BACKOFF).await;

            if !self.is_pinned() || self.current_generation() != generation_at_loss {
                eprintln!("[LIVE_V2_DIAG] event=capture_recovery_stale_generation");
                return;
            }

            let lister = self.window_lister.clone();
            let candidates: Vec<CapturableWindow> = tokio::task::spawn_blocking(move || lister.list_windows()).await.ok().and_then(Result::ok).unwrap_or_default();
            eprintln!("[LIVE_V2_DIAG] event=capture_recovery_candidates count={}", candidates.len());

            let Some((matched, kind)) = match_logical_window(lost_pid, lost_title, &candidates) else {
                eprintln!("[LIVE_V2_DIAG] event=capture_recovery_no_match");
                continue;
            };
            eprintln!("[LIVE_V2_DIAG] event=capture_recovery_match kind={}", kind.label());

            let resolved = ResolvedCaptureSource {
                identity: CaptureSourceIdentity::Window { process_id: matched.pid, window_id: matched.window_id },
                source: CaptureSource::Window { window_id: matched.window_id, pid: matched.pid, title: matched.title.clone() },
            };
            if self.apply_source(resolved.clone(), SourceChangeOrigin::Pin, Some(generation_at_loss)).await {
                let new_generation = self.current_generation();
                eprintln!("[LIVE_V2_DIAG] event=capture_recovery_rebound generation={new_generation}");
                let _ = self.recovery_events_tx.send(Some(SourceRecoveryEvent::Rebound { new_generation }));
            } else {
                // The generation guard inside `apply_source` rejected it — something else (a
                // stop, a release, a fresh manual pin) won the race while this call was queued
                // on `switch_lock`. Recovery must not retry after this; whatever is current now
                // is authoritative and not this recovery's concern anymore.
                eprintln!("[LIVE_V2_DIAG] event=capture_recovery_stale_generation");
            }
            return;
        }

        eprintln!("[LIVE_V2_DIAG] event=capture_recovery_exhausted reason=attempts_exhausted");
        let _ = self.recovery_events_tx.send(Some(SourceRecoveryEvent::Exhausted));
    }

    /// Checked, non-wrapping generation increment (mirrors `vision::pipeline::allocate_id` and
    /// `live_share::orchestrator::allocate_observation_id`). On the astronomically unlikely event
    /// of exhaustion, the generation is deliberately left unchanged (never silently wraps to a
    /// previously-issued value) and a loud error is logged — a caller comparing
    /// generation-before/after around an `observe()` call will then conservatively treat *every*
    /// subsequent switch as unresolvable-to-a-fresh-generation, which is safe (fails closed, not
    /// open) even though it is not maximally available.
    fn bump_generation(&self) -> u64 {
        let mut current = self.generation.load(Ordering::SeqCst);
        loop {
            let Some(next) = current.checked_add(1) else {
                eprintln!("capture source generation counter exhausted — refusing to wrap");
                return current;
            };
            match self.generation.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => {
                    // No receivers is a normal, expected state (e.g. in tests that never call
                    // `subscribe_generation`) — never treated as an error.
                    let _ = self.generation_tx.send(next);
                    return next;
                }
                Err(actual) => current = actual,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{CaptureBackend, CaptureError, PixelFormat, RawFrame};
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicU64 as StdAtomicU64;
    use std::sync::Mutex as StdSyncMutex;
    use tokio::sync::watch;

    // ---- fakes ----

    struct FakeTracker {
        tx: watch::Sender<Option<FrontmostApplication>>,
        rx: watch::Receiver<Option<FrontmostApplication>>,
        start_count: StdAtomicU64,
        stop_count: StdAtomicU64,
    }

    impl FakeTracker {
        fn new() -> Arc<Self> {
            let (tx, rx) = watch::channel(None);
            Arc::new(Self { tx, rx, start_count: StdAtomicU64::new(0), stop_count: StdAtomicU64::new(0) })
        }

        fn publish(&self, app: Option<FrontmostApplication>) {
            self.tx.send(app).unwrap();
        }
    }

    impl FrontmostAppTracker for FakeTracker {
        fn subscribe(&self) -> watch::Receiver<Option<FrontmostApplication>> {
            self.rx.clone()
        }
        fn start(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                self.start_count.fetch_add(1, Ordering::SeqCst);
            })
        }
        fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                self.stop_count.fetch_add(1, Ordering::SeqCst);
            })
        }
    }

    struct FakeResolver {
        responses: StdSyncMutex<std::collections::HashMap<i32, Result<Option<ResolvedCaptureSource>, String>>>,
        call_count: StdAtomicU64,
    }

    impl FakeResolver {
        fn new() -> Arc<Self> {
            Arc::new(Self { responses: StdSyncMutex::new(std::collections::HashMap::new()), call_count: StdAtomicU64::new(0) })
        }
        fn set(&self, pid: i32, source: ResolvedCaptureSource) {
            self.responses.lock().unwrap().insert(pid, Ok(Some(source)));
        }
        fn set_none(&self, pid: i32) {
            self.responses.lock().unwrap().insert(pid, Ok(None));
        }
        fn call_count(&self) -> u64 {
            self.call_count.load(Ordering::SeqCst)
        }
    }

    impl CaptureSourceResolver for FakeResolver {
        fn resolve(&self, app: &FrontmostApplication) -> Result<Option<ResolvedCaptureSource>, CaptureSourceResolutionError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            match self.responses.lock().unwrap().get(&app.process_id) {
                Some(Ok(v)) => Ok(v.clone()),
                Some(Err(e)) => Err(CaptureSourceResolutionError::EnumerationFailed(e.clone())),
                None => Ok(None),
            }
        }
    }

    struct FakeCaptureBackend;
    impl CaptureBackend for FakeCaptureBackend {
        fn capture(&self, _source: &CaptureSource) -> Result<RawFrame, CaptureError> {
            Ok(RawFrame { width: 2, height: 2, bytes_per_row: 8, pixel_format: PixelFormat::Rgba8, data: vec![0u8; 16] })
        }
    }

    fn app(pid: i32) -> FrontmostApplication {
        FrontmostApplication { process_id: pid, bundle_identifier: None, localized_name: None }
    }

    fn window_source(pid: u32, window_id: u32) -> ResolvedCaptureSource {
        ResolvedCaptureSource {
            identity: CaptureSourceIdentity::Window { process_id: pid, window_id },
            source: CaptureSource::Window { window_id, pid, title: "t".into() },
        }
    }

    fn fast_screen_state_config() -> ScreenStateConfig {
        ScreenStateConfig::new(4, 4, 0.05, 0.02, Duration::from_millis(10)).unwrap()
    }

    fn make_coordinator(luna_pid: i32) -> (Arc<CaptureSourceCoordinator>, Arc<FakeTracker>, Arc<FakeResolver>) {
        let tracker = FakeTracker::new();
        let resolver = FakeResolver::new();
        let capture = Arc::new(CaptureManager::new(Arc::new(FakeCaptureBackend)));
        let screen_state = Arc::new(ScreenStateDetector::new());
        let coordinator = Arc::new(CaptureSourceCoordinator::with_luna_pid(
            tracker.clone(),
            resolver.clone(),
            capture,
            screen_state,
            CaptureConfig::new(Duration::from_millis(100)).unwrap(),
            fast_screen_state_config(),
            FakeWindowLister::new(vec![]),
            luna_pid,
        ));
        (coordinator, tracker, resolver)
    }

    // ---- Phase 9F.S3: capture-source recovery fakes ----

    struct FakeWindowLister {
        windows: StdSyncMutex<Vec<CapturableWindow>>,
    }
    impl FakeWindowLister {
        fn new(windows: Vec<CapturableWindow>) -> Arc<Self> {
            Arc::new(Self { windows: StdSyncMutex::new(windows) })
        }
        fn set(&self, windows: Vec<CapturableWindow>) {
            *self.windows.lock().unwrap() = windows;
        }
    }
    impl CaptureWindowLister for FakeWindowLister {
        fn list_windows(&self) -> Result<Vec<CapturableWindow>, CaptureSourceResolutionError> {
            Ok(self.windows.lock().unwrap().clone())
        }
    }

    fn capturable_window(window_id: u32, pid: u32, title: &str) -> CapturableWindow {
        CapturableWindow { window_id, pid, app_name: "App".into(), title: title.into() }
    }

    /// A scripted `CaptureBackend`: returns each queued response once, then repeats the last
    /// forever — the same shape as `capture::tests::FakeBackend`, duplicated here (that one is
    /// private to `capture::tests`) so this module's coordinator-level recovery tests can force
    /// a real `CaptureManager`'s loop to self-terminate with a specific `CaptureError` on cue.
    struct ScriptedCaptureBackend {
        responses: StdSyncMutex<VecDeque<Result<RawFrame, CaptureError>>>,
    }
    impl ScriptedCaptureBackend {
        fn new(responses: Vec<Result<RawFrame, CaptureError>>) -> Self {
            Self { responses: StdSyncMutex::new(responses.into()) }
        }
    }
    impl CaptureBackend for ScriptedCaptureBackend {
        fn capture(&self, _source: &CaptureSource) -> Result<RawFrame, CaptureError> {
            let mut q = self.responses.lock().unwrap();
            if q.len() > 1 {
                q.pop_front().unwrap()
            } else {
                match q.front() {
                    Some(Ok(RawFrame { width, height, bytes_per_row, pixel_format, data })) => {
                        Ok(RawFrame { width: *width, height: *height, bytes_per_row: *bytes_per_row, pixel_format: *pixel_format, data: data.clone() })
                    }
                    Some(Err(_)) => q.pop_front().unwrap(),
                    None => Ok(valid_raw_frame()),
                }
            }
        }
    }

    fn valid_raw_frame() -> RawFrame {
        RawFrame { width: 2, height: 2, bytes_per_row: 8, pixel_format: PixelFormat::Rgba8, data: vec![0u8; 16] }
    }

    /// Builds a coordinator around a *real* `CaptureManager`/`ScreenStateDetector` backed by a
    /// scripted capture backend, so a genuine `run_capture_loop` self-termination drives the
    /// coordinator's real `handle_capture_loss`/`attempt_recovery` — an end-to-end proof, not
    /// just a test of the pure `match_logical_window` function in isolation. A very short
    /// `CaptureConfig` interval so the backend's later scripted responses are reached quickly;
    /// tests using this must not depend on real wall-clock recovery backoff timing (see
    /// `SOURCE_RECOVERY_BACKOFF`, which they instead race against explicitly via
    /// `subscribe_recovery_events`).
    fn make_recovery_coordinator(
        backend_script: Vec<Result<RawFrame, CaptureError>>,
        window_lister: Arc<FakeWindowLister>,
    ) -> Arc<CaptureSourceCoordinator> {
        let tracker = FakeTracker::new();
        let resolver = FakeResolver::new();
        let capture = Arc::new(CaptureManager::new(Arc::new(ScriptedCaptureBackend::new(backend_script))));
        let screen_state = Arc::new(ScreenStateDetector::new());
        Arc::new(CaptureSourceCoordinator::with_luna_pid(
            tracker,
            resolver,
            capture,
            screen_state,
            CaptureConfig::new(Duration::from_millis(100)).unwrap(),
            fast_screen_state_config(),
            window_lister,
            999,
        ))
    }

    async fn wait_until<F: Fn() -> bool>(cond: F) {
        for _ in 0..300 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition did not become true within the test timeout");
    }

    // ---- lifecycle ----

    #[tokio::test]
    async fn start_is_idempotent_and_queries_tracker_once() {
        let (coordinator, tracker, _resolver) = make_coordinator(999);
        coordinator.start().await;
        coordinator.start().await;
        assert_eq!(tracker.start_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stop_is_idempotent() {
        let (coordinator, _tracker, _resolver) = make_coordinator(999);
        coordinator.stop().await;
        coordinator.stop().await;
        assert_eq!(coordinator.status(), SourceTrackingStatus::WaitingForSource);
    }

    #[tokio::test]
    async fn stop_stops_tracker_and_invalidates_source() {
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(42, window_source(42, 1));
        coordinator.start().await;
        tracker.publish(Some(app(42)));
        wait_until(|| coordinator.status() == SourceTrackingStatus::Observing).await;

        coordinator.stop().await;
        assert_eq!(tracker.stop_count.load(Ordering::SeqCst), 1);
        assert_eq!(coordinator.status(), SourceTrackingStatus::WaitingForSource);
    }

    // ---- self-exclusion ----

    #[tokio::test]
    async fn luna_activation_does_not_replace_last_external_source_or_bump_generation() {
        let luna_pid = 555;
        let (coordinator, tracker, resolver) = make_coordinator(luna_pid);
        resolver.set(42, window_source(42, 100));
        coordinator.start().await;

        tracker.publish(Some(app(42)));
        wait_until(|| coordinator.current_generation() == 1).await;
        let identity_before = coordinator.current_identity();

        tracker.publish(Some(app(luna_pid)));
        tokio::time::sleep(Duration::from_millis(60)).await; // let the reaction loop process it

        assert_eq!(coordinator.current_generation(), 1, "Luna activation must not bump generation");
        assert_eq!(coordinator.current_identity(), identity_before, "Luna activation must not replace the external source");
        assert_eq!(coordinator.status(), SourceTrackingStatus::Observing);
    }

    #[tokio::test]
    async fn subsequent_real_external_app_switches_after_luna() {
        let luna_pid = 555;
        let (coordinator, tracker, resolver) = make_coordinator(luna_pid);
        resolver.set(42, window_source(42, 100));
        resolver.set(77, window_source(77, 200));
        coordinator.start().await;

        tracker.publish(Some(app(42)));
        wait_until(|| coordinator.current_generation() == 1).await;

        tracker.publish(Some(app(luna_pid)));
        tokio::time::sleep(Duration::from_millis(30)).await;

        tracker.publish(Some(app(77)));
        wait_until(|| coordinator.current_generation() == 2).await;
        assert_eq!(coordinator.current_identity(), Some(CaptureSourceIdentity::Window { process_id: 77, window_id: 200 }));
    }

    // ---- deduplication ----

    #[tokio::test]
    async fn duplicate_activation_with_same_resolved_source_does_not_bump_generation() {
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(42, window_source(42, 100));
        coordinator.start().await;

        tracker.publish(Some(app(42)));
        wait_until(|| coordinator.current_generation() == 1).await;

        tracker.publish(Some(app(42)));
        tokio::time::sleep(Duration::from_millis(60)).await;

        assert_eq!(coordinator.current_generation(), 1, "duplicate activation resolving to the same source must be a no-op");
    }

    // ---- real source change ----

    #[tokio::test]
    async fn real_source_change_bumps_generation_and_switches_capture() {
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(42, window_source(42, 100));
        resolver.set(77, window_source(77, 200));
        coordinator.start().await;

        tracker.publish(Some(app(42)));
        wait_until(|| coordinator.current_generation() == 1).await;

        tracker.publish(Some(app(77)));
        wait_until(|| coordinator.current_generation() == 2).await;
        assert_eq!(coordinator.current_identity(), Some(CaptureSourceIdentity::Window { process_id: 77, window_id: 200 }));
    }

    #[tokio::test]
    async fn subscribe_generation_wakes_event_driven_on_every_real_bump_and_never_before() {
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(42, window_source(42, 100));
        resolver.set(77, window_source(77, 200));
        let mut rx = coordinator.subscribe_generation();
        coordinator.start().await;

        // A fresh subscription must not itself count as a change — `watch::Receiver::changed()`
        // only resolves on a value published after subscription (Phase 8B).
        assert_eq!(tokio::time::timeout(Duration::from_millis(50), rx.changed()).await.is_ok(), false, "no change should be observed before any real generation bump");

        tracker.publish(Some(app(42)));
        rx.changed().await.unwrap();
        assert_eq!(*rx.borrow_and_update(), 1);

        // A duplicate activation resolving to the same source must not bump the generation, so
        // the subscriber must not wake for it either.
        tracker.publish(Some(app(42)));
        assert_eq!(tokio::time::timeout(Duration::from_millis(50), rx.changed()).await.is_ok(), false, "a deduplicated activation must not notify a subscriber");

        tracker.publish(Some(app(77)));
        rx.changed().await.unwrap();
        assert_eq!(*rx.borrow_and_update(), 2);
    }

    // ---- non-guidable app policy ----

    #[tokio::test]
    async fn different_external_app_with_no_window_invalidates_source() {
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(42, window_source(42, 100));
        resolver.set_none(88);
        coordinator.start().await;

        tracker.publish(Some(app(42)));
        wait_until(|| coordinator.status() == SourceTrackingStatus::Observing).await;

        tracker.publish(Some(app(88)));
        wait_until(|| coordinator.current_generation() == 2).await;
        assert_eq!(coordinator.status(), SourceTrackingStatus::WaitingForSource, "a real invalidation from an existing source is a real transition");
    }

    #[tokio::test]
    async fn resolution_failure_does_not_panic_and_invalidates_source() {
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(42, window_source(42, 100));
        resolver.responses.lock().unwrap().insert(99, Err("native failure".into()));
        coordinator.start().await;

        tracker.publish(Some(app(42)));
        wait_until(|| coordinator.status() == SourceTrackingStatus::Observing).await;

        tracker.publish(Some(app(99)));
        wait_until(|| coordinator.status() == SourceTrackingStatus::WaitingForSource).await;
    }

    #[tokio::test]
    async fn no_frontmost_app_invalidates_source() {
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(42, window_source(42, 100));
        coordinator.start().await;

        tracker.publish(Some(app(42)));
        wait_until(|| coordinator.status() == SourceTrackingStatus::Observing).await;

        tracker.publish(None);
        wait_until(|| coordinator.status() == SourceTrackingStatus::WaitingForSource).await;
    }

    // ---- revalidate_now (same-app window change) ----

    #[tokio::test]
    async fn revalidate_now_catches_a_same_app_window_change() {
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(42, window_source(42, 100));
        coordinator.start().await;
        tracker.publish(Some(app(42)));
        wait_until(|| coordinator.current_generation() == 1).await;

        // No new activation notification — the app is still frontmost, but its focused window
        // changed (e.g. Safari tab/window switch). Update what the resolver would now return.
        resolver.set(42, window_source(42, 999));
        let gen = coordinator.revalidate_now().await;
        assert_eq!(gen, 2, "revalidate_now must catch a same-app window change without a new activation event");
        assert_eq!(coordinator.current_identity(), Some(CaptureSourceIdentity::Window { process_id: 42, window_id: 999 }));
    }

    #[tokio::test]
    async fn revalidate_now_is_a_no_op_when_nothing_changed() {
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(42, window_source(42, 100));
        coordinator.start().await;
        tracker.publish(Some(app(42)));
        wait_until(|| coordinator.current_generation() == 1).await;

        let gen = coordinator.revalidate_now().await;
        assert_eq!(gen, 1, "no change means no restart");
        assert_eq!(resolver.call_count(), 2, "one call from the activation event, one from revalidate_now — at most once per request");
    }

    #[tokio::test]
    async fn revalidate_now_respects_self_exclusion() {
        let luna_pid = 555;
        let (coordinator, tracker, resolver) = make_coordinator(luna_pid);
        resolver.set(42, window_source(42, 100));
        coordinator.start().await;
        tracker.publish(Some(app(42)));
        wait_until(|| coordinator.current_generation() == 1).await;

        tracker.publish(Some(app(luna_pid)));
        tokio::time::sleep(Duration::from_millis(30)).await;

        let gen = coordinator.revalidate_now().await;
        assert_eq!(gen, 1, "revalidating while Luna itself is the last-known frontmost app must retain the external source");
        assert_eq!(coordinator.status(), SourceTrackingStatus::Observing);
    }

    // ---- Live Share 2.0 pinned-source mode ----

    #[tokio::test]
    async fn pinned_source_ignores_frontmost_activity_entirely() {
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(77, window_source(77, 200));
        coordinator.start().await;

        let gen = coordinator.pin_source(window_source(42, 100)).await;
        assert_eq!(gen, 1);
        assert!(coordinator.is_pinned());

        // A different app becomes frontmost — with a resolvable window — and must change nothing.
        tracker.publish(Some(app(77)));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(coordinator.current_generation(), 1, "frontmost activity must not bump generation while pinned");
        assert_eq!(coordinator.current_identity(), Some(CaptureSourceIdentity::Window { process_id: 42, window_id: 100 }));

        // No frontmost app at all must not invalidate a pinned source either.
        tracker.publish(None);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(coordinator.status(), SourceTrackingStatus::Observing, "losing the frontmost app must not release the pin");
    }

    #[tokio::test]
    async fn pin_starts_capture_and_release_stops_it() {
        let (coordinator, _tracker, _resolver) = make_coordinator(999);
        coordinator.start().await;

        coordinator.pin_source(window_source(42, 100)).await;
        assert!(coordinator.capture.is_active().await, "pinning must actually start the capture chain");
        assert!(coordinator.screen_state.is_active().await);

        coordinator.release_pin().await;
        assert!(!coordinator.is_pinned());
        assert!(!coordinator.capture.is_active().await, "releasing the pin must stop capture");
        assert_eq!(coordinator.status(), SourceTrackingStatus::WaitingForSource);
    }

    #[tokio::test]
    async fn revalidate_now_is_a_pure_read_while_pinned() {
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(77, window_source(77, 200));
        coordinator.start().await;
        tracker.publish(Some(app(77)));
        wait_until(|| coordinator.current_generation() == 1).await;

        coordinator.pin_source(window_source(42, 100)).await;
        let gen_after_pin = coordinator.current_generation();

        let gen = coordinator.revalidate_now().await;
        assert_eq!(gen, gen_after_pin, "revalidate while pinned must not re-resolve the frontmost app");
        assert_eq!(coordinator.current_identity(), Some(CaptureSourceIdentity::Window { process_id: 42, window_id: 100 }));
    }

    #[tokio::test]
    async fn frontmost_following_resumes_after_release() {
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(77, window_source(77, 200));
        coordinator.start().await;

        coordinator.pin_source(window_source(42, 100)).await;
        coordinator.release_pin().await;

        tracker.publish(Some(app(77)));
        wait_until(|| coordinator.current_identity() == Some(CaptureSourceIdentity::Window { process_id: 77, window_id: 200 })).await;
    }

    #[tokio::test]
    async fn pinning_the_already_active_source_keeps_the_generation() {
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(42, window_source(42, 100));
        coordinator.start().await;
        tracker.publish(Some(app(42)));
        wait_until(|| coordinator.current_generation() == 1).await;

        let gen = coordinator.pin_source(window_source(42, 100)).await;
        assert_eq!(gen, 1, "pinning the source already being observed must not restart the chain");
        assert!(coordinator.is_pinned());
    }

    #[tokio::test]
    async fn coordinator_stop_clears_the_pin() {
        let (coordinator, _tracker, _resolver) = make_coordinator(999);
        coordinator.start().await;
        coordinator.pin_source(window_source(42, 100)).await;

        coordinator.stop().await;
        assert!(!coordinator.is_pinned(), "a stopped coordinator must not stay pinned");
        assert_eq!(coordinator.status(), SourceTrackingStatus::WaitingForSource);
    }

    // ---- generation overflow ----

    #[test]
    fn generation_overflow_does_not_wrap() {
        let tracker = FakeTracker::new();
        let resolver = FakeResolver::new();
        let capture = Arc::new(CaptureManager::new(Arc::new(FakeCaptureBackend)));
        let screen_state = Arc::new(ScreenStateDetector::new());
        let coordinator = CaptureSourceCoordinator::new(
            tracker,
            resolver,
            capture,
            screen_state,
            CaptureConfig::default(),
            ScreenStateConfig::default(),
            FakeWindowLister::new(vec![]),
        );
        coordinator.generation.store(u64::MAX, Ordering::SeqCst);
        let result = coordinator.bump_generation();
        assert_eq!(result, u64::MAX, "must not silently wrap to 0 (reusing a previously-issued generation)");
    }

    // ---- deterministic real chain: capture actually switches ----

    #[tokio::test]
    async fn real_capture_manager_and_screen_state_detector_are_actually_driven() {
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(42, window_source(42, 100));
        coordinator.start().await;
        tracker.publish(Some(app(42)));

        wait_until(|| coordinator.current_generation() == 1).await;
        // Prove the real subsystems, not just coordinator bookkeeping, actually started.
        assert!(coordinator.capture.is_active().await);
        assert!(coordinator.screen_state.is_active().await);

        coordinator.stop().await;
        assert!(!coordinator.capture.is_active().await);
        assert!(!coordinator.screen_state.is_active().await);
    }

    #[tokio::test]
    async fn real_source_switch_prevents_old_stable_state_from_satisfying_new_source() {
        // Regression evidence for Phase 7 report §72/§73: after a real source switch, the
        // freshly-started detector must never confirm a "stable" state using pixel data left
        // over from the old source. Both sources here use the SAME solid pixel value, which
        // would make a stale-frame leak invisible if one existed as anything other than a
        // sequence/identity bug — the real assertion is that a genuinely NEW stable state is
        // reached after the switch (state_id resets, per the documented Phase 3 behavior), not
        // that the old one is silently reused.
        let tracker = FakeTracker::new();
        let resolver = FakeResolver::new();
        resolver.set(42, window_source(42, 100));
        resolver.set(77, window_source(77, 200));
        let capture = Arc::new(CaptureManager::new(Arc::new(FakeCaptureBackend)));
        let screen_state = Arc::new(ScreenStateDetector::new());
        let coordinator = Arc::new(CaptureSourceCoordinator::with_luna_pid(
            tracker.clone(),
            resolver,
            capture.clone(),
            screen_state.clone(),
            CaptureConfig::new(Duration::from_millis(100)).unwrap(),
            fast_screen_state_config(),
            FakeWindowLister::new(vec![]),
            999,
        ));
        coordinator.start().await;
        tracker.publish(Some(app(42)));
        wait_until(|| coordinator.current_generation() == 1).await;
        wait_until(|| screen_state.latest_stable_state().is_some()).await;
        let state_a = screen_state.latest_stable_state().unwrap();
        assert_eq!(state_a.state_id, 1);
        assert_eq!(state_a.capture_generation, 1, "Phase 9F.S1: the first detector generation must be stamped with capture_generation=1");

        tracker.publish(Some(app(77)));
        wait_until(|| coordinator.current_generation() == 2).await;
        wait_until(|| screen_state.latest_stable_state().is_some_and(|s| !Arc::ptr_eq(&s.frame, &state_a.frame))).await;
        let state_b = screen_state.latest_stable_state().unwrap();
        assert_eq!(state_b.state_id, 1, "a fresh detector's state_id sequence restarts at 1 — this is exactly the collision Phase 7's generation counter must guard against");
        assert!(!Arc::ptr_eq(&state_b.frame, &state_a.frame), "the new stable state must be backed by a genuinely new frame, never the old source's");
        // Phase 9F.S1 (Required Test 4 — generation ID reuse): `state_a` and `state_b` have the
        // IDENTICAL `state_id` (1) but must never be treated as the same identity — only
        // `capture_generation` distinguishes them. A consumer comparing `state_id` alone would
        // incorrectly treat `state_b` as "the same stable state" as `state_a`.
        assert_eq!(state_b.capture_generation, 2, "the second detector generation must be stamped with capture_generation=2, distinct from state_a's 1, despite the identical state_id");
        assert_ne!(
            (state_a.capture_generation, state_a.state_id),
            (state_b.capture_generation, state_b.state_id),
            "a numerically-reused state_id across two different capture generations must never be treated as the same observation identity"
        );
    }

    // ==================================================================================
    // Phase 9F.S3: capture-source lifecycle resilience.
    // ==================================================================================

    async fn wait_for_recovery_event(rx: &mut watch::Receiver<Option<SourceRecoveryEvent>>, matches: impl Fn(&SourceRecoveryEvent) -> bool) -> SourceRecoveryEvent {
        loop {
            if let Some(event) = *rx.borrow() {
                if matches(&event) {
                    return event;
                }
            }
            rx.changed().await.unwrap();
        }
    }

    // ---- error classification (RULE 6) ----

    #[test]
    fn source_not_found_and_unavailable_are_recoverable() {
        assert!(is_recoverable_capture_loss(CaptureLossReason::SourceNotFound));
        assert!(is_recoverable_capture_loss(CaptureLossReason::SourceUnavailable));
    }

    #[test]
    fn permission_denied_and_other_are_terminal() {
        assert!(!is_recoverable_capture_loss(CaptureLossReason::PermissionDenied));
        assert!(!is_recoverable_capture_loss(CaptureLossReason::Other));
    }

    // ---- logical matching algorithm (RULE 4) ----

    #[test]
    fn same_pid_and_title_is_the_strongest_match() {
        let candidates = vec![capturable_window(900, 42, "X"), capturable_window(901, 77, "X")];
        let (matched, kind) = match_logical_window(42, "X", &candidates).unwrap();
        assert_eq!(matched.window_id, 900);
        assert_eq!(kind, RecoveryMatchKind::PidAndTitle);
    }

    #[test]
    fn same_pid_alone_matches_when_unambiguous() {
        // The app renamed its window's title bar text (e.g. an unsaved-changes indicator) —
        // title no longer matches, but it's still the only window for that PID.
        let candidates = vec![capturable_window(900, 42, "a completely different title now")];
        let (matched, kind) = match_logical_window(42, "old title", &candidates).unwrap();
        assert_eq!(matched.window_id, 900);
        assert_eq!(kind, RecoveryMatchKind::PidOnly);
    }

    #[test]
    fn unrelated_window_is_not_matched() {
        let candidates = vec![capturable_window(900, 999, "Something Else")];
        assert!(match_logical_window(42, "X", &candidates).is_none());
    }

    #[test]
    fn title_collision_across_different_pids_never_overrides_pid_identity() {
        // Two entirely different applications happen to share the exact same window title — the
        // one belonging to a *different* PID than the lost source must never be selected, even
        // though its title matches exactly (RULE 4: never match on title alone).
        let candidates = vec![capturable_window(900, 999, "Untitled"), capturable_window(901, 42, "Untitled")];
        let (matched, kind) = match_logical_window(42, "Untitled", &candidates).unwrap();
        assert_eq!(matched.window_id, 901, "must select the window belonging to the lost PID, never the title-alone collision");
        assert_eq!(kind, RecoveryMatchKind::PidAndTitle);
    }

    #[test]
    fn ambiguous_same_pid_multiple_windows_with_no_title_match_is_no_match() {
        // Same app, two windows, neither title matches the lost one — genuinely ambiguous.
        // Recovery must never guess.
        let candidates = vec![capturable_window(900, 42, "Window A"), capturable_window(901, 42, "Window B")];
        assert!(match_logical_window(42, "Window C", &candidates).is_none(), "an ambiguous multi-window match must never be guessed at");
    }

    #[test]
    fn empty_candidate_list_is_no_match() {
        assert!(match_logical_window(42, "X", &[]).is_none());
    }

    // ---- end-to-end recovery, driven by a real self-terminating capture loop ----

    #[tokio::test]
    async fn recoverable_source_loss_enters_recovery() {
        let backend_script = vec![Ok(valid_raw_frame()), Err(CaptureError::SourceNotFound("window_id=100".into()))];
        let window_lister = FakeWindowLister::new(vec![]); // never matches — only proving `Started` fires
        let coordinator = make_recovery_coordinator(backend_script, window_lister);
        let mut recovery_rx = coordinator.subscribe_recovery_events();
        coordinator.start().await;
        coordinator.pin_source(window_source(42, 100)).await;

        let event = wait_for_recovery_event(&mut recovery_rx, |e| matches!(e, SourceRecoveryEvent::Started)).await;
        assert_eq!(event, SourceRecoveryEvent::Started);

        coordinator.stop().await;
    }

    #[tokio::test]
    async fn terminal_permission_error_does_not_enter_recovery() {
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(42, window_source(42, 100));
        coordinator.start().await;
        tracker.publish(Some(app(42)));
        wait_until(|| coordinator.current_generation() == 1).await;
        // Pin so `handle_capture_loss` doesn't early-return as unpinned.
        coordinator.pin_source(window_source(42, 100)).await;

        let mut recovery_rx = coordinator.subscribe_recovery_events();
        coordinator.handle_capture_loss(CaptureLossReason::PermissionDenied).await;

        let event = wait_for_recovery_event(&mut recovery_rx, |e| matches!(e, SourceRecoveryEvent::Exhausted)).await;
        assert_eq!(event, SourceRecoveryEvent::Exhausted, "a terminal reason must go straight to Exhausted, never Started");
        assert!(!coordinator.capture.is_active().await, "a terminal loss must still stop capture");

        coordinator.stop().await;
    }

    #[tokio::test]
    async fn recovery_matches_the_same_logical_window_under_a_new_raw_window_id() {
        let backend_script = vec![Ok(valid_raw_frame()), Err(CaptureError::SourceNotFound("window_id=100".into()))];
        let window_lister = FakeWindowLister::new(vec![]);
        let coordinator = make_recovery_coordinator(backend_script, window_lister.clone());
        let mut recovery_rx = coordinator.subscribe_recovery_events();
        coordinator.start().await;
        coordinator.pin_source(window_source(42, 100)).await; // "old window": window_id=100, pid=42

        wait_for_recovery_event(&mut recovery_rx, |e| matches!(e, SourceRecoveryEvent::Started)).await;
        // "new enumeration": the same logical window (pid=42, same title "t" per `window_source`)
        // now reports window_id=900.
        window_lister.set(vec![capturable_window(900, 42, "t")]);

        let event = tokio::time::timeout(Duration::from_secs(3), wait_for_recovery_event(&mut recovery_rx, |e| matches!(e, SourceRecoveryEvent::Rebound { .. })))
            .await
            .expect("recovery must complete within the bounded attempt window");
        assert!(matches!(event, SourceRecoveryEvent::Rebound { .. }));
        assert_eq!(coordinator.current_identity(), Some(CaptureSourceIdentity::Window { process_id: 42, window_id: 900 }), "source must be rebound to the new window_id");
        assert!(coordinator.capture.is_active().await, "capture must actually resume against the recovered source");

        coordinator.stop().await;
    }

    #[tokio::test]
    async fn recovery_installs_a_new_valid_generation_and_fresh_screen_state_resumes() {
        let backend_script = vec![Ok(valid_raw_frame()), Err(CaptureError::SourceNotFound("window_id=100".into()))];
        let window_lister = FakeWindowLister::new(vec![]);
        let coordinator = make_recovery_coordinator(backend_script, window_lister.clone());
        let mut recovery_rx = coordinator.subscribe_recovery_events();
        coordinator.start().await;
        coordinator.pin_source(window_source(42, 100)).await;
        let generation_before_loss = coordinator.current_generation();

        wait_for_recovery_event(&mut recovery_rx, |e| matches!(e, SourceRecoveryEvent::Started)).await;
        window_lister.set(vec![capturable_window(900, 42, "t")]);
        let event = tokio::time::timeout(Duration::from_secs(3), wait_for_recovery_event(&mut recovery_rx, |e| matches!(e, SourceRecoveryEvent::Rebound { .. })))
            .await
            .unwrap();
        let SourceRecoveryEvent::Rebound { new_generation } = event else { unreachable!() };
        assert!(new_generation > generation_before_loss, "recovery must install a strictly newer generation");
        assert_eq!(coordinator.current_generation(), new_generation);

        // RULE 10: fresh frames must actually reach the detector post-recovery, stamped with the
        // new generation — never a stale/frozen state from before the loss.
        wait_until(|| coordinator.screen_state.latest_stable_state().is_some_and(|s| s.capture_generation == new_generation)).await;

        coordinator.stop().await;
    }

    #[tokio::test]
    async fn recovery_is_bounded_and_exhausts_after_max_attempts() {
        // The backend never recovers, and the window lister never has a match — recovery must
        // still terminate deterministically (not hang) within the bounded attempt budget.
        let backend_script = vec![Ok(valid_raw_frame()), Err(CaptureError::SourceNotFound("window_id=100".into()))];
        let window_lister = FakeWindowLister::new(vec![]); // never matches
        let coordinator = make_recovery_coordinator(backend_script, window_lister);
        let mut recovery_rx = coordinator.subscribe_recovery_events();
        coordinator.start().await;
        coordinator.pin_source(window_source(42, 100)).await;

        let event = tokio::time::timeout(
            SOURCE_RECOVERY_BACKOFF * (MAX_SOURCE_RECOVERY_ATTEMPTS + 2),
            wait_for_recovery_event(&mut recovery_rx, |e| matches!(e, SourceRecoveryEvent::Exhausted)),
        )
        .await
        .expect("recovery must terminate deterministically, never hang indefinitely");
        assert_eq!(event, SourceRecoveryEvent::Exhausted);
        assert!(coordinator.is_pinned(), "exhaustion must not silently clear the user's pin — only an explicit stop/release does");

        coordinator.stop().await;
    }

    #[tokio::test]
    async fn exhaustion_produces_exactly_one_terminal_outcome() {
        let backend_script = vec![Ok(valid_raw_frame()), Err(CaptureError::SourceNotFound("window_id=100".into()))];
        let window_lister = FakeWindowLister::new(vec![]);
        let coordinator = make_recovery_coordinator(backend_script, window_lister);
        let mut recovery_rx = coordinator.subscribe_recovery_events();
        coordinator.start().await;
        coordinator.pin_source(window_source(42, 100)).await;

        tokio::time::timeout(SOURCE_RECOVERY_BACKOFF * (MAX_SOURCE_RECOVERY_ATTEMPTS + 2), wait_for_recovery_event(&mut recovery_rx, |e| matches!(e, SourceRecoveryEvent::Exhausted)))
            .await
            .unwrap();

        // No further event ever fires after the one Exhausted — recovery is over, for good, for
        // this episode (a *new* loss would start a fresh episode, but this coordinator is now
        // idle with nothing left running).
        let woke = tokio::time::timeout(SOURCE_RECOVERY_BACKOFF * 2, recovery_rx.changed()).await;
        assert!(woke.is_err(), "exactly one terminal event per episode — nothing further must fire afterward");

        coordinator.stop().await;
    }

    // ---- generation and cancellation safety (RULE 8/9) ----

    #[tokio::test]
    async fn stop_during_recovery_prevents_rebind() {
        let backend_script = vec![Ok(valid_raw_frame()), Err(CaptureError::SourceNotFound("window_id=100".into()))];
        let window_lister = FakeWindowLister::new(vec![]);
        let coordinator = make_recovery_coordinator(backend_script, window_lister.clone());
        let mut recovery_rx = coordinator.subscribe_recovery_events();
        coordinator.start().await;
        coordinator.pin_source(window_source(42, 100)).await;

        wait_for_recovery_event(&mut recovery_rx, |e| matches!(e, SourceRecoveryEvent::Started)).await;
        // A match becomes available, but the user stops Live Share before the next attempt tick
        // observes it.
        window_lister.set(vec![capturable_window(900, 42, "t")]);
        coordinator.stop().await;

        // Give the (now-stale) recovery task the time it would have needed to complete a rebind
        // if the stop hadn't won the race, then assert it never did.
        tokio::time::sleep(SOURCE_RECOVERY_BACKOFF * (MAX_SOURCE_RECOVERY_ATTEMPTS + 1)).await;
        assert!(!coordinator.is_pinned());
        assert!(!coordinator.capture.is_active().await, "capture must not have been restarted by a cancelled recovery");
        assert_eq!(coordinator.current_identity(), None);
    }

    #[tokio::test]
    async fn a_stale_generation_guard_never_rebinds_over_a_newer_source() {
        // Direct proof of the exact mechanism that protects the "manual replacement beats late
        // recovery" race (RULE 9's second race): `apply_source`'s `expected_generation` guard is
        // checked atomically under `switch_lock` — a call carrying a now-superseded generation
        // must return `false` and must never touch `current_identity`.
        let (coordinator, tracker, resolver) = make_coordinator(999);
        resolver.set(42, window_source(42, 100));
        coordinator.start().await;
        tracker.publish(Some(app(42)));
        wait_until(|| coordinator.current_generation() == 1).await;
        let stale_generation = coordinator.current_generation();

        // Simulates a manual replacement having already happened in the meantime.
        tracker.publish(Some(app(77)));
        resolver.set(77, window_source(77, 200));
        wait_until(|| coordinator.current_generation() == 2).await;
        let current_identity_before = coordinator.current_identity();

        let stale_recovered = ResolvedCaptureSource {
            identity: CaptureSourceIdentity::Window { process_id: 42, window_id: 999 },
            source: CaptureSource::Window { window_id: 999, pid: 42, title: "t".into() },
        };
        let rebound = coordinator.apply_source(stale_recovered, SourceChangeOrigin::Pin, Some(stale_generation)).await;

        assert!(!rebound, "a stale-generation-guarded apply_source must refuse to rebind");
        assert_eq!(coordinator.current_identity(), current_identity_before, "the newer, genuinely current source must be completely untouched");
        assert_eq!(coordinator.current_generation(), 2, "the stale call must never bump the generation either");
    }

    #[tokio::test]
    async fn old_capture_generation_cannot_publish_after_recovery_rebinds() {
        let backend_script = vec![Ok(valid_raw_frame()), Err(CaptureError::SourceNotFound("window_id=100".into()))];
        let window_lister = FakeWindowLister::new(vec![]);
        let coordinator = make_recovery_coordinator(backend_script, window_lister.clone());
        let mut recovery_rx = coordinator.subscribe_recovery_events();
        coordinator.start().await;
        coordinator.pin_source(window_source(42, 100)).await;

        wait_for_recovery_event(&mut recovery_rx, |e| matches!(e, SourceRecoveryEvent::Started)).await;
        window_lister.set(vec![capturable_window(900, 42, "t")]);
        let event = tokio::time::timeout(Duration::from_secs(3), wait_for_recovery_event(&mut recovery_rx, |e| matches!(e, SourceRecoveryEvent::Rebound { .. })))
            .await
            .unwrap();
        let SourceRecoveryEvent::Rebound { new_generation } = event else { unreachable!() };

        // `CaptureManager` holds at most one `ActiveCapture` slot (see its own struct docs) —
        // starting the recovered source already fully stopped-and-joined the old generation's
        // loop before this rebind returned, so only the new generation's loop can possibly be
        // running or publishing now.
        wait_until(|| coordinator.screen_state.latest_stable_state().is_some_and(|s| s.capture_generation == new_generation)).await;
        let state = coordinator.screen_state.latest_stable_state().unwrap();
        assert_eq!(state.capture_generation, new_generation, "only the new generation's frames can reach screen-state processing");
        assert_ne!(state.capture_generation, 1, "the old (lost) generation must never publish again");

        coordinator.stop().await;
    }
}
