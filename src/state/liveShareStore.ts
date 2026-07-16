import { create } from "zustand";
import { getLiveShareV2Snapshot, onLiveShareV2CaptureLost, onLiveShareV2State, openPrivacySettings, startLiveShareV2, stopLiveShareV2, type VoiceSessionSnapshot } from "../lib/ipc";
import { liveShareStartErrorPresentation } from "../lib/liveShareErrors";
import { useToastStore } from "./toastStore";

/** Live Share 2.0 — voice-first, native-picker flow. Deliberately separate from the retired
 *  goal-first `guidanceStore`: no goal capture, no consent modal, no window-picker modal — the
 *  native macOS picker and the backend own that entirely. This store only mirrors the backend's
 *  own session snapshot and exposes `start`/`stop`. */

interface LiveShareState {
  snapshot: VoiceSessionSnapshot | null;
  starting: boolean;
  start: () => Promise<void>;
  stop: () => Promise<void>;
}

let unlisten: (() => void) | undefined;

/** Phase 9G session currency: the highest `generation` seen so far. A snapshot from an older
 *  generation than this must never overwrite a newer session's presentation state — mirrors the
 *  backend's own `LiveShareVoiceHostState`-assigned monotonic generation (see `ipc.ts`'s
 *  `VoiceSessionSnapshot` docs). Reset is unnecessary: generations only increase for the lifetime
 *  of the app, so a plain running max is sufficient and simpler than per-session bookkeeping. */
let highestGenerationSeen = 0;

export type IncomingSnapshotDecision = { apply: false } | { apply: true; nextHighestGeneration: number; nextSnapshot: VoiceSessionSnapshot | null };

/** Pure currency/dismissal reducer, extracted so it's directly unit-testable without mocking
 *  Tauri's `listen` (spec §24 test "stale_session_event_cannot_mutate_new_session_presentation" /
 *  §25 test "stale session presentation event is ignored"). See `ensureSubscribed`'s listener for
 *  the one caller, and the module doc above for why `stopped` clears while `failed` does not. */
export function reduceIncomingSnapshot(snapshot: VoiceSessionSnapshot, highestGenerationSeenSoFar: number): IncomingSnapshotDecision {
  if (snapshot.generation < highestGenerationSeenSoFar) return { apply: false }; // stale session event — ignored
  const nextSnapshot = snapshot.phase === "stopped" ? null : snapshot;
  return { apply: true, nextHighestGeneration: snapshot.generation, nextSnapshot };
}

async function ensureSubscribed() {
  if (unlisten) return;
  unlisten = await onLiveShareV2State((snapshot) => {
    const decision = reduceIncomingSnapshot(snapshot, highestGenerationSeen);
    if (!decision.apply) return;
    highestGenerationSeen = decision.nextHighestGeneration;
    // `stopped` (normal/automatic termination) clears the surface immediately — Idle. `failed`
    // is deliberately kept (not cleared here): the control surface renders `presentation ===
    // "failed"` with its mapped user-facing message and Stop remains the dismissal action (which
    // already clears `snapshot` in `stop()`'s own `finally` below). This fixes the previous
    // inconsistency where the in-chat pill (unlike the native overlay pill) never cleared on any
    // terminal phase, and avoids the opposite bug of silently hiding a failure with no chance to
    // show the user what happened.
    useLiveShareStore.setState({ snapshot: decision.nextSnapshot });
  });
  // Phase 9F.S3: a one-shot, metadata-only signal that bounded capture-source recovery was
  // exhausted — the voice conversation itself keeps running (the backend never stops the
  // session for this), so this only ever shows a toast, never clears `snapshot`. Never
  // unsubscribed for the same reason `unlisten` above isn't either — both live for the app's
  // lifetime, matching this store's existing subscription convention.
  await onLiveShareV2CaptureLost(() => {
    useToastStore.getState().show("x", "Lost access to that window", "Choose a screen or window again to keep guiding you.");
  });
}

export const useLiveShareStore = create<LiveShareState>((set, get) => ({
  snapshot: null,
  starting: false,

  start: async () => {
    if (get().starting || get().snapshot) return; // one active session at a time
    set({ starting: true });
    await ensureSubscribed();
    try {
      const outcome = await startLiveShareV2();
      const presentation = liveShareStartErrorPresentation(outcome);
      if (presentation) {
        const action = presentation.action
          ? { label: presentation.action.label, onClick: () => void openPrivacySettings(presentation.action!.pane) }
          : undefined;
        useToastStore.getState().show(presentation.icon, presentation.title, presentation.message, action);
        console.info(`[LIVE_V2_UX_DIAG] event=user_facing_error_presented kind=${outcome.kind}`);
      }
      // "Started": the real snapshot arrives via the event bridge moments later, nothing to set
      // here. "Cancelled": a normal user action — `liveShareStartErrorPresentation` already
      // returns null for it, so no toast/LIVE flash happens above.
    } catch (e) {
      useToastStore.getState().show("x", "Couldn't start Live Share", String(e));
    } finally {
      set({ starting: false });
    }
  },

  stop: async () => {
    try {
      await stopLiveShareV2();
    } catch (e) {
      useToastStore.getState().show("x", "Couldn't stop Live Share", String(e));
    } finally {
      set({ snapshot: null });
    }
  },
}));

/** Rehydrates from a session already running when the window (re)loads — mirrors the old
 *  guidanceStore's `rehydrateLiveShareSession` pattern. */
export async function rehydrateLiveShareV2(): Promise<void> {
  await ensureSubscribed();
  try {
    const snapshot = await getLiveShareV2Snapshot();
    if (snapshot && snapshot.phase !== "stopped") {
      if (snapshot.generation > highestGenerationSeen) highestGenerationSeen = snapshot.generation;
      useLiveShareStore.setState({ snapshot });
    }
  } catch {
    // No active session — nothing to rehydrate.
  }
}
