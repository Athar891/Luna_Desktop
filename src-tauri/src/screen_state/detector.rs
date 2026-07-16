use super::signature::{difference_score, generate_signature, FrameSignature};
use super::{ScreenStateConfig, ScreenStateError};
use crate::capture::{CapturedFrame, CaptureSource};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// How long `stop`/`start` will wait for a cancelled detector task to actually exit before
/// aborting it outright — the same bounded-shutdown pattern `guidance::GuidanceRegistry` and
/// `capture::CaptureManager` both use.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// A confirmed, published stable screen state.
///
/// `frame` retains the *exact* `Arc<CapturedFrame>` that most recently confirmed this stable
/// visual state — not a freshly-fetched "whatever's latest now" frame. This matters: if a future
/// `VisionProvider` instead asked `CaptureManager::latest_frame()` at the moment it started
/// analyzing, capture could have already moved on to a newer (possibly mid-transition again)
/// frame by then, analyzing the wrong screen state. Retaining the Arc directly here means the
/// event and its pixels are guaranteed to refer to the same screen state, permanently (as long as
/// the consumer holds this `StableScreenState`).
///
/// **`became_stable_at` vs `last_confirmed_at` (Phase 8B.2):** these answer two different
/// questions, and conflating them was the root cause of `stable_screen_timeout` firing on a
/// screen that was genuinely still unchanged. `became_stable_at` is a fixed historical fact —
/// exactly when this `state_id`'s stability window first completed — and never changes for the
/// lifetime of this `state_id`, matching `transition_started_at`'s own "historical timestamp"
/// semantics. `last_confirmed_at` is the freshness signal: the most recent time a *real captured
/// frame* re-confirmed the screen still looks like this state. A screen that never changes keeps
/// advancing `last_confirmed_at` on every confirming capture tick, forever, without ever
/// allocating a new `state_id` or moving `became_stable_at` — see `ScreenStateTracker::process`'s
/// `State::Stable` arm, the only place either field is ever set.
pub struct StableScreenState {
    /// Phase 9F.S1: the capture-source generation whose detector instance produced this state —
    /// stamped by `ScreenStateDetector::start`'s caller (`live_share::CaptureSourceCoordinator`
    /// in production), never inferred from `state_id`/`frame_sequence`/timestamps. `state_id` is
    /// only unique *within one detector generation* (`ScreenStateDetector::start` always
    /// constructs a fresh `ScreenStateTracker`, whose `state_id` sequence restarts at 1 — see
    /// `ScreenStateTracker::new`) — a consumer that needs to distinguish "the same screen genuinely
    /// changed under one continuously-running detector" from "the whole detector was torn down and
    /// rebuilt for an unrelated reason (e.g. the user switched apps)" must compare
    /// `(capture_generation, state_id)` together, never `state_id` alone. See
    /// `live_share::orchestrator::ObservationCurrency`, the one consumer of this field today.
    pub capture_generation: u64,
    pub state_id: u64,
    pub frame: Arc<CapturedFrame>,
    pub signature: Arc<FrameSignature>,
    pub became_stable_at: Instant,
    /// Freshness signal — see the struct docs above. Never advanced by a timer; only by a real
    /// confirming capture frame passing through `ScreenStateTracker::process`.
    pub last_confirmed_at: Instant,
    /// `None` only for the very first stable state a tracker ever reaches (nothing to
    /// transition *from*); `Some(instant)` for every subsequent one, marking when the screen
    /// left its previous stable state. Frozen for the lifetime of a `state_id`, exactly like
    /// `became_stable_at` — never touched by a reconfirmation.
    pub transition_started_at: Option<Instant>,
}

/// The tracker's current phase, exposed for diagnostics/tests. Internally, `Initial` and
/// `Transitioning` share one mechanism (see `ScreenStateTracker`'s docs) — this enum exists so
/// external code still gets the 3-phase view (`INITIAL`/`TRANSITIONING`/`STABLE`) the product
/// model calls for, without the internal state representation needing to duplicate that
/// mechanism across two variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectorPhase {
    Initial,
    Transitioning,
    Stable,
}

/// Internal state. `Settling` covers both "no baseline has ever been established" (the very
/// first frame(s), `transition_started_at: None`) and "actively watching for the screen to
/// stop changing after a real transition" (`transition_started_at: Some`) — see the Phase 3
/// report §14/§15 for why these were deliberately unified rather than kept as two separate
/// states that would otherwise need near-identical settling logic duplicated between them.
enum State {
    Uninitialized,
    Settling { last_signature: Arc<FrameSignature>, stable_since: Instant, transition_started_at: Option<Instant> },
    /// Carries the `state_id`/`became_stable_at`/`transition_started_at` this stable visual state
    /// was originally confirmed with (Phase 8B.2) — every subsequent reconfirming frame while in
    /// this variant republishes a refreshed `StableScreenState` with these three fields unchanged
    /// and only `last_confirmed_at`/`frame`/`signature` advancing. `signature` here is always the
    /// *original* confirmed baseline, deliberately never replaced by a newer frame's signature —
    /// comparing every reconfirmation against a fixed baseline (never a sliding "last frame")
    /// prevents slow, sub-threshold-per-tick drift from silently accumulating into a materially
    /// different screen that's never classified as a real transition.
    Stable { signature: Arc<FrameSignature>, state_id: u64, became_stable_at: Instant, transition_started_at: Option<Instant> },
}

