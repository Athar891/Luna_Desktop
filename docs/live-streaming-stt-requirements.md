# Requirement: Live-Streaming Speech-to-Text in Chat Composer

**Status:** Draft — for review, not yet implemented
**Owner:** Luna voice dictation feature
**Relates to:** `src-tauri/src/voice/mod.rs`, `src/state/voiceStore.ts`, `src/views/ChatView.tsx`

## 1. Problem statement

Today, dictation is **push-to-talk, batch-mode**: click the mic → speak → click again to stop → the *entire* recording is transcribed in one whisper.cpp call → the full text lands in the input box at once. The user gets no feedback during recording other than a pulsing red icon.

The desired behavior is **live/streaming transcription**: as the user speaks, partial text should appear in the chat input incrementally — word by word or phrase by phrase — continuously updating while the mic is active, the same way live captions or Vapi-style streaming STT products behave. The user should never have to wait until they stop talking to see any text.

## 2. Expected behavior

- Clicking the mic button starts a recording session and immediately begins showing text in the input box as speech is recognized — not after the session ends.
- Text updates continuously during the session: new words/phrases append to what's already shown, without the whole box flashing or resetting.
- Stopping the mic (click again) finalizes the transcript in place — whatever's currently shown becomes the final input content. No separate "final transcription" step or delay after stopping.
- The user can keep typing/editing manually at any point; dictation should insert at the cursor or append, not fight with manual edits mid-session (see edge cases).
- Silence during an active session does not stop or reset transcription — it just pauses new output until speech resumes.

## 3. Technical approach

Whisper.cpp has no true incremental/streaming decode API — the standard pattern for "live" whisper transcription is a **rolling re-inference loop**:

1. Continue capturing raw audio into a growing buffer (as today, via `cpal`).
2. On a fixed interval (e.g., every 500–800ms) while recording is active, run whisper inference on the **audio captured so far** (or a sliding window: last N seconds + a small overlap with the previous window for context continuity).
3. Emit the updated transcript as a partial-result event to the frontend, which replaces the "live" portion of the input box (not appends blindly — each pass re-transcribes the whole buffer/window, so the emitted text is the full current transcript, not a delta).
4. On stop, run one final full-buffer pass for the most accurate final transcript (short buffers benefit from a final higher-quality decode), then emit a "final" event.

