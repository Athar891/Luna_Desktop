import type { LiveSharePresentation } from "./ipc";

/** Phase 9G: the single status-copy map — every user-facing Live Share status string lives here,
 *  keyed by the one authoritative `presentation` label the backend computes (see
 *  `live_share::voice_session::presentation`). Never render Rust/technical terms
 *  (CaptureSourceNotFound, WebSocketError, TCC, generation, response.create, ...) — this map is
 *  the only place presentation state becomes user-facing text, so a technical leak would have to
 *  be introduced here, not scattered across components. */
export function liveSharePresentationCopy(presentation: LiveSharePresentation): string {
  switch (presentation) {
    case "idle":
      return "";
    case "selecting_source":
      return "Choose a screen or window";
    case "connecting":
      return "Connecting…";
    case "ready":
      return "How can I help?";
    case "listening":
      return "Listening…";
    case "thinking":
      return "Looking at your screen…";
    case "speaking":
      return "Luna is speaking";
    case "guiding":
      return "Guiding you";
    case "recovering_capture":
      return "Reconnecting to screen…";
    case "ending":
      return "Finishing session…";
    case "failed":
      return "Live Share ran into a problem and stopped.";
  }
}

/** Whether a presentation state is "important" enough to interrupt the restrained
 *  screen-reader-announcement throttle (spec §20: no Listening/Thinking spam, but a genuine
 *  state the user must not miss — e.g. the session ending or failing — should announce
 *  immediately rather than waiting out the debounce). */
export function isUrgentPresentation(presentation: LiveSharePresentation): boolean {
  return presentation === "ending" || presentation === "failed" || presentation === "recovering_capture";
}
