//! Native screen/window capture, kept deliberately separate from `platform` (macOS
//! Accessibility) and `guidance` (the Live Share orchestration loop) — see the Phase 2 report
//! for why these three stay independent subsystems. This module owns frame data end to end:
//! nothing here crosses Tauri IPC, and no image bytes are ever logged, encoded, or streamed to
//! the frontend. It exists to make the *latest* captured frame available to a future Rust-side
//! consumer (change detection, then eventually a vision provider) — not to produce video.
//!
//! `dead_code`/`unused_imports` are allowed crate-wide for this module. **Re-verified in
//! Phase 3, not just carried forward:** `screen_state`'s production code does now import and
//! use `CapturedFrame`/`CaptureSource`/`PixelFormat` textually (see `screen_state::detector`
//! and `screen_state::signature`), but that code is itself not yet called from anywhere live —
//! no Tauri command or app-state wiring constructs a `ScreenStateDetector`/`CaptureManager`
//! together, so rustc's reachability-based dead-code analysis still (correctly) reports every
//! item here as unreached: usage inside code that is itself never invoked from a real entry
//! point doesn't count as "live" usage. Confirmed empirically before writing this comment by
//! temporarily removing this allow and rebuilding — the warning set was unchanged in kind, only
//! larger (adding `screen_state`'s own equally-unreached items). The allow stays exactly as
//! broad as it was in Phase 2, for the same reason: both modules await the same future
//! consumer (an orchestrator that actually starts a capture+detector pair). See the Phase 3
//! report §30 for the full before/after warning-count evidence.
#![allow(dead_code, unused_imports)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{watch, Mutex as AsyncMutex};

#[cfg(target_os = "macos")]
mod macos;
pub mod picker;
#[cfg(not(target_os = "macos"))]
mod windows;

#[cfg(target_os = "macos")]
pub use macos::{list_capturable_windows, request_screen_capture_permission, screen_capture_permission_granted, CapturableWindow, MacosCaptureBackend};
#[cfg(not(target_os = "macos"))]
pub use windows::{list_capturable_windows, request_screen_capture_permission, screen_capture_permission_granted, CapturableWindow, WindowsCaptureBackend};

/// The real `CaptureBackend` for whatever platform this binary is built for — kept here (behind
/// one narrow `cfg` split) so callers composing a real `CaptureManager` (see
/// `live_share::runtime`/`lib.rs`'s Tauri `setup`) never need their own platform `cfg` blocks.
pub fn default_backend() -> Arc<dyn CaptureBackend> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(MacosCaptureBackend)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Arc::new(WindowsCaptureBackend)
    }
}

/// How long `stop`/`start` will wait for a cancelled capture task to actually exit before
/// aborting it outright — the same bounded-shutdown pattern `guidance::GuidanceRegistry` uses.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// What to capture. Deliberately independent of `platform::GuidableWindow` (the Accessibility
/// layer's window model) — capture needs a native `CGWindowID`, which the AX subsystem never
/// reads, and unifying the two would couple Accessibility and capture together (see the module
/// docs above). `pid` here matches whatever type the native capture API itself returns (`u32`
/// on macOS via `xcap`), which does not need to match `GuidableWindow.pid`'s `i32` — these are
/// two independently-sourced values from two different native APIs, not the same identity.
///
/// Not `Serialize` — nothing in Phase 2 sends a `CaptureSource` across Tauri IPC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureSource {
    Window { window_id: u32, pid: u32, title: String },
    Display { display_id: u32 },
}

/// Pixel format a captured frame's `data` is laid out in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// What every backend in this codebase actually produces today (macOS, via `xcap`, which
    /// itself converts CoreGraphics' native BGRA byte order to RGBA before returning — see
    /// `macos::raw_frame_from_rgba_image`). Byte order per pixel: `[R, G, B, A]`.
    Rgba8,
    /// Not produced by any backend in this codebase yet — kept here because a future
    /// ScreenCaptureKit-based backend would natively emit this format (`IOSurface`/
    /// `CVPixelBuffer` frames from `SCStream` are typically BGRA), so the type doesn't need a
    /// breaking change when that backend is added. Byte order per pixel: `[B, G, R, A]`.
    Bgra8,
}

impl PixelFormat {
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            PixelFormat::Rgba8 | PixelFormat::Bgra8 => 4,
        }
    }
}

/// Unvalidated output of one native capture call — a backend's job ends here; validation,
/// sequencing, and timestamping happen uniformly afterward in `CapturedFrame::new`, regardless
/// of which backend produced the data.
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub bytes_per_row: usize,
    pub pixel_format: PixelFormat,
    pub data: Vec<u8>,
}

