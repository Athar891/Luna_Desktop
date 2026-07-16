//! `WorldSnapshot` — one fused, currency-tracked observation of the real screen. See
//! `docs/world-model.md` §3.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::platform::{GuidableWindow, UiNode};
use crate::screen_state::{ScreenStateDetector, StableScreenState};
use crate::target_resolver::ResolvedTarget;
use crate::vision::VisionAnalysis;

/// The currency identity a `WorldSnapshot` is bound to — moved, not reinvented, from
/// `live_share::orchestrator::ObservationCurrency` (same shape, same semantics, same comparison
/// discipline). Established once, immediately when a stable state is accepted, by copying that
/// exact `StableScreenState`'s own `capture_generation`/`state_id` fields — never re-derived
/// later from a separately-read "current generation," which would reintroduce the exact race
/// `live_share::orchestrator`'s own docs warn against.
///
/// `Serialize`/`Deserialize` (beyond the reference type's own derives) so a skill can round-trip
/// a currency identity through `SkillOutcome.data` — e.g. `click_element` persisting the currency
/// it resolved against for its own later `verify()` to compare against a fresh one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationCurrency {
    pub capture_generation: u64,
    pub stable_state_id: u64,
}

impl ObservationCurrency {
    pub fn from_stable_state(state: &StableScreenState) -> Self {
        Self { capture_generation: state.capture_generation, stable_state_id: state.state_id }
    }
}

/// One fused observation of the real screen: a stable-state-bound currency identity, the AX tree
/// and vision evidence fused against it, and — when a target was asked for — the resolved
/// target. See `docs/world-model.md` §3 for the full lifecycle/staleness discussion.
#[derive(Debug, Clone)]
pub struct WorldSnapshot {
    /// Monotonic, allocated by `WorldModel`'s own counter (0 reserved for "none") — never
    /// derived from `currency`, which identifies the *screen state*, not *this fuse() call*. Two
    /// snapshots can share a currency (two resolves against the same still-stable screen) while
    /// having distinct `snapshot_id`s.
    pub snapshot_id: u64,
    pub currency: ObservationCurrency,
    /// Logging only — deliberately never part of any identity/equality comparison. It advances on
    /// every reconfirmation of an unchanged screen (see `ObservationCurrency`'s own docs); treating
    /// it as identity would reintroduce false "stale result" rejections on a screen that never
    /// actually changed.
    pub frame_sequence: u64,
    pub captured_at: Instant,
    /// Copied from the `StableScreenState` this snapshot was fused from — the freshness signal
    /// (`is_fresh`) reads this, never `captured_at` (this snapshot's own construction time) and
    /// never `StableScreenState::became_stable_at` (a frozen historical fact — see
    /// `live_share::orchestrator::LiveShareOrchestrator::is_fresh`'s own docs for why that
    /// distinction matters).
    pub last_confirmed_at: Instant,
    /// The frontmost/pinned window this snapshot's `ax_nodes` were read from — `observe_ui`/
    /// `focus_window`/`launch_app` need `app_name`/`window_title`, not just the flattened tree.
    pub window: GuidableWindow,
    pub ax_nodes: Arc<Vec<UiNode>>,
    pub vision: Arc<VisionAnalysis>,
    /// Present only when this snapshot answered a `resolve()` call (`WorldModel::snapshot`/
    /// `wait_for_settle` leave this `None`).
    pub resolved: Option<ResolvedTarget>,
}

impl WorldSnapshot {
    /// Freshness at acquisition — forked from `LiveShareOrchestrator::is_fresh` verbatim (uses
    /// `last_confirmed_at`, the explicit reconfirmation signal, never a frozen historical
    /// timestamp).
    pub fn is_fresh(&self, max_age: Duration) -> bool {
        self.last_confirmed_at.elapsed() <= max_age
    }

