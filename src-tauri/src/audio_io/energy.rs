//! Local microphone input-energy tracking (Phase 9F.S2.A).
//!
//! Luna has no acoustic echo cancellation (no output-reference tap, no adaptive filter, no
//! macOS `VoiceProcessingIO` — see `input.rs`/`output.rs`'s own docs). When the assistant is
//! speaking through the default output device, the default *input* device can pick some of that
//! playback back up, and OpenAI's `semantic_vad` can mistake it for a genuine user utterance
//! (`input_audio_buffer.speech_started`). This module does **not** attempt to cancel or identify
//! the echo directly — that would require a CoreAudio/`VoiceProcessingIO` redesign, explicitly
//! out of scope for this stabilization phase. Instead it gives the voice controller one more
//! piece of *local* evidence to weigh a `speech_started` event against: how loud the captured
//! signal actually was.
//!
//! Physical justification for the heuristic: a user speaking into their own device's microphone
//! is close-miked and produces captured amplitude distinctly higher than the diffuse,
//! room-attenuated leakage of the same device's own speaker output. It is not proof (a user
//! sitting far from a quiet mic, or speakers turned up loud, can still fool it either way) — see
//! `controller.rs`'s S2.A docs for how this bucket is only ever *combined* with playback/response
//! state, never trusted alone, and the final report's "residual acoustic echo risk" section.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

/// Phase 9G: normalizes rolling-window peak RMS into a bounded `0.0..=1.0` level for the
/// Listening/Ready voice-visualization waveform — a UX concern only, never consulted by the
/// barge-in gate (which continues to use [`EnergyBucket`] exclusively; this constant and
/// `recent_level` do not change [`EnergyBucket::from_rms`] or any barge-in threshold). Chosen so
/// [`USER_SPEECH_RMS_FLOOR`] (the level barge-in already treats as "consistent with genuine
/// speech") reads as a clearly-active ~0.67 on the waveform, with headroom above it for louder
/// speech before clamping to 1.0.
const INPUT_LEVEL_NORMALIZER: f32 = 6_000.0;

/// At or below this rolling-window peak RMS (PCM16 amplitude, 0..=32767), captured audio is
/// consistent with typical speaker-to-microphone bleed at normal laptop/room playback volume —
/// not a deliberate user utterance. Chosen conservatively (roughly the level of a quiet room's
/// ambient noise plus faint distant speech) so genuinely quiet real speech is not silently
/// swallowed — see `USER_SPEECH_RMS_FLOOR`'s docs for how the gap between the two is handled.
const SELF_BLEED_RMS_CEILING: u32 = 1_200;

/// At or above this rolling-window peak RMS, captured audio is consistent with a user speaking
/// directly into their own microphone rather than diffuse echo of Luna's own output. Everything
/// strictly between the ceiling and this floor is [`EnergyBucket::Medium`] — deliberately *not*
/// treated as proof of genuine speech by the barge-in gate (same as `Low`), but logged
/// distinctly so real-world tuning has visibility into how close events land to either boundary.
const USER_SPEECH_RMS_FLOOR: u32 = 4_000;

/// How many of the mic pump's 40 ms frames (`audio_io::input::Chunker::CHUNK_MS`) feed the
/// rolling peak — bounded and event-driven (advanced only by real captured frames arriving off
/// the mic arm, never a timer): roughly one second of recent audio, long enough that a
/// `speech_started` event arriving slightly before or after the loudest moment of an utterance
/// still sees it.
const ROLLING_WINDOW_FRAMES: usize = 25;

/// Phase 9H.1 (false barge-in root cause fix): minimum number of *individual* frames within the
/// current rolling window that must independently reach [`USER_SPEECH_RMS_FLOOR`] for the window
/// to count as *sustained* High evidence, not just a momentary peak. Before this, `EnergyBucket`
/// was derived from the window's single loudest frame — a single 40 ms transient (a percussive
/// consonant in Luna's own leaked playback, a click, a door) crossing the floor made the *entire*
/// ~1 s window read `High` for up to a full second afterward, which was sufficient by itself to
/// accept a barge-in. Genuine user speech keeps the mic close-miked and elevated across many
/// consecutive frames for the duration of a word/utterance; a transient echo/noise spike does not.
/// 5 frames (~200 ms) is short enough not to add perceptible latency to a real "wait, stop" (VAD
/// itself already requires some prior speech before emitting `speech_started`) while ruling out
/// single- or two-frame blips. This does not change either RMS threshold — only how many frames of
/// evidence are required before trusting that the floor was crossed for a real reason.
const SUSTAINED_HIGH_MIN_FRAMES: usize = 5;

