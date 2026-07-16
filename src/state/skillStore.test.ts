import { describe, expect, it } from "vitest";
import { buildClarifiedRequest, reduceSkillProgressEvent, reduceSkillStepEvent } from "./skillStore";
import type { SkillProgressPayload, SkillStepPayload } from "../lib/ipc";

function stepPayload(overrides: Partial<SkillStepPayload> = {}): SkillStepPayload {
  return { run_id: 1, seq: 0, skill_name: "click_element", status: "running", human_summary: null, error: null, ...overrides };
}

function progressPayload(overrides: Partial<SkillProgressPayload> = {}): SkillProgressPayload {
  return {
    execution_id: "exec-1",
    run_id: 1,
    state: "running",
    current_seq: 0,
    current_skill: "click_element",
    total_steps: 2,
    completed_steps: 0,
    remaining_steps: 2,
    elapsed_ms: 100,
    retry_count: 0,
    waiting_reason: null,
    estimated_fraction: 0,
    ...overrides,
  };
}

describe("reduceSkillStepEvent", () => {
  it("discards an event when no run is currently tracked", () => {
    const decision = reduceSkillStepEvent(stepPayload(), null, []);
    expect(decision.apply).toBe(false);
  });

  it("discards an event for a run the store has moved on from", () => {
    const decision = reduceSkillStepEvent(stepPayload({ run_id: 2 }), 1, []);
    expect(decision.apply).toBe(false);
  });

  it("applies a matching event, appending to an empty list", () => {
    const decision = reduceSkillStepEvent(stepPayload({ seq: 0 }), 1, []);
    expect(decision.apply).toBe(true);
    if (decision.apply) expect(decision.nextLiveSteps).toHaveLength(1);
  });

  it("replaces a prior entry for the same seq rather than duplicating it", () => {
    const existing = stepPayload({ seq: 0, status: "running" });
    const updated = stepPayload({ seq: 0, status: "verified" });
    const decision = reduceSkillStepEvent(updated, 1, [existing]);
    expect(decision.apply).toBe(true);
    if (decision.apply) {
      expect(decision.nextLiveSteps).toHaveLength(1);
      expect(decision.nextLiveSteps[0].status).toBe("verified");
    }
  });

  it("keeps the list sorted by seq regardless of arrival order", () => {
    const first = stepPayload({ seq: 1 });
    const decision = reduceSkillStepEvent(stepPayload({ seq: 0 }), 1, [first]);
    expect(decision.apply).toBe(true);
    if (decision.apply) expect(decision.nextLiveSteps.map((s) => s.seq)).toEqual([0, 1]);
  });
});

describe("reduceSkillProgressEvent", () => {
  it("discards an event when no run is currently tracked", () => {
    const decision = reduceSkillProgressEvent(progressPayload(), null);
    expect(decision.apply).toBe(false);
  });

  it("discards an event for a run the store has moved on from", () => {
    const decision = reduceSkillProgressEvent(progressPayload({ run_id: 2 }), 1);
    expect(decision.apply).toBe(false);
  });

  it("applies a matching event as-is", () => {
    const payload = progressPayload({ run_id: 1, completed_steps: 1, estimated_fraction: 0.5 });
    const decision = reduceSkillProgressEvent(payload, 1);
    expect(decision.apply).toBe(true);
    if (decision.apply) expect(decision.nextProgress).toEqual(payload);
  });
});

describe("buildClarifiedRequest", () => {
  it("appends the question and answer to the original request", () => {
    const result = buildClarifiedRequest("clean my Downloads", "Do you want to delete duplicates or just organize by type?", "just organize by type");
    expect(result).toContain("clean my Downloads");
    expect(result).toContain("Do you want to delete duplicates or just organize by type?");
    expect(result).toContain("just organize by type");
  });
});