/// The pure, synchronous change-detection/debounce/stability state machine. Deliberately has no
/// async, no I/O, and no wall-clock reads of its own — every `process` call takes `now`
/// explicitly, so tests can drive multi-second debounce/stability logic deterministically and
/// instantly using synthetic `Instant`s (`Instant::now() + Duration::from_millis(..)`) instead
/// of real `sleep`s.
pub struct ScreenStateTracker {
    config: ScreenStateConfig,
    state: State,
    current_source: Option<CaptureSource>,
    last_frame_size: Option<(u32, u32)>,
    last_processed_sequence: Option<u64>,
    next_state_id: u64,
}

impl ScreenStateTracker {
    pub fn new(config: ScreenStateConfig) -> Self {
        Self { config, state: State::Uninitialized, current_source: None, last_frame_size: None, last_processed_sequence: None, next_state_id: 0 }
    }

    pub fn phase(&self) -> DetectorPhase {
        match &self.state {
            State::Uninitialized => DetectorPhase::Initial,
            State::Settling { transition_started_at: None, .. } => DetectorPhase::Initial,
            State::Settling { transition_started_at: Some(_), .. } => DetectorPhase::Transitioning,
            State::Stable { .. } => DetectorPhase::Stable,
        }
    }

    /// Processes one newly-observed frame, returning `Some(StableScreenState)` on the tick a new
    /// stable state is first confirmed, **and again on every subsequent tick that reconfirms an
    /// already-stable screen is still unchanged** (Phase 8B.2 — see `StableScreenState`'s docs on
    /// `last_confirmed_at`). Returns `None` only for a duplicate/older sequence or a frame that is
    /// still mid-transition (settling, not yet stable for `minimum_stable_duration`).
    pub fn process(&mut self, frame: &Arc<CapturedFrame>, now: Instant) -> Result<Option<Arc<StableScreenState>>, ScreenStateError> {
        // Sequence guard: ignore duplicates and out-of-order-older frames outright, before
        // touching any other state. Sequence ordering is per-CaptureManager-lifetime (Phase 2);
        // this tracker trusts that ordering and never regresses on it.
        if let Some(last_seq) = self.last_processed_sequence {
            if frame.sequence <= last_seq {
                return Ok(None);
            }
        }
        self.last_processed_sequence = Some(frame.sequence);

        let source_changed = self.current_source.as_ref().is_some_and(|s| s != &frame.source);
        let dimension_changed = self.last_frame_size.is_some_and(|(w, h)| w != frame.width || h != frame.height);
        self.current_source = Some(frame.source.clone());
        self.last_frame_size = Some((frame.width, frame.height));

        let new_signature = Arc::new(generate_signature(frame, &self.config)?);
        let prior_state = std::mem::replace(&mut self.state, State::Uninitialized);

        // A source change discards ALL prior state — this frame is never compared against the
        // previous source's signature (a "Window A" -> "Window B" pixel difference is not a
        // meaningful visual transition of anything; it's an unrelated screen entirely). The new
        // source starts a completely fresh initial-stability cycle, identical in mechanism to
        // the very first frame this tracker ever saw.
        if source_changed {
            self.state = State::Settling { last_signature: new_signature, stable_since: now, transition_started_at: None };
            return Ok(None);
        }

        match prior_state {
            State::Uninitialized => {
                self.state = State::Settling { last_signature: new_signature, stable_since: now, transition_started_at: None };
                Ok(None)
            }
            State::Stable { signature: baseline, state_id, became_stable_at, transition_started_at } => {
                // A dimension change (window resize) always forces a transition, even if the
                // downsampled signature happens to look similar — a resize is a significant
                // layout change regardless of how the fixed-size signature reads it. Comparison is
                // always against the *original* baseline (never a sliding one) — see the `State`
                // enum's docs on why.
                let meaningfully_changed = dimension_changed || difference_score(&baseline, &new_signature)? >= self.config.change_threshold;
                if meaningfully_changed {
                    self.state = State::Settling { last_signature: new_signature, stable_since: now, transition_started_at: Some(now) };
                    Ok(None)
                } else {
                    // Reconfirmation (Phase 8B.2): a real capture frame just confirmed the screen
                    // still looks like this exact stable state. `state_id`/`became_stable_at`/
                    // `transition_started_at` are never touched — only `last_confirmed_at` (the
                    // freshness signal) and the published `frame`/its `signature` advance to this
                    // newest confirming frame. The tracker's own comparison baseline (`baseline`,
                    // carried forward unchanged into the new `State::Stable`) never drifts.
                    let refreshed = Arc::new(StableScreenState {
                        // Placeholder — this pure tracker has no generation concept of its own
                        // (see the struct's own docs); `run_detector_loop` unconditionally
                        // reconstructs every `StableScreenState` it publishes with the real,
                        // caller-supplied `capture_generation` before sending it, so this value is
                        // never observed by any consumer.
                        capture_generation: 0,
                        state_id,
                        frame: frame.clone(),
                        signature: new_signature,
                        became_stable_at,
                        last_confirmed_at: now,
                        transition_started_at,
                    });
                    self.state = State::Stable { signature: baseline, state_id, became_stable_at, transition_started_at };
                    Ok(Some(refreshed))
                }
            }
            State::Settling { last_signature, stable_since, transition_started_at } => {
                let similar_to_previous = !dimension_changed && difference_score(&last_signature, &new_signature)? < self.config.stable_threshold;
                if similar_to_previous {
                    let elapsed = now.saturating_duration_since(stable_since);
                    if elapsed >= self.config.minimum_stable_duration {
                        self.next_state_id += 1;
                        let state_id = self.next_state_id;
                        let stable_state = Arc::new(StableScreenState {
                            // Placeholder — see the other construction site's identical comment.
                            capture_generation: 0,
                            state_id,
                            frame: frame.clone(),
                            signature: new_signature.clone(),
                            became_stable_at: now,
                            last_confirmed_at: now,
                            transition_started_at,
                        });
                        self.state = State::Stable { signature: new_signature, state_id, became_stable_at: now, transition_started_at };
                        return Ok(Some(stable_state));
                    }
                    self.state = State::Settling { last_signature: new_signature, stable_since, transition_started_at };
                } else {
                    // Still changing (or a resize occurred mid-transition) — reset the
                    // stability clock, but keep the original transition_started_at so a
                    // consumer can still see how long the whole transition has been going on.
                    self.state = State::Settling { last_signature: new_signature, stable_since: now, transition_started_at: transition_started_at.or(Some(now)) };
                }
                Ok(None)
            }
        }
    }
}

