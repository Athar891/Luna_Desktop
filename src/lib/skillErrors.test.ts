import { describe, expect, it } from "vitest";
import { friendlyErrorMessage, skillErrorMessage } from "./skillErrors";
import type { SkillErrorPayload } from "./ipc";

describe("skillErrorMessage", () => {
  it("maps permission_denied to a clear, friendly permission message — not the raw category/scope string", () => {
    const message = skillErrorMessage({ kind: "permission_denied", data: "computer_control/screen" });
    expect(message).not.toContain("computer_control/screen");
    expect(message.toLowerCase()).toContain("permission");
  });

  it("uses the backend-provided text for validation_failed when present", () => {
    expect(skillErrorMessage({ kind: "validation_failed", data: "app_path must not be empty" })).toBe("app_path must not be empty");
  });

  it("falls back to a generic message when a scalar variant has no data", () => {
    const message = skillErrorMessage({ kind: "validation_failed" });
    expect(message.length).toBeGreaterThan(0);
    expect(message).not.toBe("undefined");
  });

  it("never returns the raw Rust/serde shape for an unrecognized kind", () => {
    const message = skillErrorMessage({ kind: "some_future_variant_this_frontend_does_not_know_about" });
    expect(message).not.toContain("kind");
    expect(message.length).toBeGreaterThan(0);
  });

  it("every currently-defined SkillError kind produces a non-empty message", () => {
    const kinds = [
      "permission_denied",
      "validation_failed",
      "precondition_failed",
      "target_not_found",
      "target_ambiguous",
      "cancelled",
      "platform_unsupported",
      "timeout",
      "superseded",
      "unknown",
      "app_closed",
      "window_unexpected",
      "target_disappeared",
      "permission_revoked",
      "planner_invalid_skill",
      "skill_output_invalid",
      "observation_mismatch",
    ];
    for (const kind of kinds) {
      const message = skillErrorMessage({ kind });
      expect(message.length, `kind "${kind}" produced an empty message`).toBeGreaterThan(0);
    }
  });
});

describe("friendlyErrorMessage", () => {
  it("returns null for a null/undefined error", () => {
    expect(friendlyErrorMessage(null)).toBeNull();
    expect(friendlyErrorMessage(undefined)).toBeNull();
  });

  it("passes a plain string through unchanged (the live skill:step event path)", () => {
    expect(friendlyErrorMessage("app_path must not be empty")).toBe("app_path must not be empty");
  });

  it("delegates a well-typed SkillErrorPayload to skillErrorMessage", () => {
    const payload: SkillErrorPayload = { kind: "permission_denied", data: "computer_control/screen" };
    expect(friendlyErrorMessage(payload)).toBe(skillErrorMessage(payload));
  });

  it("degrades gracefully for a value with no recognizable shape, never showing a raw object or serde panic text", () => {
    const message = friendlyErrorMessage({ unexpected: "shape" });
    expect(message).not.toBeNull();
    expect(message).not.toContain("cannot serialize");
    expect(message).not.toBe("[object Object]");
  });
});