/// A coarse, metadata-only classification of recent captured input loudness — never the samples
/// themselves. Safe to log verbatim (`[LIVE_V2_DIAG] event=input_energy_bucket bucket=...`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnergyBucket {
    Low,
    Medium,
    High,
}

impl EnergyBucket {
    pub fn label(self) -> &'static str {
        match self {
            EnergyBucket::Low => "low",
            EnergyBucket::Medium => "medium",
            EnergyBucket::High => "high",
        }
    }

    fn from_rms(rms: u32) -> Self {
        if rms >= USER_SPEECH_RMS_FLOOR {
            EnergyBucket::High
        } else if rms > SELF_BLEED_RMS_CEILING {
            EnergyBucket::Medium
        } else {
            EnergyBucket::Low
        }
    }
}

/// The mic-energy surface the voice controller depends on — deliberately narrow (`observe` +
/// `recent_bucket`) so tests inject a fixed bucket instead of feeding real PCM, the same
/// trait+real+fake seam as `audio_io::output::AudioSink`.
pub trait InputEnergyProbe: Send + Sync {
    /// Feeds one mic-pump frame (PCM16, whatever chunk size the caller has) purely for local
    /// rolling-window bookkeeping. Never retained beyond the window, never logged.
    fn observe(&self, pcm: &[i16]);
    /// The current rolling-window peak bucket.
    fn recent_bucket(&self) -> EnergyBucket;
    /// Phase 9G: the current rolling-window peak, normalized and clamped to `0.0..=1.0` — for the
    /// Listening/Ready waveform only. Never raw PCM, never unbounded.
    fn recent_level(&self) -> f32;
    /// Phase 9H.1: whether the rolling window's High-bucket evidence is *sustained* — at least
    /// [`SUSTAINED_HIGH_MIN_FRAMES`] individual frames at/above [`USER_SPEECH_RMS_FLOOR`], not
    /// just the window's single loudest frame. Consulted by the barge-in classifier only when
    /// `recent_bucket()` is already `High`; never changes `EnergyBucket`/`recent_level()` itself.
    fn sustained_high(&self) -> bool;
}

fn frame_rms(pcm: &[i16]) -> u32 {
    if pcm.is_empty() {
        return 0;
    }
    let sum_sq: i64 = pcm.iter().map(|&s| i64::from(s) * i64::from(s)).sum();
    let mean_sq = sum_sq / pcm.len() as i64;
    (mean_sq as f64).sqrt() as u32
}

fn bucket_to_tag(bucket: EnergyBucket) -> u8 {
    match bucket {
        EnergyBucket::Low => 0,
        EnergyBucket::Medium => 1,
        EnergyBucket::High => 2,
    }
}

fn tag_to_bucket(tag: u8) -> EnergyBucket {
    match tag {
        2 => EnergyBucket::High,
        1 => EnergyBucket::Medium,
        _ => EnergyBucket::Low,
    }
}

/// Real implementation: a small rolling window of recent per-frame RMS peaks. `recent_bucket()`
/// reads a single `AtomicU8` (never blocks on the window's mutex), so the async controller can
/// poll it cheaply from the event loop.
pub struct InputEnergyMonitor {
    window: Mutex<VecDeque<u32>>,
    bucket: AtomicU8,
    /// Phase 9G: mirrors the same rolling peak `bucket` is derived from, read lock-free by
    /// `recent_level` exactly like `bucket` — a UX-only addition, never consulted by `observe`'s
    /// own bucket classification.
    peak_rms: AtomicU32,
    /// Phase 9H.1: whether at least `SUSTAINED_HIGH_MIN_FRAMES` frames in the *current* window
    /// individually reach `USER_SPEECH_RMS_FLOOR` — see `InputEnergyProbe::sustained_high`.
    sustained_high: AtomicBool,
}

