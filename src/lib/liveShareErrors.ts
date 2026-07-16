import type { StartVoiceLiveShareOutcome } from "./ipc";

export interface LiveShareErrorPresentation {
  icon: "shield" | "x";
  title: string;
  message: string;
  /** Present only for actionable permission errors — label + which privacy pane to open. */
  action?: { label: string; pane: "screen_recording" | "microphone" };
}

/** Phase 9G: the single typed mapping from a `start_live_share_v2` outcome to user-facing copy
 *  (spec §18). `Started`/`Cancelled` are not errors and return `null` — the caller must not show
 *  a toast for either (cancellation is a normal user action, never a failure). Every other case
 *  produces exactly one primary user-facing notification; raw Rust error strings only ever
 *  appear inside `Failed.message`, which is already a human-readable string by the time it
 *  reaches here (see `StartVoiceLiveShareOutcome`'s own Rust-side docs) — never a Debug-formatted
 *  internal error. */
export function liveShareStartErrorPresentation(outcome: StartVoiceLiveShareOutcome): LiveShareErrorPresentation | null {
  switch (outcome.kind) {
    case "Started":
    case "Cancelled":
      return null;
    case "MissingApiKey":
      return { icon: "x", title: "Add your OpenAI key first", message: "Live Share needs an OpenAI API key — add one in Settings." };
    case "PermissionDenied":
      return permissionDeniedPresentation(outcome.permission);
    case "Failed":
      return { icon: "x", title: "Couldn't start Live Share", message: outcome.message };
  }
}

function permissionDeniedPresentation(permission: string): LiveShareErrorPresentation {
  if (permission === "microphone") {
    return {
      icon: "shield",
      title: "Microphone Permission Required",
      message: "Luna needs microphone access for Live Share's voice conversation.",
      action: { label: "Open System Settings", pane: "microphone" },
    };
  }
  // "screen_recording" is the only permission kind the backend produces today; any other/unknown
  // value still degrades to the same actionable copy rather than a raw technical string.
  return {
    icon: "shield",
    title: "Screen Recording Permission Required",
    message: "Luna needs permission to see the screen or window you choose.",
    action: { label: "Open System Settings", pane: "screen_recording" },
  };
}