This means:
- **whisper.cpp will run many times per session** (every ~0.5–0.8s), not once — CPU cost scales with session length × decode frequency. This is the central performance risk (see §6).
- Two viable window strategies:
  - **Growing-buffer**: always transcribe from t=0. Simple, accurate, but decode time grows with session length (a 30s dictation could take several seconds per pass by the end) — will start lagging behind real-time.
  - **Sliding-window**: transcribe only the last ~5-8s + a short overlap for context. Bounded decode time regardless of session length, but can lose cross-window context (a word split across window boundaries, or a long sentence's beginning "aging out"). This is what most real-time whisper demos use.
  - **Recommendation: sliding window**, since push-to-talk dictation sessions in this product are typically short prompts (a sentence or two), not long-form dictation, so window loss risk is low and latency matters more.

## 4. UI states

| State | Composer appearance |
|---|---|
| Idle | Normal placeholder, mic icon neutral |
| Recording, no speech yet | Red pulsing mic, placeholder → "Listening — speak now…" (as today) |
| Recording, partial transcript available | Placeholder replaced by live partial text, visually distinguished from committed text (e.g., slightly muted/italic) so the user knows it's still being refined |
| Recording stopped, finalizing | Brief "finalizing…" state while the final higher-quality pass runs (should be short, ideally <1s for a short utterance) |
| Finalized | Final text lands in the input as plain, editable text — identical to manually typed text |
| Error (mic blocked, model missing, etc.) | Same toast-based error handling as today |

## 5. Edge cases

- **User types manually while dictation is active.** Decide: either (a) disable manual typing while recording (simplest, matches current push-to-talk exclusivity), or (b) merge dictation output with manual edits (fragile — recommend (a) for v1).
- **User stops mic mid-word.** The final pass should still produce a clean partial word or drop it; don't let a truncated phoneme corrupt the final text.
- **Long silence mid-session.** Partial transcript should stay stable (not flicker/reset) during silence; only update when whisper actually detects new speech content in the window.
- **Very short utterances (<1s of speech).** First partial pass may fire before enough audio exists for whisper to produce meaningful output — suppress empty/garbage partials rather than flashing `[BLANK_AUDIO]`-style artifacts into the input box.
- **Rapid start/stop (user taps mic accidentally).** Don't leave a dangling inference task running after stop; cancel/ignore in-flight partial passes once stop is requested.
- **Model not yet downloaded.** Same one-time download flow as today, gating the first recording session.
- **CPU contention.** If a chat response is streaming from Ollama *and* the user starts dictating simultaneously, both compete for CPU. Decide whether to block simultaneous mic+chat-generation or just accept slower partials during that overlap (recommend: allow it, but no special handling needed for v1 — same machine, same constraint as today).
- **Re-opening the same conversation/window after a partial session was abandoned.** No partial state should leak into a new session — always start clean.

## 6. Performance risk (the load-bearing unknown)

This is the main reason this is being scoped as a requirements doc first rather than implemented directly: whisper.cpp on CPU (via `whisper-rs`, `tiny.en` model) needs to complete each rolling pass **faster than the interval between passes**, or partials will visibly lag behind speech. On the reference hardware used during development, a single full-buffer decode of a few seconds of audio took a noticeable fraction of a second to a couple of seconds — acceptable for one-shot dictation, untested for repeated every-500ms invocation. Before committing to a UX polish pass, we need to prototype the raw loop (steps 1–3 in §3) and measure:
- Actual wall-clock time per rolling decode pass at the target window size (~5-8s).
- Whether tiny.en keeps up in real time on this hardware, or whether pass frequency needs to be reduced (e.g., every 1.5–2s instead of 0.5–0.8s), which would make it feel less "live" but still far better than the current all-at-once behavior.
- Whether a smaller window (~3s) trades acceptable context loss for meaningfully faster passes.

If tiny.en can't keep up, fallback options in priority order: (a) increase the interval between passes (less "live" but still incremental), (b) reduce window size further, (c) accept periodic partial updates (e.g., every 1-2s) as "good enough streaming" rather than true word-by-word — this is still a large UX improvement over today's all-at-once behavior even if it's not literally per-word.

## 7. Implementation sketch (for the follow-up implementation pass)

**Backend (`src-tauri/src/voice/mod.rs`):**
- Extend `RecordingHandle` to also expose a way to read the buffer's current contents without stopping the stream (already possible — `buffer: Arc<Mutex<Vec<f32>>>` can be cloned/read from a separate task).
- New command `start_live_transcription()`: starts recording (as today) *and* spawns a `tokio::task` that, every N ms, takes a snapshot of the last-K-seconds window from the buffer, runs `voice::transcribe()` on it (already CPU-bound — must run via `spawn_blocking` per existing pattern), and emits a `voice:partial-transcript` event with the text.
- `stop_recording_and_transcribe()` stays mostly as-is for the final pass, but should also signal the polling task to stop before running the final decode.
- Need a stop-flag (e.g., `Arc<AtomicBool>`) shared between the polling task and the stop command, since the existing `mpsc` stop channel is consumed once by the audio-capture thread already.

**Frontend (`src/state/voiceStore.ts`, `src/views/ChatView.tsx`):**
- Listen for `voice:partial-transcript` events while `recording: true`; update a new `partialTranscript` field in the store.
- `ChatView`'s input should render `partialTranscript` when present (read-only feel — muted styling) instead of the static "Listening — speak now…" placeholder once partial text exists.
- On stop, replace `partialTranscript` with the final transcribed text and commit it into `input` (same as today's `setInput` call), clearing `partialTranscript`.

## 8. Open questions for product/design sign-off

1. Is a ~1-2s update cadence (if tiny.en can't sustain faster) an acceptable definition of "live" for this feature, or is sub-second cadence a hard requirement?
2. Should manual typing be disabled during an active dictation session (recommended for v1) or should the two be mergeable?
3. Should partial (unfinalized) text be visually distinguished from committed text (e.g., muted/italic) so users understand it may still change?