impl InputEnergyMonitor {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            window: Mutex::new(VecDeque::with_capacity(ROLLING_WINDOW_FRAMES)),
            bucket: AtomicU8::new(bucket_to_tag(EnergyBucket::Low)),
            peak_rms: AtomicU32::new(0),
            sustained_high: AtomicBool::new(false),
        })
    }
}

impl InputEnergyProbe for InputEnergyMonitor {
    fn observe(&self, pcm: &[i16]) {
        let rms = frame_rms(pcm);
        let (peak, high_frame_count) = {
            let mut window = self.window.lock().unwrap();
            window.push_back(rms);
            while window.len() > ROLLING_WINDOW_FRAMES {
                window.pop_front();
            }
            let peak = window.iter().copied().max().unwrap_or(0);
            let high_frame_count = window.iter().filter(|&&r| r >= USER_SPEECH_RMS_FLOOR).count();
            (peak, high_frame_count)
        };
        self.bucket.store(bucket_to_tag(EnergyBucket::from_rms(peak)), Ordering::Relaxed);
        self.peak_rms.store(peak, Ordering::Relaxed);
        self.sustained_high.store(high_frame_count >= SUSTAINED_HIGH_MIN_FRAMES, Ordering::Relaxed);
    }

    fn recent_bucket(&self) -> EnergyBucket {
        tag_to_bucket(self.bucket.load(Ordering::Relaxed))
    }

    fn recent_level(&self) -> f32 {
        let peak = self.peak_rms.load(Ordering::Relaxed) as f32;
        (peak / INPUT_LEVEL_NORMALIZER).clamp(0.0, 1.0)
    }

