use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use futures_util::StreamExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

const MODEL_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.en.bin";
const WHISPER_SAMPLE_RATE: u32 = 16000;

/// Rolling-window live transcription tuning. Measured on reference hardware: a 6s window
/// decodes in ~0.4-0.7s with tiny.en on CPU, comfortably under this interval.
const ROLLING_WINDOW_SECS: f32 = 6.0;
const ROLLING_INTERVAL_MS: u64 = 1000;

pub fn model_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?.join("models");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("ggml-tiny.en.bin"))
}

pub async fn download_model(app: &AppHandle, window: &tauri::Window) -> Result<(), String> {
    let path = model_path(app)?;
    if path.exists() {
        return Ok(());
    }
    let tmp_path = path.with_extension("bin.part");

    let client = reqwest::Client::new();
    let resp = client.get(MODEL_URL).send().await.map_err(|e| e.to_string())?;
    let total = resp.content_length();

    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::File::create(&tmp_path).await.map_err(|e| e.to_string())?;
    let mut stream = resp.bytes_stream();
    let mut downloaded: u64 = 0;

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        file.write_all(&chunk).await.map_err(|e| e.to_string())?;
        downloaded += chunk.len() as u64;
        let pct = total.map(|t| (downloaded as f64 / t as f64) * 100.0);
        let _ = window.emit("whisper:download-progress", serde_json::json!({ "pct": pct, "done": false }));
    }

    tokio::fs::rename(&tmp_path, &path).await.map_err(|e| e.to_string())?;
    let _ = window.emit("whisper:download-progress", serde_json::json!({ "pct": 100.0, "done": true }));
    Ok(())
}

/// Simple linear-interpolation resample — good enough for speech input into whisper.cpp
/// without pulling in a full sinc-based resampling dependency.
pub fn resample_linear(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if from_rate == to_rate || input.is_empty() {
        return input.to_vec();
    }
    let ratio = from_rate as f64 / to_rate as f64;
    let out_len = (input.len() as f64 / ratio) as usize;
    let mut output = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_pos = i as f64 * ratio;
        let idx = src_pos as usize;
        let frac = (src_pos - idx as f64) as f32;
        let s0 = input.get(idx).copied().unwrap_or(0.0);
        let s1 = input.get(idx + 1).copied().unwrap_or(s0);
        output.push(s0 + (s1 - s0) * frac);
    }
    output
}

pub struct RecordingHandle {
    stop_tx: mpsc::Sender<()>,
    pub(crate) buffer: Arc<Mutex<Vec<f32>>>,
    pub(crate) sample_rate: Arc<Mutex<u32>>,
    pub(crate) live_stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

pub fn start_recording() -> Result<RecordingHandle, String> {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let sample_rate = Arc::new(Mutex::new(WHISPER_SAMPLE_RATE));
    let live_stop = Arc::new(AtomicBool::new(false));
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

    let buffer_for_thread = buffer.clone();
    let sample_rate_for_thread = sample_rate.clone();

    let thread = std::thread::spawn(move || {
        let host = cpal::default_host();
        let device = match host.default_input_device() {
            Some(d) => d,
            None => {
                let _ = ready_tx.send(Err("No microphone found on this device.".into()));
                return;
            }
        };
        let config = match device.default_input_config() {
            Ok(c) => c,
            Err(e) => {
                let _ = ready_tx.send(Err(format!("Couldn't read microphone config: {e}")));
                return;
            }
        };
        *sample_rate_for_thread.lock().unwrap() = config.sample_rate().0;
        let channels = config.channels() as usize;
        let sample_format = config.sample_format();

        let buf_for_cb = buffer_for_thread.clone();
        let err_fn = |err: cpal::StreamError| eprintln!("audio input stream error: {err}");

        let stream = match sample_format {
            cpal::SampleFormat::F32 => device.build_input_stream(
                &config.into(),
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    push_samples(&buf_for_cb, data, channels);
                },
                err_fn,
                None,
            ),
            other => {
                let _ = ready_tx.send(Err(format!("Unsupported microphone sample format: {other:?}")));
                return;
            }
        };

        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                let _ = ready_tx.send(Err(format!("Mic blocked — allow microphone access, then try again. ({e})")));
                return;
            }
        };

        if let Err(e) = stream.play() {
            let _ = ready_tx.send(Err(e.to_string()));
            return;
        }

        let _ = ready_tx.send(Ok(()));
        let _ = stop_rx.recv();
        drop(stream);
    });

    match ready_rx.recv() {
        Ok(Ok(())) => Ok(RecordingHandle { stop_tx, buffer, sample_rate, live_stop, thread }),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("Recording thread exited unexpectedly.".into()),
    }
}