    /// Whether this snapshot's currency still matches the live screen-state detector's latest
    /// published state. The one shared primitive that generalizes both
    /// `click_element::currency_lost`'s ad hoc two-snapshot comparison (Phase 10F) and
    /// `live_share::voice_session::controller`'s `screen_identity_at_resolution` re-check into a
    /// single, central method (`docs/world-model.md` §3.2) — `WorldModel::is_current` (§6) is a
    /// thin public wrapper over this.
    pub fn is_current(&self, live: &ScreenStateDetector) -> bool {
        match live.latest_stable_state() {
            Some(latest) => latest.capture_generation == self.currency.capture_generation && latest.state_id == self.currency.stable_state_id,
            None => false,
        }
    }

    /// Whether the world has meaningfully changed since `prev` — the shared "did the screen move"
    /// primitive (`docs/world-model.md` §9). Delegates to `changed_since_currency`, the variant
    /// verification actually calls (11.5H) — a full `prev: &WorldSnapshot` isn't available across
    /// a `Skill::verify()` call in general (a composite skill round-trips each sub-step's
    /// `SkillOutcome` through real JSON via `CompositeRecord`, and `WorldSnapshot` holds `Instant`s
    /// and isn't cheaply serializable), but `SkillOutcome.resolved_target_currency` already is.
    pub fn changed_since(&self, prev: &WorldSnapshot) -> bool {
        self.changed_since_currency(prev.currency)
    }

    /// The currency-only half of `changed_since` — same comparison, without needing a full prior
    /// `WorldSnapshot` on hand. See `changed_since`'s doc comment for why this is the variant a
    /// skill's `verify()` actually calls.
    pub fn changed_since_currency(&self, prev: ObservationCurrency) -> bool {
        self.currency != prev
    }

