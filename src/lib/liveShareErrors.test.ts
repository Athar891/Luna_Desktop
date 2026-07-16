import { describe, expect, it } from "vitest";
import { liveShareStartErrorPresentation } from "./liveShareErrors";
import type { StartVoiceLiveShareOutcome } from "./ipc";

describe("liveShareStartErrorPresentation", () => {
  it("returns null for Started (not an error)", () => {
    expect(liveShareStartErrorPresentation({ kind: "Started", session_id: "s1" })).toBeNull();
  });

  it("returns null for Cancelled — picker cancellation must never be presented as a failure", () => {
    expect(liveShareStartErrorPresentation({ kind: "Cancelled" })).toBeNull();
  });

  it("maps MissingApiKey to actionable, human-readable copy", () => {
    const presentation = liveShareStartErrorPresentation({ kind: "MissingApiKey" });
    expect(presentation).not.toBeNull();
    expect(presentation!.title).toMatch(/OpenAI key/i);
    expect(presentation!.action).toBeUndefined();
  });

  it("maps PermissionDenied(screen_recording) to the Screen Recording copy with an Open System Settings action", () => {
    const presentation = liveShareStartErrorPresentation({ kind: "PermissionDenied", permission: "screen_recording" });
    expect(presentation).not.toBeNull();
    expect(presentation!.title).toBe("Screen Recording Permission Required");
    expect(presentation!.action).toEqual({ label: "Open System Settings", pane: "screen_recording" });
  });

  it("maps PermissionDenied(microphone) to the Microphone copy with an Open System Settings action", () => {
    const presentation = liveShareStartErrorPresentation({ kind: "PermissionDenied", permission: "microphone" });
    expect(presentation).not.toBeNull();
    expect(presentation!.title).toBe("Microphone Permission Required");
    expect(presentation!.action).toEqual({ label: "Open System Settings", pane: "microphone" });
  });

  it("maps a generic Failed outcome to its message verbatim, never a raw Rust Debug string wrapper", () => {
    const outcome: StartVoiceLiveShareOutcome = { kind: "Failed", message: "Couldn't acquire the microphone." };
    const presentation = liveShareStartErrorPresentation(outcome);
    expect(presentation).not.toBeNull();
    expect(presentation!.message).toBe("Couldn't acquire the microphone.");
    expect(presentation!.title).toBe("Couldn't start Live Share");
  });

  it("every non-null presentation has both a title and a message", () => {
    const outcomes: StartVoiceLiveShareOutcome[] = [
      { kind: "MissingApiKey" },
      { kind: "PermissionDenied", permission: "screen_recording" },
      { kind: "PermissionDenied", permission: "microphone" },
      { kind: "Failed", message: "some internal detail" },
    ];
    for (const outcome of outcomes) {
      const presentation = liveShareStartErrorPresentation(outcome);
      expect(presentation!.title.length).toBeGreaterThan(0);
      expect(presentation!.message.length).toBeGreaterThan(0);
    }
  });
});
