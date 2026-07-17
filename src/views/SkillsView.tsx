import { useState } from "react";
import { Icon, type IconName } from "../components/Icon";
import type { SkillRunMode, UnsupportedReasonCode } from "../lib/ipc";
import { friendlyErrorMessage } from "../lib/skillErrors";
import { useSkillStore } from "../state/skillStore";

/** Phase 12.2J — a short, plain-language caption per machine-readable reason code, shown under the
 *  refusal's own free-text `reason` in `UnsupportedPanel`. Purely presentational context; the
 *  `reason` string itself remains the primary, human-authored explanation. */
const UNSUPPORTED_REASON_CAPTION: Record<UnsupportedReasonCode, string> = {
  no_capability: "No matching capability.",
  ambiguous_intent: "Still ambiguous after asking once.",
  low_confidence: "Not confident enough to act on this.",
};

const STATUS_ICON: Record<string, IconName> = {
  planned: "clock",
  running: "cpu",
  done: "check",
  verified: "shieldCheck",
  failed: "x",
  skipped: "chevronRight",
  cancelled: "x",
  awaiting_user: "bell",
  interrupted: "x",
};

const STATUS_COLOR: Record<string, string> = {
  running: "var(--accL)",
  done: "var(--good)",
  verified: "var(--good)",
  failed: "var(--bad)",
  cancelled: "var(--mut)",
  skipped: "var(--mut)",
  planned: "var(--mut)",
  awaiting_user: "var(--acc)",
  interrupted: "var(--bad)",
};

function formatElapsed(ms: number): string {
  const seconds = Math.round(ms / 1000);
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  return `${minutes}m ${seconds % 60}s`;
}

function ModeToggle() {
  const mode = useSkillStore((s) => s.mode);
  const setMode = useSkillStore((s) => s.setMode);

  const seg = (m: SkillRunMode, label: string, icon: IconName) => {
    const active = mode === m;
    return (
      <button
        key={m}
        onClick={() => setMode(m)}
        style={{
          display: "inline-flex", alignItems: "center", gap: 6, padding: "6px 14px", borderRadius: 99, cursor: "pointer", fontSize: 12.5,
          border: "1.5px solid " + (active ? "var(--accL)" : "var(--line)"), background: active ? "var(--accSoft)" : "transparent",
          color: active ? "var(--accL)" : "var(--mut)", fontWeight: active ? 600 : 400,
        }}
      >
        <Icon name={icon} size={13} />
        {label}
      </button>
    );
  };

  return (
    <div style={{ display: "flex", gap: 8 }}>
      {seg("preview", "Preview Mode", "shieldCheck")}
      {seg("auto", "Auto Mode", "play")}
    </div>
  );
}

const RISK_COLOR: Record<string, string> = {
  Destructive: "var(--bad)",
  Reversible: "var(--acc)",
  ReadOnly: "var(--mut)",
};

/** 12F: only `Destructive`/`Reversible` get a badge — `ReadOnly` is the common case and calling
 *  it out on every single row would be noise, not signal. */
function RiskBadge({ risk }: { risk: string }) {
  if (risk === "ReadOnly") return null;
  return (
    <span
      style={{
        flex: "none", fontSize: 10.5, fontWeight: 600, color: RISK_COLOR[risk] ?? "var(--mut)",
        border: "1px solid " + (RISK_COLOR[risk] ?? "var(--mut)"), borderRadius: 99, padding: "1px 7px", textTransform: "uppercase", letterSpacing: 0.3,
      }}
    >
      {risk}
    </span>
  );
}

function StepRow({ seq, skillName, status, summary, error, risk }: { seq: number; skillName: string; status: string; summary: string | null; error: string | null; risk: string | null }) {
  return (
    <div style={{ display: "flex", alignItems: "flex-start", gap: 8, fontSize: 12.5, padding: "6px 0", borderBottom: "1px solid var(--line)" }}>
      <span style={{ flex: "none", width: 18, textAlign: "center", color: "var(--mut)", fontVariantNumeric: "tabular-nums" }}>{seq + 1}</span>
      <Icon name={STATUS_ICON[status] ?? "clock"} size={14} style={{ flex: "none", marginTop: 1, color: STATUS_COLOR[status] ?? "var(--mut)" }} />
      <div style={{ flex: 1, minWidth: 0 }}>
        <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
          <div style={{ fontWeight: 500 }}>{skillName}</div>
          {risk && <RiskBadge risk={risk} />}
        </div>
        {summary && <div style={{ color: "var(--mut)", marginTop: 2 }}>{summary}</div>}
        {error && <div style={{ color: "var(--bad)", marginTop: 2 }}>{error}</div>}
      </div>
      <span style={{ flex: "none", fontSize: 11, color: STATUS_COLOR[status] ?? "var(--mut)", textTransform: "uppercase", letterSpacing: 0.4 }}>{status}</span>
    </div>
  );
}