/// A validated, sequenced, immutable captured frame.
///
/// Coordinate space note (see the Phase 2 report, "AX vs Capture Coordinate Spaces"):
/// `width`/`height` are the actual captured **pixel** buffer dimensions, which on a Retina
/// display are *larger* than the logical-point dimensions `platform::BoundingBox` reports for
/// the same screen region. This mismatch is not resolved here — that's a future coordinate
/// mapper's job.
///
/// `data` is `Arc<Vec<u8>>`, not `Arc<[u8]>`: converting an owned `Vec<u8>` into `Arc<[u8]>`
/// requires a fresh allocation and a full copy of the pixel bytes (the two types have
/// different internal layouts), whereas `Arc::new(vec)` only moves the `Vec`'s small
/// (ptr, len, cap) header into the `Arc`'s allocation — the pixel bytes themselves are never
/// copied again after the backend produced them. `Arc::clone` on a `CapturedFrame` (or on this
/// field) is therefore a cheap refcount bump, never a pixel copy.
pub struct CapturedFrame {
    /// Monotonically increasing for the lifetime of the `CaptureManager` that produced it —
    /// never reset by a source change, only by the manager itself being dropped and recreated.
    pub sequence: u64,
    /// `Instant`, not `SystemTime`/an ISO string: frames never cross IPC or get persisted in
    /// this phase, and every real use (staleness/ordering checks by a future consumer) only
    /// needs monotonic relative timing, which `Instant` gives for free without the cost of
    /// formatting a timestamp on every capture tick.
    pub captured_at: Instant,
    pub width: u32,
    pub height: u32,
    pub bytes_per_row: usize,
    pub pixel_format: PixelFormat,
    pub data: Arc<Vec<u8>>,
    pub source: CaptureSource,
}

impl CapturedFrame {
    fn new(sequence: u64, raw: RawFrame, source: CaptureSource) -> Result<Self, CaptureError> {
        validate_frame(raw.width, raw.height, raw.bytes_per_row, raw.pixel_format, raw.data.len())?;
        Ok(Self {
            sequence,
            captured_at: Instant::now(),
            width: raw.width,
            height: raw.height,
            bytes_per_row: raw.bytes_per_row,
            pixel_format: raw.pixel_format,
            data: Arc::new(raw.data),
            source,
        })
    }
}

/// Rejects a frame whose declared geometry can't actually be backed by its buffer. Every check
/// uses checked arithmetic — a corrupt/adversarial `bytes_per_row` or `width`/`height` from a
/// native API must produce a typed error, never a panic or a silent out-of-bounds read by a
/// future consumer that trusts these fields.
fn validate_frame(width: u32, height: u32, bytes_per_row: usize, pixel_format: PixelFormat, data_len: usize) -> Result<(), CaptureError> {
    if width == 0 {
        return Err(CaptureError::InvalidFrame("width is 0".into()));
    }
    if height == 0 {
        return Err(CaptureError::InvalidFrame("height is 0".into()));
    }
    if data_len == 0 {
        return Err(CaptureError::InvalidFrame("frame buffer is empty".into()));
    }

    let min_row_bytes = (width as usize)
        .checked_mul(pixel_format.bytes_per_pixel())
        .ok_or_else(|| CaptureError::InvalidFrame("width * bytes_per_pixel overflowed".into()))?;
    if bytes_per_row < min_row_bytes {
        return Err(CaptureError::InvalidFrame(format!(
            "bytes_per_row ({bytes_per_row}) is smaller than width * bytes_per_pixel ({min_row_bytes})"
        )));
    }

    let required_len = (height as usize)
        .checked_mul(bytes_per_row)
        .ok_or_else(|| CaptureError::InvalidFrame("height * bytes_per_row overflowed".into()))?;
    if data_len < required_len {
        return Err(CaptureError::InvalidFrame(format!(
            "frame buffer too small: have {data_len} bytes, need at least {required_len} (height * bytes_per_row)"
        )));
    }

    Ok(())
}

/// Distinguishes the failure classes a future consumer actually needs to react to differently
/// — permission UX, "the window/display is gone, stop trying," a transient native-call
/// failure worth retrying, versus data that came back but doesn't validate.
#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("Screen Recording permission not granted.")]
    PermissionDenied,
    #[error("Capture source not found: {0}")]
    SourceNotFound(String),
    #[error("Capture source is currently unavailable: {0}")]
    SourceUnavailable(String),
    #[error("Native capture call failed: {0}")]
    CaptureFailed(String),
    #[error("Captured frame failed validation: {0}")]
    InvalidFrame(String),
    #[error("Not supported: {0}")]
    Unsupported(String),
    #[error("Invalid capture configuration: {0}")]
    InvalidConfig(String),
}

