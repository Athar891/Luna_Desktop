import { describe, expect, it } from "vitest";
import { clampLevel, waveformModeFor } from "./Waveform";

describe("waveformModeFor", () => {
  it("maps listening and ready to the listening (energy-reactive) mode", () => {
    expect(waveformModeFor("listening")).toBe("listening");
    expect(waveformModeFor("ready")).toBe("listening");
  });

  it("maps speaking to the speaking (playback-state-reactive) mode", () => {
    expect(waveformModeFor("speaking")).toBe("speaking");
  });

  it("maps every other presentation state to idle", () => {
    const others: Parameters<typeof waveformModeFor>[0][] = ["idle", "selecting_source", "connecting", "thinking", "guiding", "recovering_capture", "ending", "failed"];
    for (const state of others) {
      expect(waveformModeFor(state)).toBe("idle");
    }
  });
});

describe("clampLevel", () => {
  it("passes through values already within 0..=1", () => {
    expect(clampLevel(0)).toBe(0);
    expect(clampLevel(0.5)).toBe(0.5);
    expect(clampLevel(1)).toBe(1);
  });

  it("clamps values above 1", () => {
    expect(clampLevel(1.5)).toBe(1);
    expect(clampLevel(1000)).toBe(1);
  });

  it("clamps negative values to 0", () => {
    expect(clampLevel(-0.3)).toBe(0);
    expect(clampLevel(-1000)).toBe(0);
  });

  it("treats non-finite input (NaN/Infinity) as 0 rather than propagating it into a layout dimension", () => {
    expect(clampLevel(Number.NaN)).toBe(0);
    expect(clampLevel(Number.POSITIVE_INFINITY)).toBe(0);
    expect(clampLevel(Number.NEGATIVE_INFINITY)).toBe(0);
  });
});
