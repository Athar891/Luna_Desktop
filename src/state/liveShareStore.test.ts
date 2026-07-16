import { describe, expect, it } from "vitest";
import { reduceIncomingSnapshot } from "./liveShareStore";
import type { VoiceSessionSnapshot } from "../lib/ipc";

function snapshot(overrides: Partial<VoiceSessionSnapshot> = {}): VoiceSessionSnapshot {
  return {
    session_id: "s1",
    generation: 1,
    phase: "active",
    activity: "listening",
    task_state: "idle",
    presentation: "listening",
    ...overrides,
  };
}

describe("reduceIncomingSnapshot", () => {
  it("applies a snapshot whose generation is newer than the highest seen", () => {
    const decision = reduceIncomingSnapshot(snapshot({ generation: 2 }), 1);
    expect(decision.apply).toBe(true);
    if (decision.apply) {
      expect(decision.nextHighestGeneration).toBe(2);
      expect(decision.nextSnapshot?.generation).toBe(2);
    }
  });

  it("applies a snapshot whose generation equals the highest seen (same session, later event)", () => {
    const decision = reduceIncomingSnapshot(snapshot({ generation: 3 }), 3);
    expect(decision.apply).toBe(true);
  });

  it("ignores a stale snapshot from an older generation than the highest seen", () => {
    const decision = reduceIncomingSnapshot(snapshot({ generation: 1 }), 5);
    expect(decision.apply).toBe(false);
  });

  it("clears the snapshot to null on phase 'stopped' (normal/automatic termination)", () => {
    const decision = reduceIncomingSnapshot(snapshot({ generation: 2, phase: "stopped", presentation: "idle" }), 1);
    expect(decision.apply).toBe(true);
    if (decision.apply) {
      expect(decision.nextSnapshot).toBeNull();
    }
  });

  it("keeps the snapshot (does not clear) on phase 'failed' so the Failed presentation can be shown", () => {
    const decision = reduceIncomingSnapshot(snapshot({ generation: 2, phase: "failed", presentation: "failed" }), 1);
    expect(decision.apply).toBe(true);
    if (decision.apply) {
      expect(decision.nextSnapshot).not.toBeNull();
      expect(decision.nextSnapshot?.presentation).toBe("failed");
    }
  });

  it("a stale (superseded) session's event can never mutate a newer session's currency", () => {
    // Simulates: session generation 5 is current; a late event from the old generation-3 session
    // arrives after it. It must be ignored outright, never touching nextHighestGeneration.
    const decision = reduceIncomingSnapshot(snapshot({ generation: 3, presentation: "speaking" }), 5);
    expect(decision.apply).toBe(false);
  });
});
