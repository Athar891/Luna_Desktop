//! Speaker playback for Realtime assistant audio and Settings voice previews.
//!
//! Two layers, same split as `input.rs`:
//!
//! - [`PlaybackQueue`]: a pure, lock-friendly state machine — enqueue tagged PCM, fill device
//!   buffers, flush instantly on barge-in, and account *played* (not merely enqueued) duration
//!   per item. Fully deterministic and tested without any audio device.
//! - [`AudioPlayback`]: the thin cpal shell — a dedicated thread owns the output stream whose
//!   callback drains the shared queue.
//!
//! Played-duration accounting exists because the Realtime barge-in contract requires it: on
//! interruption the client must send `conversation.item.truncate` with the milliseconds of
//! assistant audio the user actually heard, which only the device callback can know.

use super::{pcm16_to_f32, REALTIME_SAMPLE_RATE};
use crate::voice::resample_linear;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};
use tokio::sync::watch;

/// Played counters are kept for the current queue plus recently finished/flushed items (the
/// truncate call arrives *after* the flush that interrupted the item). Bounded so a long
/// session cannot grow the map: pruned to the most recent items on each enqueue.
const MAX_TRACKED_ITEMS: usize = 8;

struct Segment {
    item_id: String,
    samples: Vec<f32>,
    cursor: usize,
}

/// Pure playback state. All methods are brief and non-blocking — safe to call under a mutex
/// from both the audio callback and async control code.
pub struct PlaybackQueue {
    device_rate: u32,
    segments: Vec<Segment>,
    /// item_id → device-rate samples actually written to the device buffer.
    played_samples: HashMap<String, u64>,
    /// Enqueue order, oldest first — the pruning order for `played_samples`.
    tracked_order: Vec<String>,
}

impl PlaybackQueue {
    pub fn new(device_rate: u32) -> Self {
        Self { device_rate, segments: Vec::new(), played_samples: HashMap::new(), tracked_order: Vec::new() }
    }

    /// Appends device-rate float samples for `item_id` (consecutive enqueues for the same item
    /// are simply consecutive segments — ordering is the queue's ordering).
    pub fn enqueue(&mut self, item_id: &str, samples: Vec<f32>) {
        if samples.is_empty() {
            return;
        }
        if !self.played_samples.contains_key(item_id) {
            self.played_samples.insert(item_id.to_string(), 0);
            self.tracked_order.push(item_id.to_string());
            while self.tracked_order.len() > MAX_TRACKED_ITEMS {
                let evicted = self.tracked_order.remove(0);
                self.played_samples.remove(&evicted);
            }
        }
        self.segments.push(Segment { item_id: item_id.to_string(), samples, cursor: 0 });
    }

    /// Fills `out` from the queue (zero-filling any shortfall) and advances played counters.
    /// Returns `true` if the queue is empty *after* this fill (used for idle notification).
    pub fn fill(&mut self, out: &mut [f32]) -> bool {
        let mut written = 0;
        while written < out.len() && !self.segments.is_empty() {
            let segment = &mut self.segments[0];
            let available = segment.samples.len() - segment.cursor;
            let take = available.min(out.len() - written);
            out[written..written + take].copy_from_slice(&segment.samples[segment.cursor..segment.cursor + take]);
            segment.cursor += take;
            written += take;
            if let Some(count) = self.played_samples.get_mut(&segment.item_id) {
                *count += take as u64;
            }
            if segment.cursor == segment.samples.len() {
                self.segments.remove(0);
            }
        }
        out[written..].fill(0.0);
        self.segments.is_empty()
    }

    /// Drops all queued audio immediately (barge-in). Played counters survive — the truncate
    /// event for the interrupted item is sent after this.
    pub fn flush(&mut self) {
        self.segments.clear();
    }

    /// Milliseconds of `item_id` the user has actually heard.
    pub fn played_ms(&self, item_id: &str) -> u64 {
        self.played_samples.get(item_id).map(|&s| s * 1000 / self.device_rate as u64).unwrap_or(0)
    }

    pub fn is_idle(&self) -> bool {
        self.segments.is_empty()
    }
}

