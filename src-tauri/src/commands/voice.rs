use crate::audio_io::{MicCoordinatorState, MicLease, MicOwnerKind};
use crate::voice::{self, RecordingHandle};
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use tauri::{AppHandle, State};

/// The recording handle is paired with its microphone lease so the mic is released exactly when
/// the dictation stops — the Live Share voice session holds the competing
/// `MicOwnerKind::LiveShare` lease and the two can never capture concurrently.
pub struct VoiceState(pub Mutex<Option<(RecordingHandle, MicLease)>>);

#[tauri::command]
pub fn whisper_model_ready(app: AppHandle) -> Result<bool, String> {
    Ok(voice::model_path(&app)?.exists())
}

#[tauri::command]
pub async fn download_whisper_model(app: AppHandle, window: tauri::Window) -> Result<(), String> {
    voice::download_model(&app, &window).await
}

#[tauri::command]
pub fn start_recording(app: AppHandle, window: tauri::Window, state: State<VoiceState>, mic: State<MicCoordinatorState>) -> Result<(), String> {
    let lease = mic.0.try_acquire(MicOwnerKind::Dictation)?;
    let handle = voice::start_recording()?;
    let model_path = voice::model_path(&app)?;
    let buffer = handle.buffer.clone();
    let sample_rate = handle.sample_rate.clone();
    let live_stop = handle.live_stop.clone();

    tauri::async_runtime::spawn(voice::run_live_transcription(window, model_path, buffer, sample_rate, live_stop));

    *state.0.lock().map_err(|e| e.to_string())? = Some((handle, lease));
    Ok(())
}

#[tauri::command]
pub async fn stop_recording_and_transcribe(app: AppHandle, state: State<'_, VoiceState>) -> Result<String, String> {
    let (handle, _lease) = state.0.lock().map_err(|e| e.to_string())?.take().ok_or("Not currently recording.")?;
    handle.live_stop.store(true, Ordering::SeqCst);

    let (samples, rate) = voice::stop_recording(handle);
    if samples.is_empty() {
        return Err("No audio captured — check your microphone.".into());
    }
    let resampled = voice::resample_linear(&samples, rate, 16000);
    let model_path = voice::model_path(&app)?;

    let text = tokio::task::spawn_blocking(move || voice::transcribe(&model_path, &resampled))
        .await
        .map_err(|e| e.to_string())??;
    let trimmed = text.trim().to_string();
    if is_blank_audio(&trimmed) {
        return Ok(String::new());
    }
    Ok(trimmed)
}

/// whisper.cpp emits the literal token `[BLANK_AUDIO]` (sometimes repeated) instead of an
/// empty string when it hears silence — callers treat an empty transcript as "nothing said",
/// so that sentinel must be normalized away here rather than leaking into the UI as if it
/// were real speech.
fn is_blank_audio(text: &str) -> bool {
    text.is_empty() || text.split_whitespace().all(|tok| tok.eq_ignore_ascii_case("[BLANK_AUDIO]"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_blank_audio_variants() {
        assert!(is_blank_audio(""));
        assert!(is_blank_audio("[BLANK_AUDIO]"));
        assert!(is_blank_audio("[blank_audio]"));
        assert!(is_blank_audio("[BLANK_AUDIO] [BLANK_AUDIO]"));
    }

    #[test]
    fn real_speech_is_not_blank_audio() {
        assert!(!is_blank_audio("turn on the wifi"));
        assert!(!is_blank_audio("[BLANK_AUDIO] but then I said something"));
    }
}
