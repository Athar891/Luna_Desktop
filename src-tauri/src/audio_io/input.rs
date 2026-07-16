//! Continuous microphone pump for the Live Share voice session.
//!
//! Shape mirrors `voice::start_recording` (dedicated thread owns the cpal stream because cpal
//! streams are not `Send`; readiness handshake over a std channel), but the data path is
//! streaming: device-rate mono float blocks are resampled to 24 kHz PCM16 and forwarded over an
//! unbounded tokio channel in ~[`CHUNK_MS`] chunks, then dropped. Nothing is accumulated, so an
//! hour-long session holds a constant few kilobytes of audio in memory and no recording ever
//! exists to persist.

use super::{f32_to_pcm16, REALTIME_SAMPLE_RATE};
use crate::voice::resample_linear;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::mpsc;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

/// Forwarding granularity. 40 ms ≈ 960 samples at 24 kHz — small enough for sub-100 ms
/// speech-start latency into the Realtime VAD, large enough that the websocket isn't spammed
/// with hundreds of tiny frames per second.
const CHUNK_MS: u32 = 40;

/// A live microphone stream. Dropping it (or calling [`stop`](Self::stop)) tears the cpal
/// stream down; the receiver returned by [`start`](Self::start) then yields `None`.
pub struct MicStream {
    stop_tx: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MicStream {
    /// Opens the default input device and starts forwarding 24 kHz mono PCM16 chunks.
    ///
    /// Supports `F32` and `I16` device formats (the two formats real macOS input devices
    /// report); anything else errors honestly rather than guessing at a conversion.
    pub fn start() -> Result<(Self, UnboundedReceiver<Vec<i16>>), String> {
        let (chunk_tx, chunk_rx) = unbounded_channel::<Vec<i16>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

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
            let device_rate = config.sample_rate().0;
            let channels = config.channels() as usize;
            let sample_format = config.sample_format();

            let err_fn = |err: cpal::StreamError| eprintln!("live share mic stream error: {err}");
            let mut chunker = Chunker::new(device_rate, channels, chunk_tx);

            let stream = match sample_format {
                cpal::SampleFormat::F32 => device.build_input_stream(
                    &config.into(),
                    move |data: &[f32], _: &cpal::InputCallbackInfo| chunker.push_f32(data),
                    err_fn,
                    None,
                ),
                cpal::SampleFormat::I16 => device.build_input_stream(
                    &config.into(),
                    move |data: &[i16], _: &cpal::InputCallbackInfo| chunker.push_i16(data),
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
            Ok(Ok(())) => Ok((Self { stop_tx, thread: Some(thread) }, chunk_rx)),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("Microphone thread exited unexpectedly.".into()),
        }
    }

    /// Stops capture and joins the stream thread. Idempotent; also runs on drop.
    pub fn stop(&mut self) {
        let _ = self.stop_tx.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for MicStream {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Pure accumulate-downmix-resample-forward state machine, separated from the cpal shell so it
/// is testable without an audio device (same pattern as `screen_state::ScreenStateTracker`).
struct Chunker {
    device_rate: u32,
    channels: usize,
    /// Device-rate mono float staging buffer; drained every time a full chunk is available.
    staging: Vec<f32>,
    /// Device-rate samples per forwarded chunk.
    chunk_samples: usize,
    tx: UnboundedSender<Vec<i16>>,
}

impl Chunker {
    fn new(device_rate: u32, channels: usize, tx: UnboundedSender<Vec<i16>>) -> Self {
        let chunk_samples = (device_rate as usize * CHUNK_MS as usize) / 1000;
        Self { device_rate, channels, staging: Vec::with_capacity(chunk_samples * 2), chunk_samples: chunk_samples.max(1), tx }
    }

    fn push_f32(&mut self, data: &[f32]) {
        if self.channels > 1 {
            self.staging.extend(data.chunks(self.channels).map(|frame| frame.iter().sum::<f32>() / self.channels as f32));
        } else {
            self.staging.extend_from_slice(data);
        }
        self.drain_full_chunks();
    }

    fn push_i16(&mut self, data: &[i16]) {
        if self.channels > 1 {
            self.staging.extend(
                data.chunks(self.channels).map(|frame| frame.iter().map(|&s| s as f32 / i16::MAX as f32).sum::<f32>() / self.channels as f32),
            );
        } else {
            self.staging.extend(data.iter().map(|&s| s as f32 / i16::MAX as f32));
        }
        self.drain_full_chunks();
    }

    fn drain_full_chunks(&mut self) {
        while self.staging.len() >= self.chunk_samples {
            let block: Vec<f32> = self.staging.drain(..self.chunk_samples).collect();
            let resampled = resample_linear(&block, self.device_rate, REALTIME_SAMPLE_RATE);
            // Receiver dropped means the session is tearing down — silently stop forwarding;
            // the stream itself is torn down by MicStream::stop momentarily.
            let _ = self.tx.send(f32_to_pcm16(&resampled));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain(rx: &mut UnboundedReceiver<Vec<i16>>) -> Vec<Vec<i16>> {
        let mut out = Vec::new();
        while let Ok(chunk) = rx.try_recv() {
            out.push(chunk);
        }
        out
    }

    #[test]
    fn forwards_full_chunks_at_realtime_rate() {
        let (tx, mut rx) = unbounded_channel();
        // 48 kHz mono: one 40 ms chunk = 1920 device samples → 960 samples at 24 kHz.
        let mut chunker = Chunker::new(48_000, 1, tx);
        chunker.push_f32(&vec![0.25; 1920]);
        let chunks = drain(&mut rx);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 960);
    }

    #[test]
    fn holds_partial_chunks_until_complete() {
        let (tx, mut rx) = unbounded_channel();
        let mut chunker = Chunker::new(48_000, 1, tx);
        chunker.push_f32(&vec![0.1; 1000]);
        assert!(drain(&mut rx).is_empty(), "partial chunk must not be forwarded");
        chunker.push_f32(&vec![0.1; 920]);
        assert_eq!(drain(&mut rx).len(), 1);
    }

    #[test]
    fn downmixes_stereo_input() {
        let (tx, mut rx) = unbounded_channel();
        // 24 kHz stereo so no resampling obscures values: chunk = 960 mono samples.
        let mut chunker = Chunker::new(24_000, 2, tx);
        let mut frames = Vec::new();
        for _ in 0..960 {
            frames.extend_from_slice(&[1.0f32, 0.0]); // downmix → 0.5
        }
        chunker.push_f32(&frames);
        let chunks = drain(&mut rx);
        assert_eq!(chunks.len(), 1);
        let expected = (0.5f32 * i16::MAX as f32) as i16;
        assert!(chunks[0].iter().all(|&s| (s - expected).abs() <= 1), "stereo frames downmix to their mean");
    }

    #[test]
    fn i16_input_is_normalized() {
        let (tx, mut rx) = unbounded_channel();
        let mut chunker = Chunker::new(24_000, 1, tx);
        chunker.push_i16(&vec![i16::MAX; 960]);
        let chunks = drain(&mut rx);
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].iter().all(|&s| s >= i16::MAX - 1), "full-scale i16 survives the f32 hop");
    }
}