/// The currently-running detector task plus what's needed to deterministically tear it down —
/// mirrors `capture::CaptureManager`'s `ActiveCapture`/`guidance::GuidanceRegistry`'s
/// `ActiveGuidance` pairing.
struct ActiveDetector {
    /// Unlike Phase 0/2's `Arc<AtomicBool>` stop flags (which work because those loops already
    /// have their own timer tick to periodically re-check one at), this loop is purely
    /// event-driven (it only wakes on `watch::Receiver::changed()`, with no natural timer of
    /// its own) — a `Notify` gives immediate, zero-polling cancellation instead of requiring an
    /// artificial periodic wake-up solely to re-check an `AtomicBool`. See the Phase 3 report
    /// §22 for the full reasoning.
    stop_notify: Arc<tokio::sync::Notify>,
    finished: Arc<AtomicBool>,
    handle: tauri::async_runtime::JoinHandle<()>,
}

/// Owns at most one active detector task and the latest published stable screen state.
///
/// `inner` is a `tokio::sync::Mutex`, not `std::sync::Mutex`, for the same reason
/// `GuidanceRegistry`/`CaptureManager` use one: replacing the active detector has to hold the
/// lock across the `.await` that cancels-and-joins the previous task.
pub struct ScreenStateDetector {
    inner: tokio::sync::Mutex<Option<ActiveDetector>>,
    stable_tx: watch::Sender<Option<Arc<StableScreenState>>>,
    stable_rx: watch::Receiver<Option<Arc<StableScreenState>>>,
}

impl ScreenStateDetector {
    pub fn new() -> Self {
        let (stable_tx, stable_rx) = watch::channel(None);
        Self { inner: tokio::sync::Mutex::new(None), stable_tx, stable_rx }
    }

    /// The most recently confirmed stable screen state, if any — a cheap `Arc` clone, never a
    /// pixel copy. There is no queue: a slow consumer holding an old `Arc<StableScreenState>`
    /// never blocks or grows this store's own memory (same `watch`-based latest-value semantics
    /// as `CaptureManager::latest_frame`).
    pub fn latest_stable_state(&self) -> Option<Arc<StableScreenState>> {
        self.stable_rx.borrow().clone()
    }