/// The playback surface the Live Share voice session (and voice preview) depends on —
/// deliberately narrow so tests can inject an in-memory fake instead of opening a real speaker
/// device, the same "trait + real + fake" seam used throughout this codebase
/// (`capture::CaptureBackend`, `vision::VisionProvider`, `overlay::NativeOverlayBackend`).
pub trait AudioSink: Send + Sync {
    fn enqueue_pcm16_24k(&self, item_id: &str, pcm: &[i16]);
    fn flush(&self);
    fn played_ms(&self, item_id: &str) -> u64;
    fn is_idle(&self) -> bool;
    fn subscribe_idle(&self) -> watch::Receiver<bool>;
}

impl AudioSink for AudioPlayback {
    fn enqueue_pcm16_24k(&self, item_id: &str, pcm: &[i16]) {
        AudioPlayback::enqueue_pcm16_24k(self, item_id, pcm)
    }
    fn flush(&self) {
        AudioPlayback::flush(self)
    }
    fn played_ms(&self, item_id: &str) -> u64 {
        AudioPlayback::played_ms(self, item_id)
    }
    fn is_idle(&self) -> bool {
        AudioPlayback::is_idle(self)
    }
    fn subscribe_idle(&self) -> watch::Receiver<bool> {
        AudioPlayback::subscribe_idle(self)
    }
}

/// A live speaker stream. All control operations act on the shared queue; the device callback
/// is the only reader. Dropping (or [`stop`](Self::stop)) tears the stream down.
pub struct AudioPlayback {
    queue: Arc<Mutex<PlaybackQueue>>,
    device_rate: u32,
    idle_rx: watch::Receiver<bool>,
    stop_tx: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AudioPlayback {
    /// Opens the default output device (F32 output — the universal macOS case; anything else
    /// errors honestly) and starts the drain callback.
    pub fn start() -> Result<Self, String> {
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(u32, u16), String>>();
        let (idle_tx, idle_rx) = watch::channel(true);

        // The queue is created on the stream thread (device rate isn't known until then), so
        // hand the Arc slot over and fill it during the readiness handshake.
        let queue_slot: Arc<Mutex<Option<Arc<Mutex<PlaybackQueue>>>>> = Arc::new(Mutex::new(None));
        let queue_slot_for_thread = queue_slot.clone();

        let thread = std::thread::spawn(move || {
            let host = cpal::default_host();
            let device = match host.default_output_device() {
                Some(d) => d,
                None => {
                    let _ = ready_tx.send(Err("No audio output device found.".into()));
                    return;
                }
            };
            let config = match device.default_output_config() {
                Ok(c) => c,
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("Couldn't read speaker config: {e}")));
                    return;
                }
            };
            if config.sample_format() != cpal::SampleFormat::F32 {
                let _ = ready_tx.send(Err(format!("Unsupported speaker sample format: {:?}", config.sample_format())));
                return;
            }
            let device_rate = config.sample_rate().0;
            let channels = config.channels();

            let queue = Arc::new(Mutex::new(PlaybackQueue::new(device_rate)));
            *queue_slot_for_thread.lock().unwrap() = Some(queue.clone());

            let err_fn = |err: cpal::StreamError| eprintln!("live share speaker stream error: {err}");
            let channels_usize = channels as usize;
            let mut mono_scratch: Vec<f32> = Vec::new();
            let mut was_idle = true;
            let stream = device.build_output_stream(
                &config.into(),
                move |out: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    let frames = out.len() / channels_usize.max(1);
                    mono_scratch.resize(frames, 0.0);
                    let now_idle = match queue.lock() {
                        Ok(mut q) => q.fill(&mut mono_scratch),
                        Err(_) => true,
                    };
                    for (frame_idx, frame) in out.chunks_mut(channels_usize.max(1)).enumerate() {
                        frame.fill(mono_scratch[frame_idx]);
                    }
                    if now_idle != was_idle {
                        was_idle = now_idle;
                        let _ = idle_tx.send(now_idle);
                    }
                },
                err_fn,
                None,
            );