/// Phase 9F.S3: a coarse, `Copy`, metadata-only classification of *why* a capture loop
/// self-terminated — carried alongside [`CaptureRunState::Finished`] so an external lifecycle
/// recovery owner (`live_share::CaptureSourceCoordinator`) can make a typed, principled
/// recoverable-vs-terminal decision instead of re-inspecting a `CaptureError`'s string payload
/// (which may embed a raw `window_id` — fine to log, but not something a classifier should ever
/// need to parse). Deliberately mirrors only the variants recovery actually needs to
/// distinguish, not `CaptureError`'s full shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureLossReason {
    SourceNotFound,
    SourceUnavailable,
    PermissionDenied,
    Other,
}

impl CaptureLossReason {
    pub fn label(self) -> &'static str {
        match self {
            CaptureLossReason::SourceNotFound => "source_not_found",
            CaptureLossReason::SourceUnavailable => "source_unavailable",
            CaptureLossReason::PermissionDenied => "permission_denied",
            CaptureLossReason::Other => "other",
        }
    }
}

impl From<&CaptureError> for CaptureLossReason {
    fn from(e: &CaptureError) -> Self {
        match e {
            CaptureError::SourceNotFound(_) => CaptureLossReason::SourceNotFound,
            CaptureError::SourceUnavailable(_) => CaptureLossReason::SourceUnavailable,
            CaptureError::PermissionDenied => CaptureLossReason::PermissionDenied,
            CaptureError::CaptureFailed(_) | CaptureError::InvalidFrame(_) | CaptureError::Unsupported(_) | CaptureError::InvalidConfig(_) => {
                CaptureLossReason::Other
            }
        }
    }
}

/// Phase 9F.S3: the capture loop's own terminal state, published exactly once per loop exit (any
/// reason — explicit `stop()`/replacement, or self-termination) so an external watcher can react
/// event-driven instead of polling [`CaptureManager::is_active`]. `Finished(None)` means an
/// ordinary, requested stop (nothing to recover); `Finished(Some(reason))` means the loop gave up
/// on its own, mid-session, against a source nobody asked it to stop observing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureRunState {
    Running,
    Finished(Option<CaptureLossReason>),
}

/// Isolates the native pixel-capture call from session/lifecycle management (`CaptureManager`),
/// so the manager's start/stop/replace/loop logic is unit-testable with a fake backend instead
/// of requiring live macOS APIs and Screen Recording permission for every test run. One trait
/// is enough here — no factory/registry/strategy-resolver layer on top of it.
pub trait CaptureBackend: Send + Sync {
    fn capture(&self, source: &CaptureSource) -> Result<RawFrame, CaptureError>;
}

/// Bounded capture-loop configuration. Deliberately minimal — no encoding, threshold, or
/// AI-related settings belong here (those are later phases).
#[derive(Debug, Clone, Copy)]
pub struct CaptureConfig {
    interval: Duration,
}

impl CaptureConfig {
    /// Below this, a misconfigured interval becomes a busy loop; 100ms (10Hz) is already far
    /// above the frequency this loop is meant to run at (see `DEFAULT_INTERVAL`) and is
    /// rejected only to guard against an accidental zero/near-zero duration, not because 10Hz
    /// is itself a sane target.
    pub const MIN_INTERVAL: Duration = Duration::from_millis(100);
    /// ~2 captures/second. This loop feeds a future change detector, not video playback — the
    /// product requirement is "low CPU/memory pressure," and every capture is a real native
    /// window/display read plus at least one full-frame memory copy (see the report's memory
    /// section), so this stays low by default rather than matching a UI refresh rate.
    pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(500);

    pub fn new(interval: Duration) -> Result<Self, CaptureError> {
        if interval < Self::MIN_INTERVAL {
            return Err(CaptureError::InvalidConfig(format!("interval {interval:?} is below the minimum {:?}", Self::MIN_INTERVAL)));
        }
        Ok(Self { interval })
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self { interval: Self::DEFAULT_INTERVAL }
    }
}

/// The currently-running capture loop plus what's needed to deterministically tear it down —
/// mirrors `guidance::GuidanceRegistry`'s `ActiveGuidance`/session pairing.
struct ActiveCapture {
    source: CaptureSource,
    stop_flag: Arc<AtomicBool>,
    /// Set by the loop itself, right before it returns, for *any* exit reason (external stop
    /// request or self-termination on `SourceNotFound`/`SourceUnavailable`) — lets
    /// `CaptureManager::is_active` report the real state even when the loop stopped itself
    /// rather than being asked to.
    finished: Arc<AtomicBool>,
    handle: tauri::async_runtime::JoinHandle<()>,
}