    /// A cloned `watch::Receiver` for a future orchestrator to `.changed().await` on rather than
    /// polling `latest_stable_state()`.
    pub fn subscribe(&self) -> watch::Receiver<Option<Arc<StableScreenState>>> {
        self.stable_rx.clone()
    }

    pub async fn is_active(&self) -> bool {
        match self.inner.lock().await.as_ref() {
            Some(active) => !active.finished.load(Ordering::SeqCst),
            None => false,
        }
    }

    /// Stops whatever detector task is active (if any) and waits for it to actually exit before
    /// returning. Safe to call repeatedly, including when nothing is active.
    pub async fn stop(&self) {
        let mut guard = self.inner.lock().await;
        if let Some(active) = guard.take() {
            stop_and_join(active).await;
            eprintln!("screen-state detector stopped");
        }
    }

    /// Atomically stops any currently active detector and starts a new one consuming `frame_rx`
    /// — the whole sequence runs under one lock acquisition, closing the same "two concurrent
    /// `start` calls" race `GuidanceRegistry`/`CaptureManager` close the same way.
    ///
    /// `capture_generation` (Phase 9F.S1): stamped verbatim onto every `StableScreenState` this
    /// detector instance ever publishes — the caller (in production,
    /// `live_share::CaptureSourceCoordinator`) is the sole source of truth for this identity; this
    /// detector never computes or increments it itself.
    pub async fn start(&self, frame_rx: watch::Receiver<Option<Arc<CapturedFrame>>>, config: ScreenStateConfig, capture_generation: u64) {
        let mut guard = self.inner.lock().await;
        if let Some(active) = guard.take() {
            stop_and_join(active).await;
        }

        let stop_notify = Arc::new(tokio::sync::Notify::new());
        let finished = Arc::new(AtomicBool::new(false));
        let stable_tx = self.stable_tx.clone();

        let handle = tauri::async_runtime::spawn(run_detector_loop(frame_rx, config, capture_generation, stable_tx, stop_notify.clone(), finished.clone()));
        eprintln!("screen-state detector started");

        *guard = Some(ActiveDetector { stop_notify, finished, handle });
    }
}

impl Default for ScreenStateDetector {
    fn default() -> Self {
        Self::new()
    }
}

async fn stop_and_join(active: ActiveDetector) {
    active.stop_notify.notify_one();
    let mut handle = active.handle;
    tokio::select! {
        res = &mut handle => {
            match res {
                Ok(()) => eprintln!("screen-state detector task exited"),
                Err(e) => eprintln!("screen-state detector task join error: {e}"),
            }
        }
        _ = tokio::time::sleep(STOP_TIMEOUT) => {
            handle.abort();
            eprintln!("screen-state detector stop timed out after {STOP_TIMEOUT:?}, aborted");
        }
    }
}