            let stream = match stream {
                Ok(s) => s,
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("Couldn't open speaker stream: {e}")));
                    return;
                }
            };
            if let Err(e) = stream.play() {
                let _ = ready_tx.send(Err(e.to_string()));
                return;
            }

            let _ = ready_tx.send(Ok((device_rate, channels)));
            let _ = stop_rx.recv();
            drop(stream);
        });

        let (device_rate, _channels) = match ready_rx.recv() {
            Ok(Ok(info)) => info,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err("Speaker thread exited unexpectedly.".into()),
        };
        let queue = queue_slot.lock().map_err(|e| e.to_string())?.clone().ok_or("Speaker queue was not initialized.")?;

        Ok(Self { queue, device_rate, idle_rx, stop_tx, thread: Some(thread) })
    }

    /// Enqueues 24 kHz mono PCM16 (the Realtime output format) for playback, resampling to the
    /// device rate here — never inside the audio callback.
    pub fn enqueue_pcm16_24k(&self, item_id: &str, pcm: &[i16]) {
        let float = pcm16_to_f32(pcm);
        let resampled = resample_linear(&float, REALTIME_SAMPLE_RATE, self.device_rate);
        if let Ok(mut queue) = self.queue.lock() {
            queue.enqueue(item_id, resampled);
        }
    }

    /// Drops all pending audio instantly (barge-in / preview cancel). Played counters survive.
    pub fn flush(&self) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.flush();
        }
    }

    /// Milliseconds of `item_id` the user actually heard — the `conversation.item.truncate`
    /// payload value.
    pub fn played_ms(&self, item_id: &str) -> u64 {
        self.queue.lock().map(|q| q.played_ms(item_id)).unwrap_or(0)
    }

    pub fn is_idle(&self) -> bool {
        self.queue.lock().map(|q| q.is_idle()).unwrap_or(true)
    }

    /// Watch channel that flips to `true` when the queue drains (used to gate "goodbye finished
    /// playing → now stop the session"). Initial value is `true` (idle).
    pub fn subscribe_idle(&self) -> watch::Receiver<bool> {
        self.idle_rx.clone()
    }

    /// Stops playback and joins the stream thread. Idempotent; also runs on drop.
    pub fn stop(&mut self) {
        let _ = self.stop_tx.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for AudioPlayback {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_plays_queued_audio_in_order_and_zero_fills_shortfall() {
        let mut queue = PlaybackQueue::new(1000);
        queue.enqueue("a", vec![0.1; 3]);
        queue.enqueue("b", vec![0.2; 2]);
        let mut out = [9.9f32; 8];
        let idle = queue.fill(&mut out);
        assert!(idle);
        assert_eq!(&out[..3], &[0.1; 3]);
        assert_eq!(&out[3..5], &[0.2; 2]);
        assert_eq!(&out[5..], &[0.0; 3], "shortfall must be silence, not stale buffer contents");
    }

    #[test]
    fn played_ms_counts_only_audio_actually_filled() {
        // 1000 Hz device rate → 1 sample = 1 ms.
        let mut queue = PlaybackQueue::new(1000);
        queue.enqueue("item", vec![0.5; 500]);
        assert_eq!(queue.played_ms("item"), 0, "enqueued but unplayed audio is not 'heard'");
        let mut out = [0.0f32; 120];
        queue.fill(&mut out);
        assert_eq!(queue.played_ms("item"), 120);
    }

    #[test]
    fn flush_drops_pending_audio_but_keeps_played_counters() {
        let mut queue = PlaybackQueue::new(1000);
        queue.enqueue("item", vec![0.5; 500]);
        let mut out = [0.0f32; 200];
        queue.fill(&mut out);
        queue.flush();
        assert!(queue.is_idle());
        assert_eq!(queue.played_ms("item"), 200, "truncate needs the pre-flush played duration");
        let mut silent = [0.0f32; 50];
        assert!(queue.fill(&mut silent), "flushed queue plays silence");
    }

    #[test]
    fn fill_spans_multiple_calls_across_one_segment() {
        let mut queue = PlaybackQueue::new(1000);
        queue.enqueue("item", (0..10).map(|i| i as f32).collect());
        let mut first = [0.0f32; 4];
        assert!(!queue.fill(&mut first));
        let mut second = [0.0f32; 6];
        assert!(queue.fill(&mut second));
        assert_eq!(first, [0.0, 1.0, 2.0, 3.0]);
        assert_eq!(second, [4.0, 5.0, 6.0, 7.0, 8.0, 9.0]);
        assert_eq!(queue.played_ms("item"), 10);
    }

    #[test]
    fn tracked_item_counters_are_bounded() {
        let mut queue = PlaybackQueue::new(1000);
        for i in 0..(MAX_TRACKED_ITEMS + 3) {
            queue.enqueue(&format!("item-{i}"), vec![0.1; 4]);
        }
        assert_eq!(queue.played_samples.len(), MAX_TRACKED_ITEMS);
        assert!(!queue.played_samples.contains_key("item-0"), "oldest counters are evicted");
    }
}