/** 12H — shown once, right after a successful run finishes, alongside (never instead of) the
 *  per-step results above it. Advisory only: this is a "does it look right" second opinion, not a
 *  gate — the run has already completed either way by the time this renders. */
function GoalVerificationBanner({ achieved, reason }: { achieved: boolean; reason: string }) {
  return (
    <div
      style={{
        display: "flex", alignItems: "flex-start", gap: 8, fontSize: 12.5, border: "1px solid " + (achieved ? "var(--good)" : "var(--bad)"),
        background: achieved ? "var(--goodSoft, var(--panel2))" : "var(--badSoft, var(--panel2))", borderRadius: 10, padding: "10px 12px",
      }}
    >
      <Icon name={achieved ? "shieldCheck" : "bell"} size={14} style={{ flex: "none", marginTop: 1, color: achieved ? "var(--good)" : "var(--bad)" }} />
      <div>
        <div style={{ fontWeight: 600, color: achieved ? "var(--good)" : "var(--bad)" }}>{achieved ? "Goal looks accomplished" : "Goal may not be accomplished"}</div>
        <div style={{ color: "var(--mut)", marginTop: 2 }}>{reason}</div>
      </div>
    </div>
  );
}

function ProgressBar() {
  const progress = useSkillStore((s) => s.progress);
  if (!progress) return null;

  const pct = Math.round(Math.min(1, Math.max(0, progress.estimated_fraction)) * 100);
  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
      <div style={{ height: 6, borderRadius: 99, background: "var(--panel2)", overflow: "hidden" }}>
        <div style={{ height: "100%", width: `${pct}%`, background: "var(--accL)", borderRadius: 99, transition: "width .2s ease" }} />
      </div>
      <div style={{ display: "flex", gap: 12, flexWrap: "wrap", fontSize: 11.5, color: "var(--mut)" }}>
        <span>
          Step {Math.min(progress.completed_steps + 1, progress.total_steps || 1)} of {progress.total_steps}
        </span>
        <span>{formatElapsed(progress.elapsed_ms)} elapsed</span>
        {progress.retry_count > 0 && <span>retry {progress.retry_count}</span>}
      </div>
    </div>
  );
}

function ResumePanel({ waitingReason, replanEligible }: { waitingReason: string | null; replanEligible: boolean }) {
  const resuming = useSkillStore((s) => s.resuming);
  const { resume } = useSkillStore();

  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 8, border: "1px solid var(--acc)", background: "var(--accSoft)", borderRadius: 10, padding: "10px 12px" }}>
      <div style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 12.5, fontWeight: 600, color: "var(--acc)" }}>
        <Icon name="bell" size={14} />
        Needs your input
      </div>
      {waitingReason && <div style={{ fontSize: 12, color: "var(--mut)" }}>{waitingReason}</div>}
      <div style={{ display: "flex", gap: 8, flexWrap: "wrap" }}>
        <button
          disabled={resuming}
          onClick={() => void resume("continue")}
          style={{ background: "var(--acc)", color: "#fff", border: "none", borderRadius: 9, padding: "7px 14px", fontSize: 12.5, fontWeight: 600, cursor: "pointer" }}
        >
          Retry
        </button>
        {replanEligible && (
          <button
            disabled={resuming}
            onClick={() => void resume("replan")}
            style={{ background: "none", border: "1px solid var(--acc)", color: "var(--acc)", borderRadius: 9, padding: "7px 14px", fontSize: 12.5, fontWeight: 600, cursor: "pointer" }}
          >
            Replan
          </button>
        )}
        <button
          disabled={resuming}
          onClick={() => void resume("cancel")}
          style={{ background: "none", border: "1px solid var(--line)", borderRadius: 9, padding: "7px 14px", fontSize: 12.5, cursor: "pointer", color: "var(--mut)" }}
        >
          Cancel run
        </button>
      </div>
    </div>
  );
}

