import { create } from "zustand";
import {
  onSkillProgress,
  onSkillStep,
  skillCancel,
  skillGetRun,
  skillPlan,
  skillResume,
  skillRunPlan,
  type SkillProgressPayload,
  type SkillResumeDecision,
  type SkillRunMode,
  type SkillRunSummary,
  type SkillStepPayload,
  type UnsupportedReasonCode,
} from "../lib/ipc";
import { usePermissionStore } from "./permissionStore";
import { useToastStore } from "./toastStore";

/** Pure request-composition helper for the 12A clarification round-trip — kept separate from
 *  `answerClarification` (which also drives `invoke` via `plan()`) so it's directly unit-testable,
 *  mirroring this store's existing `reduceSkillStepEvent`/`reduceSkillProgressEvent` extractions. */
export function buildClarifiedRequest(request: string, question: string, answer: string): string {
  return `${request} (Clarification: ${question} Answer: ${answer})`;
}

let unlistenStep: (() => void) | null = null;
let unlistenProgress: (() => void) | null = null;

interface SkillState {
  request: string;
  mode: SkillRunMode;

  planning: boolean;
  runId: number | null;
  liveSteps: SkillStepPayload[];
  progress: SkillProgressPayload | null;

  /** Set when planning (12A) determines the request is ambiguous — no run exists yet at this
   *  point, so this is mutually exclusive with `runId` being non-null. */
  clarificationQuestion: string | null;
  /** Set when planning (Phase 12.1) determines none of Luna's capabilities cover the request — no
   *  run exists yet at this point, mutually exclusive with `runId` and `clarificationQuestion`.
   *  Distinct from a clarifying question: this means the request is unambiguous but Luna simply
   *  can't do it yet, not that more information is needed. */
  unsupportedReason: string | null;
  /** Machine-readable companion to `unsupportedReason` (Phase 12.2J) — set/cleared together. */
  unsupportedCode: UnsupportedReasonCode | null;

  executing: boolean;
  resuming: boolean;
  run: SkillRunSummary | null;
  error: string | null;

  setRequest: (v: string) => void;
  setMode: (m: SkillRunMode) => void;
  /** `alreadyClarified` (Phase 12.2B) is `true` only when `answerClarification` is re-submitting a
   *  request that already went through one clarification round — see `intent::analyze_intent`'s
   *  own doc comment (Rust side) for what this enforces. The plain "Plan" button always calls this
   *  with no argument (defaulting to `false`). */
  plan: (alreadyClarified?: boolean) => Promise<void>;
  answerClarification: (answer: string) => Promise<void>;
  approve: () => Promise<void>;
  cancelRun: () => Promise<void>;
  resume: (decision: SkillResumeDecision) => Promise<void>;
  reset: () => void;
}

export type SkillStepDecision = { apply: false } | { apply: true; nextLiveSteps: SkillStepPayload[] };

/** Pure step-merge/stale-discard reducer — mirrors `liveShareStore.ts`'s `reduceIncomingSnapshot`
 *  extraction so this logic is directly unit-testable without mocking Tauri's `listen`. A step
 *  event for a run the store has moved on from (`payload.run_id !== currentRunId`) is discarded;
 *  otherwise the event replaces any prior entry for the same `seq` and the list stays seq-sorted. */
export function reduceSkillStepEvent(payload: SkillStepPayload, currentRunId: number | null, liveSteps: SkillStepPayload[]): SkillStepDecision {
  if (currentRunId == null || payload.run_id !== currentRunId) return { apply: false };
  const nextLiveSteps = [...liveSteps.filter((p) => p.seq !== payload.seq), payload].sort((a, b) => a.seq - b.seq);
  return { apply: true, nextLiveSteps };
}

export type SkillProgressDecision = { apply: false } | { apply: true; nextProgress: SkillProgressPayload };

/** Same stale-discard rule as `reduceSkillStepEvent`, applied to the run-level `skill:progress`
 *  aggregate (11I): a progress event for a run the store has moved on from is dropped rather than
 *  silently overwriting the currently-displayed run's progress. */
export function reduceSkillProgressEvent(payload: SkillProgressPayload, currentRunId: number | null): SkillProgressDecision {
  if (currentRunId == null || payload.run_id !== currentRunId) return { apply: false };
  return { apply: true, nextProgress: payload };
}

/** Ensures exactly one `skill:step` and one `skill:progress` listener are ever active, regardless
 *  of how many times the store is used across the app. */