/// Owns at most one active capture loop and the latest published frame.
///
/// `inner` is a `tokio::sync::Mutex`, not `std::sync::Mutex`, for the same reason
/// `GuidanceRegistry` uses one: replacing the active capture has to hold the lock across the
/// `.await` that cancels-and-joins the previous loop, so two near-simultaneous `start` calls
/// can't both see "nothing active" and both install an untracked loop. Holding a
/// `tokio::sync::Mutex` across an `.await` doesn't block an OS thread — that's its purpose.
pub struct CaptureManager {
    backend: Arc<dyn CaptureBackend>,
    inner: AsyncMutex<Option<ActiveCapture>>,
    sequence: Arc<AtomicU64>,
    frame_tx: watch::Sender<Option<Arc<CapturedFrame>>>,
    frame_rx: watch::Receiver<Option<Arc<CapturedFrame>>>,
    /// Phase 9F.S3: published exactly once by the loop itself right before it returns, for
    /// *every* exit path (see `CaptureRunState`'s docs). `start()` resets this to `Running`
    /// before spawning a fresh loop, so a subscriber that outlives several start/stop cycles
    /// always sees each cycle's own transition, never a stale `Finished` value left over from a
    /// previous loop.
    run_state_tx: watch::Sender<CaptureRunState>,
    run_state_rx: watch::Receiver<CaptureRunState>,
}

impl CaptureManager {
    pub fn new(backend: Arc<dyn CaptureBackend>) -> Self {
        let (frame_tx, frame_rx) = watch::channel(None);
        let (run_state_tx, run_state_rx) = watch::channel(CaptureRunState::Finished(None));
        Self { backend, inner: AsyncMutex::new(None), sequence: Arc::new(AtomicU64::new(0)), frame_tx, frame_rx, run_state_tx, run_state_rx }
    }

    /// The most recently published frame, if any — a cheap `Arc` clone (refcount bump), never
    /// a pixel copy. This is the *only* way a consumer reads frame data: there is no queue to
    /// drain, so a slow consumer holding an old `Arc<CapturedFrame>` never blocks or grows
    /// capture's own memory — the store always holds at most one frame (see the report,
    /// "Latest-Frame Store").
    pub fn latest_frame(&self) -> Option<Arc<CapturedFrame>> {
        self.frame_rx.borrow().clone()
    }

    /// A cloned `watch::Receiver` for a future consumer that wants to `.changed().await` on new
    /// frames rather than polling `latest_frame()` — free to provide since `watch::Receiver` is
    /// designed to be cloned cheaply, and costs nothing while unused.
    pub fn subscribe(&self) -> watch::Receiver<Option<Arc<CapturedFrame>>> {
        self.frame_rx.clone()
    }

    /// Phase 9F.S3: event-driven subscription to the capture loop's own terminal state — see
    /// `CaptureRunState`'s docs. A fresh subscriber's first `changed()` observes whatever the
    /// *current* loop (if any) is doing at subscribe time (standard `watch` semantics), then
    /// wakes on every subsequent transition.
    pub fn subscribe_run_state(&self) -> watch::Receiver<CaptureRunState> {
        self.run_state_rx.clone()
    }

    /// Whether a capture loop is currently actually running — distinct from "was `start` called
    /// and never explicitly `stop`ped," since the loop can self-terminate (source disappeared)
    /// without anyone calling `stop`.
    pub async fn is_active(&self) -> bool {
        match self.inner.lock().await.as_ref() {
            Some(active) => !active.finished.load(Ordering::SeqCst),
            None => false,
        }
    }

    /// The source of the most recently started capture, regardless of whether that loop is
    /// still running — useful for "what was I even capturing" diagnostics after the loop has
    /// self-terminated but before anyone has called `start`/`stop` again.
    pub async fn current_source(&self) -> Option<CaptureSource> {
        self.inner.lock().await.as_ref().map(|a| a.source.clone())
    }

    /// Stops whatever capture loop is active (if any) and waits for its task to actually exit
    /// before returning. Safe to call repeatedly, including when nothing is active.
    pub async fn stop(&self) {
        let mut guard = self.inner.lock().await;
        if let Some(active) = guard.take() {
            stop_and_join(active).await;
        }
    }