function LiveProgress() {
  const liveSteps = useSkillStore((s) => s.liveSteps);
  const run = useSkillStore((s) => s.run);
  const mode = useSkillStore((s) => s.mode);
  const executing = useSkillStore((s) => s.executing);
  const runId = useSkillStore((s) => s.runId);
  const { approve, cancelRun } = useSkillStore();

  if (runId == null) return null;

  // Once the run summary is back, it supersedes the live event stream (it has the authoritative
  // final status per step); until then, show whatever `skill:step` events have arrived so far.
  const rows = run
    ? run.steps.map((s) => ({ seq: s.seq, skillName: s.skill_name, status: s.status, summary: s.outcome?.human_summary ?? null, error: friendlyErrorMessage(s.error), risk: s.risk }))
    : liveSteps.map((p) => ({ seq: p.seq, skillName: p.skill_name, status: p.status, summary: p.human_summary, error: p.error, risk: null }));

  // 12F: `run` is now populated as soon as planning finishes, in *both* modes (previously
  // Preview mode left it `null` until approval, using that as its "not yet approved" signal) —
  // so a Preview-mode plan shows step-by-step risk before the user approves it, rather than
  // approving blind. `status === "planned"` is the real "not yet approved" signal now.
  const awaitingApproval = mode === "preview" && run?.status === "planned" && !executing;
  const pausedStep = run?.status === "awaiting_user" ? run.steps.find((s) => s.status === "awaiting_user") : undefined;

  return (
    <div style={{ border: "1px solid var(--accL)", background: "var(--panel)", borderRadius: 16, padding: "16px 18px", display: "flex", flexDirection: "column", gap: 10, animation: "fadeUp .25s ease" }}>
      <div style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 13, fontWeight: 600 }}>
        <Icon name="cpu" size={16} style={{ color: "var(--accL)" }} />
        {awaitingApproval ? "Proposed plan" : run ? `Run ${run.status}` : "Running…"}
      </div>

      {!awaitingApproval && !run && <ProgressBar />}

      {rows.length === 0 && <div style={{ fontSize: 12.5, color: "var(--mut)" }}>No steps yet.</div>}
      <div>
        {rows.map((r) => (
          <StepRow key={r.seq} seq={r.seq} skillName={r.skillName} status={r.status} summary={r.summary} error={r.error} risk={r.risk} />
        ))}
      </div>

      {run?.goal_verification && <GoalVerificationBanner achieved={run.goal_verification.achieved} reason={run.goal_verification.reason} />}

      {pausedStep && <ResumePanel waitingReason={friendlyErrorMessage(pausedStep.error)} replanEligible={pausedStep.replan_eligible} />}

      {awaitingApproval && (
        <div style={{ display: "flex", gap: 8 }}>
          <button
            onClick={() => void approve()}
            style={{ flex: 1, background: "var(--acc)", color: "#fff", border: "none", borderRadius: 9, padding: "9px 0", fontSize: 13, fontWeight: 600, cursor: "pointer" }}
          >
            Approve &amp; run
          </button>
          <button
            onClick={() => useSkillStore.getState().reset()}
            style={{ flex: "none", background: "none", border: "1px solid var(--line)", borderRadius: 9, padding: "9px 18px", fontSize: 13, cursor: "pointer", color: "var(--mut)" }}
          >
            Cancel
          </button>
        </div>
      )}

      {executing && (
        <button
          onClick={() => void cancelRun()}
          style={{ alignSelf: "flex-start", background: "none", border: "1px solid var(--line)", borderRadius: 9, padding: "6px 14px", fontSize: 12, cursor: "pointer", color: "var(--mut)" }}
        >
          Stop
        </button>
      )}
    </div>
  );
}

/** 12A — shown when Intent Analysis decides a request is ambiguous. No run exists yet at this
 *  point (unlike `ResumePanel`, which lives inside `LiveProgress` and needs a run), so this
 *  renders directly in the main view body instead. */
function ClarificationPanel({ question }: { question: string }) {
  const [answer, setAnswer] = useState("");
  const planning = useSkillStore((s) => s.planning);
  const { answerClarification } = useSkillStore();

  const submit = () => {
    if (!answer.trim()) return;
    void answerClarification(answer.trim());
    setAnswer("");
  };

  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 8, border: "1px solid var(--acc)", background: "var(--accSoft)", borderRadius: 10, padding: "10px 12px" }}>
      <div style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 12.5, fontWeight: 600, color: "var(--acc)" }}>
        <Icon name="bell" size={14} />
        Needs clarification
      </div>
      <div style={{ fontSize: 12, color: "var(--mut)" }}>{question}</div>
      <div style={{ display: "flex", gap: 8 }}>
        <input
          value={answer}
          onChange={(e) => setAnswer(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") submit();
          }}
          placeholder="Your answer…"
          style={{ flex: 1, border: "1.5px solid var(--line)", background: "var(--panel2)", borderRadius: 9, padding: "7px 10px", fontSize: 12.5 }}
        />
        <button
          disabled={planning || !answer.trim()}
          onClick={submit}
          style={{ background: "var(--acc)", color: "#fff", border: "none", borderRadius: 9, padding: "7px 14px", fontSize: 12.5, fontWeight: 600, cursor: answer.trim() ? "pointer" : "default", opacity: answer.trim() ? 1 : 0.6 }}
        >
          Answer
        </button>
      </div>
    </div>
  );
}