function ensureListening(get: () => SkillState, set: (partial: Partial<SkillState>) => void) {
  if (!unlistenStep) {
    void onSkillStep((payload) => {
      const decision = reduceSkillStepEvent(payload, get().runId, get().liveSteps);
      if (decision.apply) set({ liveSteps: decision.nextLiveSteps });
    }).then((fn) => {
      unlistenStep = fn;
    });
  }
  if (!unlistenProgress) {
    void onSkillProgress((payload) => {
      const decision = reduceSkillProgressEvent(payload, get().runId);
      if (decision.apply) set({ progress: decision.nextProgress });
    }).then((fn) => {
      unlistenProgress = fn;
    });
  }
}

export const useSkillStore = create<SkillState>((set, get) => ({
  request: "",
  mode: "preview",

  planning: false,
  runId: null,
  liveSteps: [],
  progress: null,
  clarificationQuestion: null,
  unsupportedReason: null,
  unsupportedCode: null,

  executing: false,
  resuming: false,
  run: null,
  error: null,

  setRequest: (request) => set({ request }),
  setMode: (mode) => set({ mode }),

  plan: async (alreadyClarified = false) => {
    const { request, mode } = get();
    if (!request.trim()) return;

    // Same pattern as every other risky action (see chatStore.ts's file-search request) — ask
    // before the backend ever attempts a step; the backend's own per-skill `permissions::
    // is_granted` gate (re-checked immediately before every execution attempt) is the real
    // enforcement, this is just the UI-side consent prompt.
    const allowed = await usePermissionStore.getState().request("computer_control", "screen", "control your screen");
    if (!allowed) return;

    set({ planning: true, error: null, run: null, liveSteps: [], progress: null, clarificationQuestion: null, unsupportedReason: null, unsupportedCode: null });
    ensureListening(get, set);
    try {
      const outcome = await skillPlan(request.trim(), mode, alreadyClarified);
      if (outcome.kind === "needs_clarification") {
        set({ planning: false, clarificationQuestion: outcome.question });
        return;
      }
      if (outcome.kind === "unsupported") {
        set({ planning: false, unsupportedReason: outcome.reason, unsupportedCode: outcome.code });
        return;
      }
      const runId = outcome.run_id;
      set({ planning: false, runId });
      // Fetch the journaled plan in both modes (12F) — Preview mode needs this so the user can
      // actually see what's about to run (skill + risk, per step) before approving, not just an
      // opaque "N steps planned." Auto mode already fetched this every time; the toast stays
      // auto-only since Preview hasn't executed anything yet.
      const run = await skillGetRun(runId);
      set({ run });
      if (mode === "auto") {
        useToastStore.getState().show("check", "Task finished", run.status === "done" ? "Completed successfully." : `Run ${run.status}.`);
      }
    } catch (e) {
      set({ planning: false, error: String(e) });
    }
  },

  answerClarification: async (answer) => {
    const { request, clarificationQuestion, plan } = get();
    if (clarificationQuestion == null) return;
    set({ request: buildClarifiedRequest(request, clarificationQuestion, answer), clarificationQuestion: null });
    // Phase 12.2B: this request already went through one clarification round — the backend won't
    // ask a second time even if the model still finds it ambiguous (see `skillPlan`'s own doc
    // comment), converting that case to an honest `Unsupported` refusal instead of looping.
    await plan(true);
  },

  approve: async () => {
    const { runId } = get();
    if (runId == null) return;
    // Clear the pre-approval "planned" snapshot (12F) so `LiveProgress` falls back to the live
    // `skill:step`/`skill:progress` event stream during execution instead of showing the stale,
    // never-updating "planned" rows until this call resolves.
    set({ executing: true, error: null, run: null });
    try {
      const run = await skillRunPlan(runId);
      set({ executing: false, run });
      useToastStore.getState().show("check", "Task finished", run.status === "done" ? "Completed successfully." : `Run ${run.status}.`);
    } catch (e) {
      set({ executing: false, error: String(e) });
    }
  },

  cancelRun: async () => {
    const { runId } = get();
    if (runId == null) return;
    await skillCancel(runId);
  },

  resume: async (decision) => {
    const { runId } = get();
    if (runId == null) return;
    set({ resuming: true, error: null });
    try {
      const run = await skillResume(runId, decision);
      set({ resuming: false, run });
      if (run.status !== "awaiting_user") {
        useToastStore.getState().show("check", "Task finished", run.status === "done" ? "Completed successfully." : `Run ${run.status}.`);
      }
    } catch (e) {
      set({ resuming: false, error: String(e) });
    }
  },

  reset: () => set({ request: "", runId: null, liveSteps: [], progress: null, clarificationQuestion: null, unsupportedReason: null, unsupportedCode: null, run: null, error: null }),
}));
