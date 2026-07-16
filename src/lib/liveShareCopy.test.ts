import { describe, expect, it } from "vitest";
import { isUrgentPresentation, liveSharePresentationCopy } from "./liveShareCopy";
import type { LiveSharePresentation } from "./ipc";

const ALL_STATES: LiveSharePresentation[] = [
  "idle",
  "selecting_source",
  "connecting",
  "ready",
  "listening",
  "thinking",
  "speaking",
  "guiding",
  "recovering_capture",
  "ending",
  "failed",
];

const FORBIDDEN_TECHNICAL_TERMS = [
  "CaptureSourceNotFound",
  "AXSnapshotError",
  "WebSocketError",
  "TCC",
  "generation",
  "response.create",
  "SessionPhase",
  "Rust",
];

describe("liveSharePresentationCopy", () => {
  it("returns a non-empty string for every presentation state except idle", () => {
    for (const state of ALL_STATES) {
      const copy = liveSharePresentationCopy(state);
      if (state === "idle") {
        expect(copy).toBe("");
      } else {
        expect(copy.length).toBeGreaterThan(0);
      }
    }
  });

  it("matches the exact spec copy for every state", () => {
    expect(liveSharePresentationCopy("selecting_source")).toBe("Choose a screen or window");
    expect(liveSharePresentationCopy("connecting")).toBe("Connecting…");
    expect(liveSharePresentationCopy("ready")).toBe("How can I help?");
    expect(liveSharePresentationCopy("listening")).toBe("Listening…");
    expect(liveSharePresentationCopy("thinking")).toBe("Looking at your screen…");
    expect(liveSharePresentationCopy("speaking")).toBe("Luna is speaking");
    expect(liveSharePresentationCopy("guiding")).toBe("Guiding you");
    expect(liveSharePresentationCopy("recovering_capture")).toBe("Reconnecting to screen…");
    expect(liveSharePresentationCopy("ending")).toBe("Finishing session…");
  });

  it("never renders a technical/backend term for any state", () => {
    for (const state of ALL_STATES) {
      const copy = liveSharePresentationCopy(state);
      for (const term of FORBIDDEN_TECHNICAL_TERMS) {
        expect(copy).not.toContain(term);
      }
    }
  });
});

describe("isUrgentPresentation", () => {
  it("flags ending, failed, and recovering_capture as urgent", () => {
    expect(isUrgentPresentation("ending")).toBe(true);
    expect(isUrgentPresentation("failed")).toBe(true);
    expect(isUrgentPresentation("recovering_capture")).toBe(true);
  });

  it("does not flag ordinary conversational states as urgent (spec: no Listening/Thinking spam)", () => {
    expect(isUrgentPresentation("listening")).toBe(false);
    expect(isUrgentPresentation("thinking")).toBe(false);
    expect(isUrgentPresentation("speaking")).toBe(false);
    expect(isUrgentPresentation("guiding")).toBe(false);
    expect(isUrgentPresentation("ready")).toBe(false);
  });
});
