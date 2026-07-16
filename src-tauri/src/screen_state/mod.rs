//! Screen-state / change-detection subsystem: turns Phase 2's low-frequency capture stream
//! into meaningful "the screen just settled" events for a future consumer (change-triggered
//! vision analysis, not implemented here). Deliberately separate from `capture` (which only
//! knows how to acquire pixels) and `guidance` (which doesn't know pixels exist at all) — see
//! the Phase 3 report, "Screen-State Architecture," for the full reasoning.
//!
//! `dead_code`/`unused_imports` are allowed crate-wide, for the same reason `capture` carries
//! the same allow: no Tauri command or app-state wiring constructs a `ScreenStateDetector` yet
//! (deliberately — see report §35/§30), so every public item here is exercised only by this
//! module's own `#[cfg(test)]` tests, not by any live entry point.
#![allow(dead_code, unused_imports)]

mod detector;
mod signature;

pub use detector::{DetectorPhase, ScreenStateDetector, ScreenStateTracker, StableScreenState};
pub use signature::{difference_score, generate_signature, FrameSignature};

use std::time::Duration;

/// Configuration for signature size, change/stability thresholds, and minimum settle time.
/// Deliberately minimal — no AI/vision-related settings belong here (later phases). Not
/// exposed to the frontend/Settings in this phase.
#[derive(Debug, Clone, Copy)]
pub struct ScreenStateConfig {
    pub signature_width: u32,
    pub signature_height: u32,
    /// Normalized difference (see `difference_score`) at or above which a new frame is
    /// considered meaningfully different from the current *stable* baseline.
    pub change_threshold: f32,
    /// Normalized difference below which two *consecutive* frames during settling are similar
    /// enough to count toward the stability duration. Deliberately smaller than
    /// `change_threshold` — see the Phase 3 report §12 for why these need different
    /// sensitivities (one answers "did something change at all," the other answers "have
    /// things stopped changing").
    pub stable_threshold: f32,
    pub minimum_stable_duration: Duration,
}

impl ScreenStateConfig {
    pub fn new(
        signature_width: u32,
        signature_height: u32,
        change_threshold: f32,
        stable_threshold: f32,
        minimum_stable_duration: Duration,
    ) -> Result<Self, ScreenStateError> {
        if signature_width == 0 {
            return Err(ScreenStateError::InvalidConfig("signature_width must be > 0".into()));
        }
        if signature_height == 0 {
            return Err(ScreenStateError::InvalidConfig("signature_height must be > 0".into()));
        }
        if !change_threshold.is_finite() {
            return Err(ScreenStateError::InvalidConfig("change_threshold must be finite".into()));
        }
        if !stable_threshold.is_finite() {
            return Err(ScreenStateError::InvalidConfig("stable_threshold must be finite".into()));
        }
        if !(stable_threshold > 0.0 && stable_threshold < change_threshold && change_threshold <= 1.0) {
            return Err(ScreenStateError::InvalidConfig(format!(
                "thresholds must satisfy 0 < stable_threshold ({stable_threshold}) < change_threshold ({change_threshold}) <= 1"
            )));
        }
        if minimum_stable_duration.is_zero() {
            return Err(ScreenStateError::InvalidConfig("minimum_stable_duration must be > 0".into()));
        }
        Ok(Self { signature_width, signature_height, change_threshold, stable_threshold, minimum_stable_duration })
    }
}

impl Default for ScreenStateConfig {
    /// 64x64 signature, 5% change threshold, 2% stability threshold, 1000ms minimum settle
    /// time — see the Phase 3 report §11-§13 for why each default was chosen relative to
    /// Phase 2's 2 FPS capture rate.
    fn default() -> Self {
        Self::new(64, 64, 0.05, 0.02, Duration::from_millis(1000)).expect("default ScreenStateConfig must be valid")
    }
}

/// Distinguishes the failure classes signature generation and configuration actually produce.
/// Does not duplicate `capture::CaptureError` — a `CapturedFrame` is already validated by
/// Phase 2's own `validate_frame`, but signature generation defends independently against
/// malformed frames anyway: every field on `CapturedFrame` is `pub`, so nothing prevents a
/// caller (including this module's own tests) from constructing one directly via struct
/// literal, bypassing Phase 2's private validator entirely.
#[derive(Debug, thiserror::Error)]
pub enum ScreenStateError {
    #[error("invalid frame: {0}")]
    InvalidFrame(String),
    #[error("signature mismatch: {0}")]
    SignatureMismatch(String),
    #[error("invalid screen-state configuration: {0}")]
    InvalidConfig(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_rejects_nan_threshold() {
        assert!(ScreenStateConfig::new(64, 64, f32::NAN, 0.02, Duration::from_millis(1000)).is_err());
        assert!(ScreenStateConfig::new(64, 64, 0.05, f32::NAN, Duration::from_millis(1000)).is_err());
    }

    #[test]
    fn config_rejects_infinity() {
        assert!(ScreenStateConfig::new(64, 64, f32::INFINITY, 0.02, Duration::from_millis(1000)).is_err());
        assert!(ScreenStateConfig::new(64, 64, 0.05, f32::NEG_INFINITY, Duration::from_millis(1000)).is_err());
    }

    #[test]
    fn stable_threshold_must_be_below_change_threshold() {
        assert!(ScreenStateConfig::new(64, 64, 0.05, 0.05, Duration::from_millis(1000)).is_err());
        assert!(ScreenStateConfig::new(64, 64, 0.05, 0.08, Duration::from_millis(1000)).is_err());
        assert!(ScreenStateConfig::new(64, 64, 0.05, 0.02, Duration::from_millis(1000)).is_ok());
    }

    #[test]
    fn zero_signature_dimensions_are_rejected() {
        assert!(ScreenStateConfig::new(0, 64, 0.05, 0.02, Duration::from_millis(1000)).is_err());
        assert!(ScreenStateConfig::new(64, 0, 0.05, 0.02, Duration::from_millis(1000)).is_err());
    }

    #[test]
    fn zero_minimum_stable_duration_is_rejected() {
        assert!(ScreenStateConfig::new(64, 64, 0.05, 0.02, Duration::ZERO).is_err());
    }

    #[test]
    fn default_config_is_valid() {
        let _ = ScreenStateConfig::default();
    }
}