    fn sustained_high(&self) -> bool {
        self.sustained_high.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn silence(len: usize) -> Vec<i16> {
        vec![0; len]
    }

    fn tone(amplitude: i16, len: usize) -> Vec<i16> {
        (0..len).map(|i| if i % 2 == 0 { amplitude } else { -amplitude }).collect()
    }

    #[test]
    fn fresh_monitor_starts_low() {
        let monitor = InputEnergyMonitor::new();
        assert_eq!(monitor.recent_bucket(), EnergyBucket::Low);
    }

    #[test]
    fn silence_stays_low() {
        let monitor = InputEnergyMonitor::new();
        monitor.observe(&silence(960));
        assert_eq!(monitor.recent_bucket(), EnergyBucket::Low);
    }

    #[test]
    fn boundary_at_self_bleed_ceiling_is_still_low() {
        assert_eq!(EnergyBucket::from_rms(SELF_BLEED_RMS_CEILING), EnergyBucket::Low);
    }

    #[test]
    fn just_above_self_bleed_ceiling_is_medium() {
        assert_eq!(EnergyBucket::from_rms(SELF_BLEED_RMS_CEILING + 1), EnergyBucket::Medium);
    }

    #[test]
    fn boundary_at_user_speech_floor_is_high() {
        assert_eq!(EnergyBucket::from_rms(USER_SPEECH_RMS_FLOOR), EnergyBucket::High);
    }

    #[test]
    fn just_below_user_speech_floor_is_medium() {
        assert_eq!(EnergyBucket::from_rms(USER_SPEECH_RMS_FLOOR - 1), EnergyBucket::Medium);
    }

    #[test]
    fn loud_close_miked_tone_reaches_high() {
        let monitor = InputEnergyMonitor::new();
        monitor.observe(&tone(12_000, 960));
        assert_eq!(monitor.recent_bucket(), EnergyBucket::High);
    }

    #[test]
    fn rolling_window_reflects_recent_peak_not_only_the_latest_frame() {
        let monitor = InputEnergyMonitor::new();
        monitor.observe(&tone(12_000, 960)); // one loud frame enters the window
        monitor.observe(&silence(960)); // immediately followed by silence
        // The peak within the still-populated rolling window remains High — a `speech_started`
        // landing on the quiet frame right after a loud one must still see the recent peak.
        assert_eq!(monitor.recent_bucket(), EnergyBucket::High);
    }

    #[test]
    fn rolling_window_is_bounded_and_eventually_forgets_an_old_peak() {
        let monitor = InputEnergyMonitor::new();
        monitor.observe(&tone(12_000, 960));
        for _ in 0..ROLLING_WINDOW_FRAMES {
            monitor.observe(&silence(960));
        }
        assert_eq!(monitor.recent_bucket(), EnergyBucket::Low, "the old loud frame must eventually roll out of the window");
    }

    // ---- Phase 9G: recent_level() normalization (waveform only, never barge-in) ----

    #[test]
    fn fresh_monitor_level_is_zero() {
        let monitor = InputEnergyMonitor::new();
        assert_eq!(monitor.recent_level(), 0.0);
    }

    #[test]
    fn level_is_bounded_between_zero_and_one_even_for_extreme_amplitude() {
        let monitor = InputEnergyMonitor::new();
        monitor.observe(&tone(i16::MAX, 960));
        let level = monitor.recent_level();
        assert!((0.0..=1.0).contains(&level), "level {level} escaped the 0.0..=1.0 bound");
    }

    #[test]
    fn negative_or_silent_input_cannot_escape_the_allowed_range() {
        let monitor = InputEnergyMonitor::new();
        // i16::MIN + 1 (not i16::MIN itself, which `tone`'s `-amplitude` cannot negate without
        // overflow) — still the most negative representable amplitude the helper can produce,
        // squared the same as any other sample in `frame_rms`.
        monitor.observe(&tone(i16::MIN + 1, 960));
        let level = monitor.recent_level();
        assert!((0.0..=1.0).contains(&level));
    }

    #[test]
    fn moderate_speech_level_produces_a_clearly_active_but_not_maxed_out_level() {
        let monitor = InputEnergyMonitor::new();
        monitor.observe(&tone(USER_SPEECH_RMS_FLOOR as i16, 960));
        let level = monitor.recent_level();
        assert!(level > 0.3 && level < 1.0, "level {level} should be clearly active without being saturated");
    }

    // ---- Phase 9H.1: sustained_high() — the false-barge-in root cause fix ----

    #[test]
    fn a_single_loud_transient_frame_reaches_high_bucket_but_is_not_sustained() {
        let monitor = InputEnergyMonitor::new();
        monitor.observe(&tone(12_000, 960)); // one loud frame — e.g. a click, or a single leaked syllable
        assert_eq!(monitor.recent_bucket(), EnergyBucket::High, "peak-based bucket still trips on one frame");
        assert!(!monitor.sustained_high(), "a single transient frame must not count as sustained evidence");
    }

    #[test]
    fn a_couple_of_loud_frames_below_the_sustain_floor_are_not_sustained() {
        let monitor = InputEnergyMonitor::new();
        for _ in 0..(SUSTAINED_HIGH_MIN_FRAMES - 1) {
            monitor.observe(&tone(12_000, 960));
        }
        assert!(!monitor.sustained_high());
    }

    #[test]
    fn continuous_loud_speech_reaches_sustained_high() {
        let monitor = InputEnergyMonitor::new();
        for _ in 0..SUSTAINED_HIGH_MIN_FRAMES {
            monitor.observe(&tone(12_000, 960));
        }
        assert_eq!(monitor.recent_bucket(), EnergyBucket::High);
        assert!(monitor.sustained_high(), "many consecutive elevated frames must count as sustained");
    }

    #[test]
    fn a_stale_sustained_peak_that_has_since_decayed_stops_being_sustained_once_it_rolls_out() {
        let monitor = InputEnergyMonitor::new();
        for _ in 0..SUSTAINED_HIGH_MIN_FRAMES {
            monitor.observe(&tone(12_000, 960));
        }
        assert!(monitor.sustained_high());
        for _ in 0..ROLLING_WINDOW_FRAMES {
            monitor.observe(&silence(960));
        }
        assert!(!monitor.sustained_high(), "sustained evidence must decay once the loud frames roll out of the window");
    }

    #[test]
    fn recent_level_never_exposes_raw_pcm() {
        // Type-level proof: the trait's only surface is a single f32 in 0.0..=1.0 — there is no
        // path from `InputEnergyProbe` back to the samples `observe` was called with.
        let monitor = InputEnergyMonitor::new();
        monitor.observe(&tone(9_000, 960));
        let level: f32 = monitor.recent_level();
        assert!(level.is_finite());
    }
}