/** Phase 12.1 — shown when the planner determines none of Luna's capabilities can satisfy the
 *  request (e.g. deleting a file: no delete capability exists yet). No run exists yet at this
 *  point, same as `ClarificationPanel`, but unlike that panel there is nothing to answer — this is
 *  a plain, friendly refusal, not a question. `code` (Phase 12.2J) adds a short caption naming
 *  *why* — no matching capability, still ambiguous after one clarification round, or not confident
 *  enough — without the UI having to parse `reason`'s prose. */
function UnsupportedPanel({ reason, code }: { reason: string; code: UnsupportedReasonCode | null }) {
  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 6, border: "1px solid var(--line)", background: "var(--panel2)", borderRadius: 10, padding: "10px 12px" }}>
      <div style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 12.5, fontWeight: 600, color: "var(--mut)" }}>
        <Icon name="x" size={14} />
        Luna can&apos;t do that yet
        {code && <span style={{ fontWeight: 400, opacity: 0.75 }}>· {UNSUPPORTED_REASON_CAPTION[code]}</span>}
      </div>
      <div style={{ fontSize: 12, color: "var(--mut)" }}>{reason}</div>
    </div>
  );
}

export function SkillsView() {
  const request = useSkillStore((s) => s.request);
  const planning = useSkillStore((s) => s.planning);
  const error = useSkillStore((s) => s.error);
  const clarificationQuestion = useSkillStore((s) => s.clarificationQuestion);
  const unsupportedReason = useSkillStore((s) => s.unsupportedReason);
  const unsupportedCode = useSkillStore((s) => s.unsupportedCode);
  const { setRequest, plan } = useSkillStore();

  const submit = () => void plan();

  return (
    <div style={{ flex: 1, minWidth: 0, padding: "24px 30px", display: "flex", flexDirection: "column", gap: 16, overflowY: "auto" }}>
      <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
        <Icon name="cpu" size={20} style={{ color: "var(--accL)" }} />
        <div style={{ fontFamily: "var(--font-heading)", fontSize: 18, fontWeight: 600 }}>Computer tasks</div>
        <span style={{ display: "inline-flex", alignItems: "center", gap: 6, fontSize: 11.5, color: "var(--accL)", background: "var(--accSoft)", padding: "4px 11px", borderRadius: 99 }}>
          <Icon name="hand" size={12} />
          screen control
        </span>
      </div>

      <div style={{ fontSize: 13, color: "var(--mut)", lineHeight: 1.6, maxWidth: 640 }}>
        Describe a task — Luna plans it as a sequence of skills (click, type, open apps, organize files), then, in Preview Mode, shows you
        exactly what it intends to do before touching anything.
      </div>

      <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
        <ModeToggle />
        <div style={{ display: "flex", gap: 8 }}>
          <input
            value={request}
            onChange={(e) => setRequest(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") submit();
            }}
            placeholder="e.g. open System Settings and go to Displays"
            style={{ flex: 1, border: "1.5px solid var(--line)", background: "var(--panel2)", borderRadius: 10, padding: "9px 12px", fontSize: 13.5 }}
          />
          <button
            onClick={submit}
            disabled={planning || !request.trim()}
            style={{ background: "var(--acc)", color: "#fff", border: "none", borderRadius: 9, padding: "9px 18px", fontSize: 13, fontWeight: 600, cursor: request.trim() ? "pointer" : "default", opacity: request.trim() ? 1 : 0.6 }}
          >
            {planning ? "Planning…" : "Plan"}
          </button>
        </div>
      </div>

      {error && <div style={{ color: "var(--bad)", fontSize: 13 }}>{error}</div>}
      {clarificationQuestion && <ClarificationPanel question={clarificationQuestion} />}
      {unsupportedReason && <UnsupportedPanel reason={unsupportedReason} code={unsupportedCode} />}

      <LiveProgress />
    </div>
  );
}