    /// Atomically stops any currently active capture and starts a new one for `source`. The
    /// whole sequence runs under one lock acquisition — see the struct docs on why that closes
    /// the "two concurrent `start` calls" race the same way `GuidanceRegistry::replace` does.
    pub async fn start(&self, source: CaptureSource, config: CaptureConfig) {
        let mut guard = self.inner.lock().await;
        if let Some(active) = guard.take() {
            stop_and_join(active).await;
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let backend = self.backend.clone();
        let sequence = self.sequence.clone();
        let frame_tx = self.frame_tx.clone();
        let loop_source = source.clone();
        let loop_stop_flag = stop_flag.clone();
        let loop_finished = finished.clone();
        // Reset *before* spawning: a subscriber that grabbed a receiver during a previous
        // loop's lifetime must see this new loop as genuinely `Running`, never a stale
        // `Finished` value the old loop published on its way out.
        let _ = self.run_state_tx.send(CaptureRunState::Running);
        let run_state_tx = self.run_state_tx.clone();

        let handle = tauri::async_runtime::spawn(run_capture_loop(backend, loop_source, config.interval(), sequence, frame_tx, loop_stop_flag, loop_finished, run_state_tx));

        *guard = Some(ActiveCapture { source, stop_flag, finished, handle });
    }
}

async fn stop_and_join(active: ActiveCapture) {
    active.stop_flag.store(true, Ordering::SeqCst);
    let mut handle = active.handle;
    tokio::select! {
        res = &mut handle => {
            match res {
                Ok(()) => eprintln!("capture task exited"),
                Err(e) => eprintln!("capture task join error: {e}"),
            }
        }
        _ = tokio::time::sleep(STOP_TIMEOUT) => {
            handle.abort();
            eprintln!("capture task stop timed out after {STOP_TIMEOUT:?}, aborted");
        }
    }
}

/// One-shot capture: runs the backend's (blocking, native) capture call on a blocking thread
/// pool thread via `spawn_blocking` — window/display capture is a real OS call that can take
/// tens of milliseconds, which would otherwise stall a Tokio worker thread shared with
/// everything else (the guidance loop's Ollama calls, voice transcription tasks, etc.) running
/// on the same runtime.
async fn capture_once(backend: &Arc<dyn CaptureBackend>, source: CaptureSource, sequence: &Arc<AtomicU64>) -> Result<CapturedFrame, CaptureError> {
    let backend = backend.clone();
    let capture_source = source.clone();
    let raw = tokio::task::spawn_blocking(move || backend.capture(&capture_source))
        .await
        .map_err(|e| CaptureError::CaptureFailed(format!("capture task panicked: {e}")))??;

    let seq = sequence.fetch_add(1, Ordering::SeqCst) + 1;
    CapturedFrame::new(seq, raw, source)
}

/// Runs until `stop_flag` is set or the source disappears. Per-iteration work: one native
/// capture call (off the async runtime thread, see `capture_once`) and one `watch::send` (no
/// allocation — just publishes the new `Arc`, dropping the old one if nothing else still holds
/// it). A `SourceNotFound`/`SourceUnavailable` result ends the loop rather than retrying
/// forever against a window/display that is never coming back; any other `CaptureError` is
/// logged and the loop tries again next tick, the same "skip this tick, don't tear down the
/// whole session over one bad read" behavior `guidance::run_guidance_loop` uses for a malformed
/// LLM response.
async fn run_capture_loop(
    backend: Arc<dyn CaptureBackend>,
    source: CaptureSource,
    interval: Duration,
    sequence: Arc<AtomicU64>,
    frame_tx: watch::Sender<Option<Arc<CapturedFrame>>>,
    stop_flag: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    run_state_tx: watch::Sender<CaptureRunState>,
) {
    // Phase 9F.S3: the reason this loop exits, if it's the loop's own doing rather than an
    // external `stop_flag` request — published once, at the very end, alongside `finished`.
    // Control flow is otherwise byte-identical to the pre-S3 loop: still exactly one break on
    // `SourceNotFound`/`SourceUnavailable`, still the same unconditional per-tick retry for
    // every other `CaptureError` — S3 adds a recovery *reaction* to this exact, unchanged
    // exit condition, not a new exit condition.
    let mut exit_reason: Option<CaptureLossReason> = None;
    while !stop_flag.load(Ordering::SeqCst) {
        match capture_once(&backend, source.clone(), &sequence).await {
            Ok(frame) => {
                let _ = frame_tx.send(Some(Arc::new(frame)));
            }
            Err(e @ (CaptureError::SourceNotFound(_) | CaptureError::SourceUnavailable(_))) => {
                eprintln!("capture source disappeared, stopping capture loop: {e}");
                exit_reason = Some(CaptureLossReason::from(&e));
                break;
            }
            Err(e) => {
                eprintln!("capture failed, will retry next tick: {e}");
            }
        }

        if stop_flag.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(interval).await;
    }
    finished.store(true, Ordering::SeqCst);
    let _ = run_state_tx.send(CaptureRunState::Finished(exit_reason));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;

    fn valid_raw_frame() -> RawFrame {
        RawFrame { width: 2, height: 2, bytes_per_row: 8, pixel_format: PixelFormat::Bgra8, data: vec![0u8; 16] }
    }

    fn test_source() -> CaptureSource {
        CaptureSource::Display { display_id: 1 }
    }

    // ---- Test 1-6: CapturedFrame validation ----

    #[test]
    fn valid_frame_is_accepted() {
        let frame = CapturedFrame::new(1, valid_raw_frame(), test_source());
        assert!(frame.is_ok());
    }

    #[test]
    fn zero_width_is_rejected() {
        let raw = RawFrame { width: 0, ..valid_raw_frame() };
        assert!(matches!(CapturedFrame::new(1, raw, test_source()), Err(CaptureError::InvalidFrame(_))));
    }

    #[test]
    fn zero_height_is_rejected() {
        let raw = RawFrame { height: 0, ..valid_raw_frame() };
        assert!(matches!(CapturedFrame::new(1, raw, test_source()), Err(CaptureError::InvalidFrame(_))));
    }

    #[test]
    fn empty_buffer_is_rejected() {
        let raw = RawFrame { data: vec![], ..valid_raw_frame() };
        assert!(matches!(CapturedFrame::new(1, raw, test_source()), Err(CaptureError::InvalidFrame(_))));
    }

    #[test]
    fn invalid_row_stride_is_rejected() {
        // width=10, BGRA8 => each row needs >= 40 bytes; 20 is not enough.
        let raw = RawFrame { width: 10, height: 1, bytes_per_row: 20, pixel_format: PixelFormat::Bgra8, data: vec![0u8; 20] };
        assert!(matches!(CapturedFrame::new(1, raw, test_source()), Err(CaptureError::InvalidFrame(_))));
    }

    #[test]
    fn insufficient_buffer_is_rejected() {
        // height * bytes_per_row (2*8=16) > data.len() (10).
        let raw = RawFrame { width: 2, height: 2, bytes_per_row: 8, pixel_format: PixelFormat::Bgra8, data: vec![0u8; 10] };
        assert!(matches!(CapturedFrame::new(1, raw, test_source()), Err(CaptureError::InvalidFrame(_))));
    }

    // ---- Test 7-8: latest-frame store / ownership semantics ----

    #[tokio::test]
    async fn latest_frame_replaces_previous_frame() {
        let manager = CaptureManager::new(Arc::new(FakeBackend::always(valid_raw_frame())));
        manager.start(test_source(), CaptureConfig::default()).await;

        // Let the loop publish at least two frames without depending on real timing —
        // poll latest_frame() until sequence 2 shows up, bounded so a real bug can't hang tests.
        wait_until(|| async { manager.latest_frame().map(|f| f.sequence) == Some(1) }).await;
        wait_until(|| async { manager.latest_frame().map(|f| f.sequence).unwrap_or(0) >= 2 }).await;

        manager.stop().await;
        let latest = manager.latest_frame().unwrap();
        assert!(latest.sequence >= 2, "store must hold the latest sequence, not an earlier one");
    }

    #[tokio::test]
    async fn arc_clone_does_not_copy_pixel_data() {
        let manager = CaptureManager::new(Arc::new(FakeBackend::always(valid_raw_frame())));
        manager.start(test_source(), CaptureConfig::default()).await;
        wait_until(|| async { manager.latest_frame().is_some() }).await;
        manager.stop().await;

        let frame_a = manager.latest_frame().unwrap();
        let frame_b = manager.latest_frame().unwrap();
        // Same CapturedFrame Arc, and its pixel buffer Arc, must be the exact same allocation —
        // cloning never duplicates the bytes.
        assert!(Arc::ptr_eq(&frame_a, &frame_b));
        assert!(Arc::ptr_eq(&frame_a.data, &frame_b.data));
    }

    // ---- Test 9: config validation ----

    #[test]
    fn capture_config_rejects_interval_below_minimum() {
        assert!(CaptureConfig::new(Duration::from_millis(1)).is_err());
        assert!(CaptureConfig::new(Duration::ZERO).is_err());
        assert!(CaptureConfig::new(CaptureConfig::MIN_INTERVAL).is_ok());
    }

    // ---- Test 10: stop idempotent ----

    #[tokio::test]
    async fn stop_is_idempotent_when_nothing_is_active() {
        let manager = CaptureManager::new(Arc::new(FakeBackend::always(valid_raw_frame())));
        manager.stop().await;
        manager.stop().await;
        manager.stop().await;
        assert!(!manager.is_active().await);
    }

    // ---- Test 11: start -> stop -> start ----

    #[tokio::test]
    async fn start_stop_start_is_deterministic() {
        let manager = CaptureManager::new(Arc::new(FakeBackend::always(valid_raw_frame())));

        manager.start(CaptureSource::Display { display_id: 1 }, CaptureConfig::default()).await;
        assert!(manager.is_active().await);
        assert_eq!(manager.current_source().await, Some(CaptureSource::Display { display_id: 1 }));

        manager.stop().await;
        assert!(!manager.is_active().await);

        manager.start(CaptureSource::Display { display_id: 2 }, CaptureConfig::default()).await;
        assert!(manager.is_active().await);
        assert_eq!(manager.current_source().await, Some(CaptureSource::Display { display_id: 2 }));
    }

    // ---- Test 12: starting new capture replaces old ----

    #[tokio::test]
    async fn starting_new_capture_replaces_and_joins_previous() {
        let manager = CaptureManager::new(Arc::new(FakeBackend::always(valid_raw_frame())));
        manager.start(CaptureSource::Display { display_id: 1 }, CaptureConfig::default()).await;
        wait_until(|| async { manager.current_source().await == Some(CaptureSource::Display { display_id: 1 }) }).await;

        manager.start(CaptureSource::Display { display_id: 2 }, CaptureConfig::default()).await;

        // start() awaits the previous loop's exit before returning, so only display 2's loop
        // can possibly be running now.
        assert!(manager.is_active().await);
        assert_eq!(manager.current_source().await, Some(CaptureSource::Display { display_id: 2 }));
    }

    // ---- Test 13: sequence monotonically increases ----

    #[tokio::test]
    async fn sequence_monotonically_increases() {
        let manager = CaptureManager::new(Arc::new(FakeBackend::always(valid_raw_frame())));
        manager.start(test_source(), CaptureConfig::default()).await;

        wait_until(|| async { manager.latest_frame().map(|f| f.sequence).unwrap_or(0) >= 3 }).await;
        manager.stop().await;

        let last = manager.latest_frame().unwrap().sequence;
        assert!(last >= 3);
        // A second manager starts its own counter at 1 — sequences are per-manager, not global.
        let manager2 = CaptureManager::new(Arc::new(FakeBackend::always(valid_raw_frame())));
        manager2.start(test_source(), CaptureConfig::default()).await;
        wait_until(|| async { manager2.latest_frame().is_some() }).await;
        manager2.stop().await;
        assert_eq!(manager2.latest_frame().unwrap().sequence, 1);
    }

    // ---- Test 14: source disappearance stops cleanly ----

    #[tokio::test]
    async fn source_disappearance_stops_the_loop_without_a_panic() {
        let backend = FakeBackend::sequence(vec![
            Ok(valid_raw_frame()),
            Ok(valid_raw_frame()),
            Err(CaptureError::SourceNotFound("window closed".into())),
        ]);
        let manager = CaptureManager::new(Arc::new(backend));
        manager.start(test_source(), CaptureConfig::new(Duration::from_millis(100)).unwrap()).await;

        wait_until(|| async { !manager.is_active().await }).await;

        // The loop stopped itself — is_active() reflects that even though nobody called stop().
        assert!(!manager.is_active().await);
        // current_source() still reports what it *was* capturing, for diagnostics.
        assert_eq!(manager.current_source().await, Some(test_source()));
        // stop() on an already-self-terminated loop must still be safe.
        manager.stop().await;
    }

    // ---- Phase 9F.S3: CaptureRunState / CaptureLossReason ----

    #[test]
    fn capture_loss_reason_classifies_every_capture_error_variant() {
        assert_eq!(CaptureLossReason::from(&CaptureError::SourceNotFound("x".into())), CaptureLossReason::SourceNotFound);
        assert_eq!(CaptureLossReason::from(&CaptureError::SourceUnavailable("x".into())), CaptureLossReason::SourceUnavailable);
        assert_eq!(CaptureLossReason::from(&CaptureError::PermissionDenied), CaptureLossReason::PermissionDenied);
        assert_eq!(CaptureLossReason::from(&CaptureError::CaptureFailed("x".into())), CaptureLossReason::Other);
        assert_eq!(CaptureLossReason::from(&CaptureError::InvalidFrame("x".into())), CaptureLossReason::Other);
        assert_eq!(CaptureLossReason::from(&CaptureError::Unsupported("x".into())), CaptureLossReason::Other);
        assert_eq!(CaptureLossReason::from(&CaptureError::InvalidConfig("x".into())), CaptureLossReason::Other);
    }

    #[tokio::test]
    async fn self_termination_publishes_finished_with_the_causing_reason() {
        let backend = FakeBackend::sequence(vec![Ok(valid_raw_frame()), Err(CaptureError::SourceNotFound("window_id=1".into()))]);
        let manager = CaptureManager::new(Arc::new(backend));
        let mut run_state_rx = manager.subscribe_run_state();
        manager.start(test_source(), CaptureConfig::new(Duration::from_millis(100)).unwrap()).await;

        loop {
            run_state_rx.changed().await.unwrap();
            if let CaptureRunState::Finished(reason) = *run_state_rx.borrow() {
                assert_eq!(reason, Some(CaptureLossReason::SourceNotFound));
                break;
            }
        }
        manager.stop().await;
    }

    #[tokio::test]
    async fn explicit_stop_publishes_finished_with_no_reason() {
        let manager = CaptureManager::new(Arc::new(FakeBackend::always(valid_raw_frame())));
        manager.start(test_source(), CaptureConfig::default()).await;
        wait_until(|| async { manager.latest_frame().is_some() }).await;

        let mut run_state_rx = manager.subscribe_run_state();
        manager.stop().await;

        run_state_rx.changed().await.unwrap();
        assert_eq!(*run_state_rx.borrow(), CaptureRunState::Finished(None), "an explicit stop must never be misreported as a recoverable loss");
    }

    #[tokio::test]
    async fn a_fresh_loop_publishes_running_not_a_stale_finished_value() {
        let backend = FakeBackend::sequence(vec![Ok(valid_raw_frame()), Err(CaptureError::SourceNotFound("gone".into()))]);
        let manager = CaptureManager::new(Arc::new(backend));
        manager.start(test_source(), CaptureConfig::new(Duration::from_millis(100)).unwrap()).await;
        wait_until(|| async { !manager.is_active().await }).await; // first loop self-terminated

        // A subscriber that only starts watching *after* the first loop already finished must
        // still correctly observe the second loop's `Running` state, not the stale `Finished`
        // the first loop published.
        manager.start(test_source(), CaptureConfig::default()).await;
        let run_state_rx = manager.subscribe_run_state();
        assert_eq!(*run_state_rx.borrow(), CaptureRunState::Running);
        manager.stop().await;
    }

    // ---- Test 15: no unbounded frame queue ----

    #[tokio::test]
    async fn store_retains_only_the_latest_frame_even_under_many_publishes() {
        let manager = CaptureManager::new(Arc::new(FakeBackend::always(valid_raw_frame())));
        manager.start(test_source(), CaptureConfig::new(Duration::from_millis(100)).unwrap()).await;

        // Never consume in between — if the store queued frames instead of overwriting, a
        // consumer would eventually see sequence 1; latest-frame semantics means it never can.
        wait_until(|| async { manager.latest_frame().map(|f| f.sequence).unwrap_or(0) >= 5 }).await;
        manager.stop().await;

        // A `watch` channel structurally cannot hold more than its single current value plus
        // whatever a receiver has already cloned out — there is no queue to inspect, which is
        // exactly the invariant this test is asserting on the public API surface: the *only*
        // way to read a frame is `latest_frame()`, and it never returns anything superseded.
        let latest = manager.latest_frame().unwrap();
        assert!(latest.sequence >= 5);
    }

    // ---- test doubles ----

    struct FakeBackend {
        responses: StdMutex<VecDeque<Result<RawFrame, CaptureError>>>,
    }

    impl FakeBackend {
        fn always(frame: RawFrame) -> Self {
            Self { responses: StdMutex::new(VecDeque::from([Ok(frame)])) }
        }

        fn sequence(responses: Vec<Result<RawFrame, CaptureError>>) -> Self {
            Self { responses: StdMutex::new(responses.into()) }
        }
    }

    impl CaptureBackend for FakeBackend {
        fn capture(&self, _source: &CaptureSource) -> Result<RawFrame, CaptureError> {
            let mut q = self.responses.lock().unwrap();
            if q.len() > 1 {
                q.pop_front().unwrap()
            } else {
                // Repeat the last (or only) queued response forever, so `always()` and the
                // tail of `sequence()` both behave as "keep producing this."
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

    /// Polls `cond` on a short interval until it's true, bounded so a real regression fails the
    /// test instead of hanging the suite.
    async fn wait_until<F, Fut>(mut cond: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        for _ in 0..200 {
            if cond().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition did not become true within the test timeout");
    }
}