fn push_samples(buffer: &Arc<Mutex<Vec<f32>>>, data: &[f32], channels: usize) {
    let mut buf = buffer.lock().unwrap();
    if channels > 1 {
        buf.extend(data.chunks(channels).map(|frame| frame.iter().sum::<f32>() / channels as f32));
    } else {
        buf.extend_from_slice(data);
    }
}

pub fn stop_recording(handle: RecordingHandle) -> (Vec<f32>, u32) {
    let _ = handle.stop_tx.send(());
    let _ = handle.thread.join();
    let samples = handle.buffer.lock().unwrap().clone();
    let rate = *handle.sample_rate.lock().unwrap();
    (samples, rate)
}

fn transcribe_with_context(ctx: &WhisperContext, samples: &[f32]) -> Result<String, String> {
    let mut state = ctx.create_state().map_err(|e| e.to_string())?;
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_language(Some("en"));
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    state.full(params, samples).map_err(|e| e.to_string())?;

    let num_segments = state.full_n_segments().map_err(|e| e.to_string())?;
    let mut text = String::new();
    for i in 0..num_segments {
        text.push_str(&state.full_get_segment_text(i).map_err(|e| e.to_string())?);
    }
    Ok(text)
}

pub fn transcribe(model_path: &Path, samples_16k_mono: &[f32]) -> Result<String, String> {
    let ctx = WhisperContext::new_with_params(&model_path.to_string_lossy(), WhisperContextParameters::default())
        .map_err(|e| format!("Couldn't load speech model: {e}"))?;
    transcribe_with_context(&ctx, samples_16k_mono)
}

/// Rolling-window live transcription: re-decodes the last `ROLLING_WINDOW_SECS` of captured
/// audio every `ROLLING_INTERVAL_MS`, emitting `voice:partial-transcript` with the current
/// best-guess text. This is not true incremental decoding (whisper.cpp has no such API) —
/// each pass re-transcribes the whole window, so the emitted text replaces, not appends to,
/// whatever the frontend showed before.
pub async fn run_live_transcription(
    window: tauri::Window,
    model_path: PathBuf,
    buffer: Arc<Mutex<Vec<f32>>>,
    sample_rate: Arc<Mutex<u32>>,
    stop_flag: Arc<AtomicBool>,
) {
    let ctx = match tokio::task::spawn_blocking(move || {
        WhisperContext::new_with_params(&model_path.to_string_lossy(), WhisperContextParameters::default())
    })
    .await
    {
        Ok(Ok(ctx)) => Arc::new(ctx),
        // Model missing or failed to load: no live partials, but the final full-buffer pass
        // in stop_recording_and_transcribe will still surface the real error to the user.
        _ => return,
    };

    let mut last_emitted = String::new();
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(ROLLING_INTERVAL_MS)).await;
        if stop_flag.load(Ordering::SeqCst) {
            break;
        }

        let (snapshot, rate) = {
            let buf = match buffer.lock() {
                Ok(b) => b.clone(),
                Err(_) => break,
            };
            let rate = sample_rate.lock().map(|r| *r).unwrap_or(WHISPER_SAMPLE_RATE);
            (buf, rate)
        };
        if snapshot.len() < (rate as usize / 2) {
            continue; // less than ~0.5s captured — not worth decoding yet
        }

        let window_samples = (ROLLING_WINDOW_SECS * rate as f32) as usize;
        let windowed = if snapshot.len() > window_samples { snapshot[snapshot.len() - window_samples..].to_vec() } else { snapshot };
        let resampled = resample_linear(&windowed, rate, WHISPER_SAMPLE_RATE);

        let ctx_clone = ctx.clone();
        let result = tokio::task::spawn_blocking(move || transcribe_with_context(&ctx_clone, &resampled)).await;

        if let Ok(Ok(text)) = result {
            let trimmed = text.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("[BLANK_AUDIO]") && trimmed != last_emitted {
                last_emitted = trimmed.to_string();
                let _ = window.emit("voice:partial-transcript", serde_json::json!({ "text": trimmed }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_same_rate_is_noop() {
        let input = vec![0.1, 0.2, 0.3];
        assert_eq!(resample_linear(&input, 16000, 16000), input);
    }

    #[test]
    fn resample_downsamples_to_expected_length() {
        let input: Vec<f32> = (0..48000).map(|i| i as f32).collect();
        let out = resample_linear(&input, 48000, 16000);
        assert_eq!(out.len(), 16000);
    }

    #[test]
    fn push_samples_downmixes_stereo_to_mono() {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        push_samples(&buffer, &[1.0, 3.0, 2.0, 4.0], 2);
        assert_eq!(*buffer.lock().unwrap(), vec![2.0, 3.0]);
    }
}