/// Consumes frame updates purely by awaiting `frame_rx.changed()` — never by polling
/// `CaptureManager::latest_frame()` on a timer. The only other branch in the loop's `select!` is
/// the cancellation signal, so between frame arrivals this task is fully parked, consuming no
/// CPU.
async fn run_detector_loop(
    mut frame_rx: watch::Receiver<Option<Arc<CapturedFrame>>>,
    config: ScreenStateConfig,
    capture_generation: u64,
    stable_tx: watch::Sender<Option<Arc<StableScreenState>>>,
    stop_notify: Arc<tokio::sync::Notify>,
    finished: Arc<AtomicBool>,
) {
    let mut tracker = ScreenStateTracker::new(config);
    // Tracks the last state_id this loop itself logged a full "confirmed" line for, purely to
    // keep stderr readable — a genuinely static screen now republishes a refreshed
    // `StableScreenState` on every confirming capture tick (Phase 8B.2), which would otherwise
    // spam an identical log line indefinitely. Never used for any decision-making; the actual
    // publication happens on every `Ok(Some(..))` regardless of this.
    let mut last_logged_state_id: Option<u64> = None;
    loop {
        tokio::select! {
            biased;
            _ = stop_notify.notified() => break,
            changed = frame_rx.changed() => {
                match changed {
                    Ok(()) => {
                        let frame = frame_rx.borrow_and_update().clone();
                        if let Some(frame) = frame {
                            match tracker.process(&frame, Instant::now()) {
                                Ok(Some(stable)) => {
                                    if last_logged_state_id != Some(stable.state_id) {
                                        eprintln!("stable screen state confirmed state_id={} sequence={}", stable.state_id, stable.frame.sequence);
                                        last_logged_state_id = Some(stable.state_id);
                                    }
                                    // Phase 9F.S1: this detector task's own fixed generation identity is
                                    // stamped onto every publication here, at the single point where a
                                    // `StableScreenState` first comes into existence for this task's
                                    // lifetime — never recomputed, never inferred from `stable`'s own
                                    // fields (the pure `ScreenStateTracker` has no generation concept at
                                    // all).
                                    let stamped = Arc::new(StableScreenState {
                                        capture_generation,
                                        state_id: stable.state_id,
                                        frame: stable.frame.clone(),
                                        signature: stable.signature.clone(),
                                        became_stable_at: stable.became_stable_at,
                                        last_confirmed_at: stable.last_confirmed_at,
                                        transition_started_at: stable.transition_started_at,
                                    });
                                    let _ = stable_tx.send(Some(stamped));
                                }
                                Ok(None) => {}
                                Err(e) => eprintln!("screen-state: frame processing error, skipping frame sequence={}: {e}", frame.sequence),
                            }
                        }
                    }
                    Err(_) => {
                        eprintln!("screen-state detector: capture frame channel closed, stopping");
                        break;
                    }
                }
            }
        }
    }
    finished.store(true, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::PixelFormat;

    fn window_a() -> CaptureSource {
        CaptureSource::Window { window_id: 1, pid: 100, title: "App".into() }
    }
    fn window_b() -> CaptureSource {
        CaptureSource::Window { window_id: 2, pid: 200, title: "Other".into() }
    }

    fn sized_frame(sequence: u64, source: CaptureSource, value: u8, width: u32, height: u32) -> Arc<CapturedFrame> {
        let bytes_per_row = width as usize * 4;
        Arc::new(CapturedFrame {
            sequence,
            captured_at: Instant::now(),
            width,
            height,
            bytes_per_row,
            pixel_format: PixelFormat::Rgba8,
            data: Arc::new(vec![value; height as usize * bytes_per_row]),
            source,
        })
    }

    fn frame(sequence: u64, source: CaptureSource, value: u8) -> Arc<CapturedFrame> {
        sized_frame(sequence, source, value, 4, 4)
    }

    fn config() -> ScreenStateConfig {
        ScreenStateConfig::default()
    }

    // ---- Tracker: Tests 10-23 ----

    #[test]
    fn first_screen_eventually_becomes_stable() {
        let mut tracker = ScreenStateTracker::new(config());
        let t0 = Instant::now();
        assert!(tracker.process(&frame(1, window_a(), 100), t0).unwrap().is_none());
        assert!(tracker.process(&frame(2, window_a(), 100), t0 + Duration::from_millis(500)).unwrap().is_none());
        let stable = tracker.process(&frame(3, window_a(), 100), t0 + Duration::from_millis(1100)).unwrap().expect("expected stability after 1100ms");
        assert_eq!(stable.state_id, 1);
        assert_eq!(stable.frame.sequence, 3);
        assert_eq!(tracker.phase(), DetectorPhase::Stable);
    }

    #[test]
    fn first_frame_does_not_immediately_emit() {
        let mut tracker = ScreenStateTracker::new(config());
        let result = tracker.process(&frame(1, window_a(), 100), Instant::now()).unwrap();
        assert!(result.is_none());
        assert_eq!(tracker.phase(), DetectorPhase::Initial);
    }

    #[test]
    fn meaningful_change_enters_transitioning() {
        let mut tracker = ScreenStateTracker::new(config());
        let t0 = Instant::now();
        tracker.process(&frame(1, window_a(), 100), t0).unwrap();
        let stable = tracker.process(&frame(2, window_a(), 100), t0 + Duration::from_millis(1100)).unwrap();
        assert!(stable.is_some());
        assert_eq!(tracker.phase(), DetectorPhase::Stable);

        // Brightness delta of 30 => score ≈ 30/255 ≈ 0.1176, well above the 0.05 default.
        let result = tracker.process(&frame(3, window_a(), 130), t0 + Duration::from_millis(1200)).unwrap();
        assert!(result.is_none(), "no stable B event yet");
        assert_eq!(tracker.phase(), DetectorPhase::Transitioning);
    }

    #[test]
    fn continuous_changes_reset_stability() {
        let mut tracker = ScreenStateTracker::new(config());
        let t0 = Instant::now();
        tracker.process(&frame(1, window_a(), 100), t0).unwrap();
        tracker.process(&frame(2, window_a(), 100), t0 + Duration::from_millis(1100)).unwrap();

        let r1 = tracker.process(&frame(3, window_a(), 130), t0 + Duration::from_millis(1200)).unwrap();
        let r2 = tracker.process(&frame(4, window_a(), 160), t0 + Duration::from_millis(2200)).unwrap();
        let r3 = tracker.process(&frame(5, window_a(), 190), t0 + Duration::from_millis(3200)).unwrap();
        assert!(r1.is_none() && r2.is_none() && r3.is_none());
        assert_eq!(tracker.phase(), DetectorPhase::Transitioning);
    }

    #[test]
    fn stable_frames_after_transition_emit_once() {
        let mut tracker = ScreenStateTracker::new(config());
        let t0 = Instant::now();
        tracker.process(&frame(1, window_a(), 100), t0).unwrap();
        tracker.process(&frame(2, window_a(), 100), t0 + Duration::from_millis(1100)).unwrap();

        tracker.process(&frame(3, window_a(), 130), t0 + Duration::from_millis(1200)).unwrap();
        let r1 = tracker.process(&frame(4, window_a(), 130), t0 + Duration::from_millis(1700)).unwrap();
        assert!(r1.is_none(), "only 500ms of post-transition similarity so far");
        let r2 = tracker.process(&frame(5, window_a(), 130), t0 + Duration::from_millis(2300)).unwrap();
        let stable = r2.expect("1100ms of similarity since the transition anchor should be stable");
        assert_eq!(stable.state_id, 2);
        assert_eq!(stable.frame.sequence, 5);
        assert!(stable.transition_started_at.is_some());
    }

    #[test]
    fn repeated_stable_frames_republish_a_refreshed_state_with_the_same_id() {
        // Phase 8B.2: reconfirming frames while already Stable now DO republish — this is the
        // fix for `stable_screen_timeout` firing on a genuinely still-static screen. `state_id`
        // and `became_stable_at` must stay exactly the same across every refresh; only
        // `last_confirmed_at` (and the published `frame`) advance.
        let mut tracker = ScreenStateTracker::new(config());
        let t0 = Instant::now();
        tracker.process(&frame(1, window_a(), 100), t0).unwrap();
        let stable = tracker.process(&frame(2, window_a(), 100), t0 + Duration::from_millis(1100)).unwrap().unwrap();
        assert_eq!(stable.state_id, 1);
        assert_eq!(stable.became_stable_at, t0 + Duration::from_millis(1100));
        assert_eq!(stable.last_confirmed_at, t0 + Duration::from_millis(1100));

        let mut previous = stable;
        for (seq, ms) in [(3, 1300), (4, 1500), (5, 1700)] {
            let now = t0 + Duration::from_millis(ms);
            let refreshed = tracker.process(&frame(seq, window_a(), 100), now).unwrap().expect(&format!("expected a refreshed publication for seq {seq}"));
            assert_eq!(refreshed.state_id, previous.state_id, "state_id must not change across a reconfirmation");
            assert_eq!(refreshed.became_stable_at, previous.became_stable_at, "became_stable_at must not change across a reconfirmation");
            assert_eq!(refreshed.last_confirmed_at, now, "last_confirmed_at must advance to the confirming frame's processing time");
            assert_eq!(refreshed.frame.sequence, seq, "the published frame must be the newest confirming frame");
            previous = refreshed;
        }
    }

    #[test]
    fn reconfirmation_does_not_allocate_a_new_state_id_even_across_many_frames() {
        let mut tracker = ScreenStateTracker::new(config());
        let t0 = Instant::now();
        tracker.process(&frame(1, window_a(), 100), t0).unwrap();
        tracker.process(&frame(2, window_a(), 100), t0 + Duration::from_millis(1100)).unwrap();

        for i in 0..20u64 {
            let seq = 3 + i;
            let ms = 1300 + i * 200;
            let r = tracker.process(&frame(seq, window_a(), 100), t0 + Duration::from_millis(ms)).unwrap().unwrap();
            assert_eq!(r.state_id, 1, "20 consecutive reconfirmations must never allocate a second state_id");
        }
    }

    #[test]
    fn a_materially_changed_frame_does_not_refresh_the_old_stable_state() {
        let mut tracker = ScreenStateTracker::new(config());
        let t0 = Instant::now();
        tracker.process(&frame(1, window_a(), 100), t0).unwrap();
        let stable_a = tracker.process(&frame(2, window_a(), 100), t0 + Duration::from_millis(1100)).unwrap().unwrap();

        // Brightness delta well above change_threshold — a real transition, not a reconfirmation.
        let result = tracker.process(&frame(3, window_a(), 200), t0 + Duration::from_millis(1200)).unwrap();
        assert!(result.is_none(), "a materially changed frame must not itself publish anything (settling begins, not stable)");
        assert_eq!(tracker.phase(), DetectorPhase::Transitioning);
        // The old, now-superseded state_id=1 must never be what's returned — proven by there
        // being no publication at all on this tick, matching "did not refresh the old state".
        assert_eq!(stable_a.state_id, 1);
    }

    #[test]
    fn new_change_after_stable_produces_new_state_id() {
        let mut tracker = ScreenStateTracker::new(config());
        let t0 = Instant::now();
        tracker.process(&frame(1, window_a(), 100), t0).unwrap();
        let stable_a = tracker.process(&frame(2, window_a(), 100), t0 + Duration::from_millis(1100)).unwrap().unwrap();
        assert_eq!(stable_a.state_id, 1);

        tracker.process(&frame(3, window_a(), 130), t0 + Duration::from_millis(1200)).unwrap();
        let stable_b = tracker.process(&frame(4, window_a(), 130), t0 + Duration::from_millis(2300)).unwrap().unwrap();
        assert_eq!(stable_b.state_id, 2);
    }

    #[test]
    fn source_change_resets_detector() {
        let mut tracker = ScreenStateTracker::new(config());
        let t0 = Instant::now();
        tracker.process(&frame(1, window_a(), 0), t0).unwrap();
        let stable_a = tracker.process(&frame(2, window_a(), 0), t0 + Duration::from_millis(1100)).unwrap().unwrap();
        assert_eq!(stable_a.state_id, 1);

        // Very different pixel content AND a different source — must not be classified as a
        // same-source "meaningful change"; source equality alone drives the reset, no PID/title
        // matching of any kind is involved (CaptureSource's own PartialEq, from Phase 2, is
        // used as-is).
        let r = tracker.process(&sized_frame(3, window_b(), 255, 4, 4), t0 + Duration::from_millis(1150)).unwrap();
        assert!(r.is_none());
        assert_eq!(tracker.phase(), DetectorPhase::Initial, "a source change starts a fresh initial cycle, not a transition");

        let stable_b = tracker.process(&sized_frame(4, window_b(), 255, 4, 4), t0 + Duration::from_millis(2300)).unwrap().unwrap();
        assert_eq!(stable_b.state_id, 2);
    }

    #[test]
    fn dimension_change_counts_as_transition() {
        let mut tracker = ScreenStateTracker::new(config());
        let t0 = Instant::now();
        tracker.process(&sized_frame(1, window_a(), 100, 4, 4), t0).unwrap();
        tracker.process(&sized_frame(2, window_a(), 100, 4, 4), t0 + Duration::from_millis(1100)).unwrap();

        // Same source, identical pixel value (would look "unchanged" by pixel content alone),
        // but the window resized.
        let r = tracker.process(&sized_frame(3, window_a(), 100, 8, 8), t0 + Duration::from_millis(1200)).unwrap();
        assert!(r.is_none());
        assert_eq!(tracker.phase(), DetectorPhase::Transitioning, "a resize must force a transition even with 'similar' pixel content");
    }

    #[test]
    fn duplicate_sequence_is_ignored() {
        let mut tracker = ScreenStateTracker::new(config());
        let t0 = Instant::now();
        tracker.process(&frame(5, window_a(), 100), t0).unwrap();
        let phase_before = tracker.phase();
        let r = tracker.process(&frame(5, window_a(), 200), t0 + Duration::from_millis(10)).unwrap();
        assert!(r.is_none());
        assert_eq!(tracker.phase(), phase_before, "a duplicate sequence must not mutate state at all");
    }

    #[test]
    fn older_sequence_is_ignored() {
        let mut tracker = ScreenStateTracker::new(config());
        let t0 = Instant::now();
        tracker.process(&frame(10, window_a(), 100), t0).unwrap();
        tracker.process(&frame(11, window_a(), 100), t0 + Duration::from_millis(10)).unwrap();
        let phase_before = tracker.phase();
        let r = tracker.process(&frame(9, window_a(), 255), t0 + Duration::from_millis(20)).unwrap();
        assert!(r.is_none());
        assert_eq!(tracker.phase(), phase_before, "an out-of-order older sequence must not regress state");
    }

    #[test]
    fn stable_state_retains_exact_frame() {
        let mut tracker = ScreenStateTracker::new(config());
        let t0 = Instant::now();
        tracker.process(&frame(41, window_a(), 100), t0).unwrap();
        let f2 = frame(42, window_a(), 100);
        let stable = tracker.process(&f2, t0 + Duration::from_millis(1100)).unwrap().unwrap();
        assert_eq!(stable.frame.sequence, 42);
        assert!(Arc::ptr_eq(&stable.frame, &f2), "the stable state must retain the exact Arc it was given, not a copy or a re-fetched one");
    }

    // ---- ScreenStateDetector lifecycle: Tests 24-28 ----

    fn fast_config() -> ScreenStateConfig {
        // A short minimum_stable_duration keeps these async lifecycle tests fast — timing
        // precision is already covered deterministically by the ScreenStateTracker tests above,
        // which control `Instant` directly instead of waiting on the wall clock.
        ScreenStateConfig::new(4, 4, 0.05, 0.02, Duration::from_millis(20)).unwrap()
    }

    async fn wait_until<F, Fut>(mut cond: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        for _ in 0..300 {
            if cond().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition did not become true within the test timeout");
    }

    #[tokio::test]
    async fn detector_stop_is_idempotent() {
        let detector = ScreenStateDetector::new();
        detector.stop().await;
        detector.stop().await;
        detector.stop().await;
        assert!(!detector.is_active().await);
    }

    #[tokio::test]
    async fn detector_start_stop_start_is_deterministic() {
        let detector = ScreenStateDetector::new();
        let (_tx1, rx1) = watch::channel(None);
        detector.start(rx1, fast_config(), 1).await;
        assert!(detector.is_active().await);

        detector.stop().await;
        assert!(!detector.is_active().await);

        let (_tx2, rx2) = watch::channel(None);
        detector.start(rx2, fast_config(), 1).await;
        assert!(detector.is_active().await);
    }

    #[tokio::test]
    async fn starting_detector_replaces_existing_detector() {
        let detector = ScreenStateDetector::new();
        let (_tx1, rx1) = watch::channel(None);
        detector.start(rx1, fast_config(), 1).await;
        assert!(detector.is_active().await);

        let (_tx2, rx2) = watch::channel(None);
        detector.start(rx2, fast_config(), 1).await;
        // start() awaits the previous task's exit before returning — only the new one can
        // possibly be running now.
        assert!(detector.is_active().await);
    }

    #[tokio::test]
    async fn frame_subscription_processes_new_sequence_without_polling() {
        let detector = ScreenStateDetector::new();
        let (frame_tx, frame_rx) = watch::channel(None);
        detector.start(frame_rx, fast_config(), 1).await;

        frame_tx.send(Some(frame(1, window_a(), 100))).unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        frame_tx.send(Some(frame(2, window_a(), 100))).unwrap();

        wait_until(|| async { detector.latest_stable_state().is_some() }).await;
        let stable = detector.latest_stable_state().unwrap();
        assert_eq!(stable.frame.sequence, 2);

        detector.stop().await;
    }

    #[tokio::test]
    async fn duplicate_watch_value_is_not_processed_twice() {
        let config = ScreenStateConfig::new(4, 4, 0.05, 0.02, Duration::from_millis(50)).unwrap();
        let detector = ScreenStateDetector::new();
        let (frame_tx, frame_rx) = watch::channel(None);
        detector.start(frame_rx, config, 1).await;

        frame_tx.send(Some(frame(1, window_a(), 100))).unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Republish the SAME sequence number but with wildly different pixel content. If the
        // sequence guard didn't apply on this async path, this would look like a huge new
        // change and reset the stability clock.
        frame_tx.send(Some(frame(1, window_a(), 250))).unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;

        // A genuinely new frame, same value as the first real one — stability should have been
        // accumulating since frame 1 the whole time, unaffected by the bogus duplicate resend.
        frame_tx.send(Some(frame(2, window_a(), 100))).unwrap();

        wait_until(|| async { detector.latest_stable_state().is_some() }).await;
        let stable = detector.latest_stable_state().unwrap();
        assert_eq!(stable.frame.sequence, 2, "stability must have accumulated as if the duplicate seq=1 resend never happened");

        detector.stop().await;
    }

    #[tokio::test]
    async fn latest_stable_state_replaces_previous() {
        let detector = ScreenStateDetector::new();
        let (frame_tx, frame_rx) = watch::channel(None);
        detector.start(frame_rx, fast_config(), 1).await;

        frame_tx.send(Some(frame(1, window_a(), 0))).unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        frame_tx.send(Some(frame(2, window_a(), 0))).unwrap();
        wait_until(|| async { detector.latest_stable_state().map(|s| s.state_id) == Some(1) }).await;

        frame_tx.send(Some(frame(3, window_a(), 200))).unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        frame_tx.send(Some(frame(4, window_a(), 200))).unwrap();
        wait_until(|| async { detector.latest_stable_state().map(|s| s.state_id) == Some(2) }).await;

        let latest = detector.latest_stable_state().unwrap();
        assert_eq!(latest.state_id, 2, "store must report the newest stable state, never an earlier one");

        detector.stop().await;
    }

    #[tokio::test]
    async fn stable_store_retains_only_the_latest_state() {
        let detector = ScreenStateDetector::new();
        let (frame_tx, frame_rx) = watch::channel(None);
        detector.start(frame_rx, fast_config(), 1).await;

        let mut seq = 0u64;
        for value in [0u8, 60, 120, 180, 240] {
            seq += 1;
            frame_tx.send(Some(frame(seq, window_a(), value))).unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            seq += 1;
            frame_tx.send(Some(frame(seq, window_a(), value))).unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
        }

        wait_until(|| async { detector.latest_stable_state().is_some() }).await;
        let latest = detector.latest_stable_state().unwrap();
        // No queue exists to inspect (a `watch` channel structurally cannot hold more than one
        // value) — the observable invariant is that `latest_stable_state()` only ever surfaces
        // the newest confirmed state, proven here by several distinct brightness levels each
        // producing their own transition.
        assert!(latest.state_id >= 1);

        detector.stop().await;
    }
}