    /// A compact, bounded textual summary of this snapshot — frontmost window identity, a bounded
    /// list of salient AX element roles/text, and the real vision summary. Bounded to
    /// `MAX_ELEMENTS` so a large AX tree never blows up a prompt; elements with no visible title or
    /// value are skipped as non-salient. Moved here in 12B (`docs/intelligent-planner.md` §5) from
    /// `skills::planner::world_digest` (11.5F) — a second consumer (`skills::intent`, 12A) needing
    /// the identical formatting made a method on the type it actually describes the right home,
    /// rather than a second copy in another `skills::` sibling module.
    pub fn digest(&self) -> String {
        const MAX_ELEMENTS: usize = 40;
        let elements: Vec<String> = self
            .ax_nodes
            .iter()
            .filter(|n| !n.title.trim().is_empty() || !n.value.trim().is_empty())
            .take(MAX_ELEMENTS)
            .map(|n| {
                let text = if !n.title.trim().is_empty() { &n.title } else { &n.value };
                format!("{}(\"{text}\")", n.role)
            })
            .collect();
        format!("Frontmost window: \"{}\" ({}). {} Visible elements: [{}].", self.window.window_title, self.window.app_name, self.vision.summary, elements.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{CaptureSource, CapturedFrame, PixelFormat};
    use crate::screen_state::ScreenStateConfig;
    use crate::vision::VisionObservation;

    // ---- fixtures (mirrors live_share::orchestrator's own test-only helpers, adapted here since
    // those are private to that module) ----

    fn solid_frame(sequence: u64, value: u8) -> Arc<CapturedFrame> {
        let width = 8u32;
        let height = 8u32;
        let bytes_per_row = width as usize * 4;
        Arc::new(CapturedFrame {
            sequence,
            captured_at: Instant::now(),
            width,
            height,
            bytes_per_row,
            pixel_format: PixelFormat::Rgba8,
            data: Arc::new(vec![value; height as usize * bytes_per_row]),
            source: CaptureSource::Display { display_id: 1 },
        })
    }

    fn fast_screen_state_config() -> ScreenStateConfig {
        ScreenStateConfig::new(4, 4, 0.05, 0.02, Duration::from_millis(10)).unwrap()
    }

    /// Drives a real `ScreenStateDetector` to a genuine stable state — the only way to get one
    /// with a realistic `state_id`, since it's privately incremented inside `ScreenStateTracker`.
    async fn settle_detector_to(detector: &ScreenStateDetector, frame_tx: &tokio::sync::watch::Sender<Option<Arc<CapturedFrame>>>, seq: &mut u64, value: u8) -> Arc<StableScreenState> {
        let before = detector.latest_stable_state().map(|s| s.state_id).unwrap_or(0);
        *seq += 1;
        frame_tx.send(Some(solid_frame(*seq, value))).unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        *seq += 1;
        frame_tx.send(Some(solid_frame(*seq, value))).unwrap();

        for _ in 0..300 {
            if let Some(s) = detector.latest_stable_state() {
                if s.state_id != before {
                    return s;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("detector never reached a new stable state");
    }

    fn snapshot(currency: ObservationCurrency, last_confirmed_at: Instant) -> WorldSnapshot {
        WorldSnapshot {
            snapshot_id: 1,
            currency,
            frame_sequence: 1,
            captured_at: Instant::now(),
            last_confirmed_at,
            window: GuidableWindow { pid: 1, app_name: "TestApp".into(), window_title: "Test Window".into() },
            ax_nodes: Arc::new(vec![]),
            vision: Arc::new(VisionAnalysis {
                request_id: 1,
                stable_state_id: currency.stable_state_id,
                frame_sequence: 1,
                summary: "ok".into(),
                observations: vec![VisionObservation { description: "ok".into() }],
            }),
            resolved: None,
        }
    }

    #[tokio::test]
    async fn observation_currency_is_copied_verbatim_from_a_stable_state() {
        let detector = ScreenStateDetector::new();
        let (frame_tx, frame_rx) = tokio::sync::watch::channel(None);
        detector.start(frame_rx, fast_screen_state_config(), 3).await;
        let mut seq = 0u64;
        let state = settle_detector_to(&detector, &frame_tx, &mut seq, 1).await;

        let currency = ObservationCurrency::from_stable_state(&state);
        assert_eq!(currency.capture_generation, 3);
        assert_eq!(currency.stable_state_id, state.state_id);
        detector.stop().await;
    }

    #[test]
    fn is_fresh_true_within_max_age() {
        let snap = snapshot(ObservationCurrency { capture_generation: 1, stable_state_id: 1 }, Instant::now());
        assert!(snap.is_fresh(Duration::from_secs(10)));
    }

    #[test]
    fn is_fresh_false_when_last_confirmed_too_long_ago() {
        let old = Instant::now() - Duration::from_secs(10);
        let snap = snapshot(ObservationCurrency { capture_generation: 1, stable_state_id: 1 }, old);
        assert!(!snap.is_fresh(Duration::from_millis(1)));
    }

    #[tokio::test]
    async fn is_current_true_when_live_state_matches_currency() {
        let detector = ScreenStateDetector::new();
        let (frame_tx, frame_rx) = tokio::sync::watch::channel(None);
        detector.start(frame_rx, fast_screen_state_config(), 5).await;
        let mut seq = 0u64;
        let state = settle_detector_to(&detector, &frame_tx, &mut seq, 1).await;

        let currency = ObservationCurrency::from_stable_state(&state);
        let snap = snapshot(currency, Instant::now());
        assert!(snap.is_current(&detector));
        detector.stop().await;
    }

    #[tokio::test]
    async fn is_current_false_when_live_state_has_drifted() {
        let detector = ScreenStateDetector::new();
        let (frame_tx, frame_rx) = tokio::sync::watch::channel(None);
        detector.start(frame_rx, fast_screen_state_config(), 5).await;
        let mut seq = 0u64;
        let first = settle_detector_to(&detector, &frame_tx, &mut seq, 1).await;
        let currency = ObservationCurrency::from_stable_state(&first);
        let snap = snapshot(currency, Instant::now());

        // A genuinely new stable state (different pixel value) supersedes the first.
        settle_detector_to(&detector, &frame_tx, &mut seq, 200).await;

        assert!(!snap.is_current(&detector));
        detector.stop().await;
    }

    #[tokio::test]
    async fn is_current_false_when_no_live_state_exists() {
        let detector = ScreenStateDetector::new();
        let snap = snapshot(ObservationCurrency { capture_generation: 1, stable_state_id: 1 }, Instant::now());
        assert!(!snap.is_current(&detector));
    }

    #[test]
    fn changed_since_true_when_currency_differs() {
        let a = snapshot(ObservationCurrency { capture_generation: 1, stable_state_id: 1 }, Instant::now());
        let b = snapshot(ObservationCurrency { capture_generation: 1, stable_state_id: 2 }, Instant::now());
        assert!(b.changed_since(&a));
    }

    #[test]
    fn changed_since_false_when_currency_matches() {
        let a = snapshot(ObservationCurrency { capture_generation: 1, stable_state_id: 1 }, Instant::now());
        let b = snapshot(ObservationCurrency { capture_generation: 1, stable_state_id: 1 }, Instant::now());
        assert!(!b.changed_since(&a));
    }

    #[test]
    fn changed_since_currency_true_when_currency_differs() {
        let b = snapshot(ObservationCurrency { capture_generation: 1, stable_state_id: 2 }, Instant::now());
        assert!(b.changed_since_currency(ObservationCurrency { capture_generation: 1, stable_state_id: 1 }));
    }

    #[test]
    fn changed_since_currency_false_when_currency_matches() {
        let b = snapshot(ObservationCurrency { capture_generation: 1, stable_state_id: 1 }, Instant::now());
        assert!(!b.changed_since_currency(ObservationCurrency { capture_generation: 1, stable_state_id: 1 }));
    }

    #[test]
    fn changed_since_delegates_to_changed_since_currency() {
        let a = snapshot(ObservationCurrency { capture_generation: 1, stable_state_id: 1 }, Instant::now());
        let b = snapshot(ObservationCurrency { capture_generation: 2, stable_state_id: 1 }, Instant::now());
        assert_eq!(b.changed_since(&a), b.changed_since_currency(a.currency));
    }

    // ==== digest (12B — moved from `skills::planner::world_digest`, ported verbatim) ====

    fn node(role: &str, title: &str) -> UiNode {
        UiNode { role: role.into(), title: title.into(), value: String::new(), desc: String::new(), enabled: true, bounds: None }
    }

    fn digest_snapshot(nodes: Vec<UiNode>, vision_summary: &str) -> WorldSnapshot {
        let mut snap = snapshot(ObservationCurrency { capture_generation: 1, stable_state_id: 1 }, Instant::now());
        snap.ax_nodes = Arc::new(nodes);
        snap.vision = Arc::new(VisionAnalysis {
            request_id: 1,
            stable_state_id: 1,
            frame_sequence: 1,
            summary: vision_summary.into(),
            observations: vec![VisionObservation { description: vision_summary.into() }],
        });
        snap
    }

    #[test]
    fn digest_includes_window_identity_and_vision_summary() {
        let snap = digest_snapshot(vec![], "a blank Notes document");
        let digest = snap.digest();
        assert!(digest.contains("Test Window"));
        assert!(digest.contains("TestApp"));
        assert!(digest.contains("a blank Notes document"));
    }

    #[test]
    fn digest_lists_salient_elements_and_skips_empty_ones() {
        let snap = digest_snapshot(vec![node("AXButton", "Save"), node("AXStaticText", "")], "ok");
        let digest = snap.digest();
        assert!(digest.contains("AXButton(\"Save\")"));
        assert!(!digest.contains("AXStaticText"));
    }

    #[test]
    fn digest_is_bounded_to_max_elements() {
        let nodes: Vec<UiNode> = (0..100).map(|i| node("AXButton", &format!("Button {i}"))).collect();
        let snap = digest_snapshot(nodes, "many buttons");
        let digest = snap.digest();
        assert!(!digest.contains("Button 99"), "digest should be bounded, not include every one of 100 elements");
    }
}
