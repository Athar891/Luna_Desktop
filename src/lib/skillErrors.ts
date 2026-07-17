import type { SkillErrorPayload } from "./ipc";

/** Verification-fixes pass: maps `skills::result::SkillError`'s `{kind, data}` wire shape
 *  (`SkillErrorPayload`) to a single friendly, user-facing sentence — mirroring
 *  `liveShareErrors.ts`'s established "typed switch on `kind`, never show the raw Rust shape"
 *  pattern, sized down to a single message string since every current call site (`SkillsView.tsx`)
 *  only ever has room for one line of text per step, not a full title/icon/action presentation. */
export function skillErrorMessage(error: SkillErrorPayload): string {
  const text = typeof error.data === "string" ? error.data : undefined;
  switch (error.kind) {
    case "permission_denied":
      return "Luna needs permission to control your screen for this. Grant computer control access to continue.";
    case "validation_failed":
      return text ?? "That request wasn't valid.";
    case "precondition_failed":
      return text ?? "A precondition for this step wasn't met.";
    case "target_not_found":
      return "Luna couldn't find a matching element on screen.";
    case "target_ambiguous":
      return "More than one matching element was found on screen.";
    case "cancelled":
      return "This step was cancelled.";
    case "platform_unsupported":
      return "This action isn't supported on this platform.";
    case "timeout":
      return text ?? "This step timed out.";
    case "superseded":
      return "The screen changed before this step could finish.";
    case "unknown":
      return text ?? "Luna doesn't recognize this action.";
    case "app_closed":
      return "The app this step needed is no longer open.";
    case "window_unexpected":
      return "The screen doesn't match what this step expected.";
    case "target_disappeared":
      return "The element this step needed is no longer visible.";
    case "permission_revoked":
      return "A permission this step needed was revoked partway through the run.";
    case "planner_invalid_skill":
      return "Luna's planner referenced an action it doesn't actually have.";
    case "skill_output_invalid":
      return "This step reported success but its result looked wrong.";
    case "observation_mismatch":
      return "What Luna sees on screen doesn't match what this step expected.";
    default:
      return text ?? "An unexpected error occurred.";
  }
}

/** Best-effort friendly text for any `error` value a frontend consumer might have on hand —
 *  handles the well-typed `SkillErrorPayload` shape and degrades gracefully (never a raw
 *  `"[object Object]"`/serde-panic string) for anything else, including `null`/`undefined`. */
export function friendlyErrorMessage(error: unknown): string | null {
  if (error == null) return null;
  if (typeof error === "string") return error;
  if (typeof error === "object" && "kind" in error && typeof (error as { kind: unknown }).kind === "string") {
    return skillErrorMessage(error as SkillErrorPayload);
  }
  return "An unexpected error occurred.";
}
