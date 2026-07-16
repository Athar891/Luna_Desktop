//! Live Share 2.0 realtime audio engine.
//!
//! This module owns the *device-facing* audio paths for the OpenAI Realtime voice session and
//! the Settings voice preview:
//!
//! - [`input`]: continuous microphone capture → 24 kHz mono PCM16 chunks (the Realtime API's
//!   `input_audio_buffer.append` format). Unlike `voice::start_recording` (push-to-talk
//!   dictation into a growing buffer), this is a streaming pump with no retained recording —
//!   samples are forwarded and dropped, never accumulated or persisted.
//! - [`output`]: speaker playback of streamed PCM16 with per-item played-duration accounting
//!   (required by the Realtime barge-in contract: `conversation.item.truncate` must report how
//!   much of the interrupted response the user actually heard) and an instant [`flush`] for
//!   barge-in. Luna previously had *no* PCM playback path at all (TTS was the `say` subprocess).
//! - [`MicCoordinator`]: exactly-one-owner arbitration between whisper dictation and the Live
//!   Share voice session — both use the same default input device, and cpal makes no promise
//!   that two concurrent streams on one device behave sanely on every backend.
//! - [`energy`]: local captured-input loudness tracking (Phase 9F.S2.A) — the voice controller's
//!   one piece of local evidence for telling a genuine user utterance apart from Luna's own
//!   playback bleeding back through the microphone, since neither this module nor the Realtime
//!   API performs any echo cancellation.
//!
//! [`flush`]: output::AudioPlayback::flush

pub mod energy;
pub mod input;
pub mod output;

use std::sync::{Arc, Mutex};

/// The Realtime API session audio format Luna negotiates (`audio/pcm`, 24 kHz, mono, 16-bit).
pub const REALTIME_SAMPLE_RATE: u32 = 24_000;

/// Who currently owns the microphone. The two owners are mutually exclusive by design, not by
/// accident of timing: dictation (`commands::voice`) and the Live Share voice session each hold
/// a [`MicLease`] for their entire capture lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicOwnerKind {
    Dictation,
    LiveShare,
}

impl MicOwnerKind {
    /// User-facing name used in "mic busy" errors.
    fn label(self) -> &'static str {
        match self {
            MicOwnerKind::Dictation => "voice dictation",
            MicOwnerKind::LiveShare => "Live Share",
        }
    }
}

/// Single-owner microphone arbiter. `StdMutex` (never held across an await) — acquisition and
/// release are brief pointer-sized state flips, mirroring the `current_identity: StdMutex`
/// convention in `live_share::capture_source`.
#[derive(Default)]
pub struct MicCoordinator {
    owner: Mutex<Option<MicOwnerKind>>,
}

impl MicCoordinator {
    /// Claims the microphone for `kind`, or reports who holds it. The returned [`MicLease`]
    /// releases on drop, so a panicking or early-returning caller can never wedge the mic.
    pub fn try_acquire(self: &Arc<Self>, kind: MicOwnerKind) -> Result<MicLease, String> {
        let mut owner = self.owner.lock().map_err(|e| e.to_string())?;
        if let Some(current) = *owner {
            return Err(format!("Microphone is in use by {}.", current.label()));
        }
        *owner = Some(kind);
        Ok(MicLease { coordinator: Arc::clone(self) })
    }

    fn release(&self) {
        if let Ok(mut owner) = self.owner.lock() {
            *owner = None;
        }
    }
}

/// RAII microphone ownership — hold it as long as the capture stream lives.
pub struct MicLease {
    coordinator: Arc<MicCoordinator>,
}

impl Drop for MicLease {
    fn drop(&mut self) {
        self.coordinator.release();
    }
}

/// Managed Tauri state wrapper (registered in `lib.rs`).
pub struct MicCoordinatorState(pub Arc<MicCoordinator>);

impl Default for MicCoordinatorState {
    fn default() -> Self {
        Self(Arc::new(MicCoordinator::default()))
    }
}

/// Converts float samples (nominal −1.0..=1.0, clamped) to interleaved little-endian-native
/// `i16` PCM. Clamping matters: cpal input callbacks can deliver slightly-out-of-range floats
/// on some drivers, and `as i16` on an out-of-range float would saturate differently per sign.
pub fn f32_to_pcm16(samples: &[f32]) -> Vec<i16> {
    samples.iter().map(|&s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16).collect()
}

/// Converts PCM16 to float samples in −1.0..=1.0.
pub fn pcm16_to_f32(samples: &[i16]) -> Vec<f32> {
    samples.iter().map(|&s| s as f32 / i16::MAX as f32).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm16_roundtrip_preserves_signal_shape() {
        let input = vec![0.0, 0.5, -0.5, 1.0, -1.0];
        let roundtripped = pcm16_to_f32(&f32_to_pcm16(&input));
        for (a, b) in input.iter().zip(roundtripped.iter()) {
            assert!((a - b).abs() < 1e-3, "expected {a} ≈ {b}");
        }
    }

    #[test]
    fn f32_to_pcm16_clamps_out_of_range_input() {
        let out = f32_to_pcm16(&[2.0, -2.0]);
        assert_eq!(out, vec![i16::MAX, -i16::MAX]);
    }

    #[test]
    fn mic_coordinator_enforces_single_owner() {
        let coordinator = Arc::new(MicCoordinator::default());
        let lease = coordinator.try_acquire(MicOwnerKind::Dictation).expect("first acquire");
        let err = match coordinator.try_acquire(MicOwnerKind::LiveShare) {
            Ok(_) => panic!("second acquire must fail while the lease is held"),
            Err(e) => e,
        };
        assert!(err.contains("voice dictation"), "error names the holder: {err}");
        drop(lease);
        coordinator.try_acquire(MicOwnerKind::LiveShare).expect("released on drop");
    }
}
