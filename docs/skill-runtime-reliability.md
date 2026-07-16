# Skill Runtime Reliability — Software Architecture Document

**Status:** Draft — governs Phase 11 (11A–11J) implementation, not yet built.
**Owner:** Phase 11 — Production Runtime Reliability for the Skill Engine.
**Relates to:** `src-tauri/src/skills/` (existing, hardened here — not redesigned), new
`src-tauri/src/skills/runtime/`, `src-tauri/migrations/0011_skill_runtime.sql`, `src-tauri/src/db/mod.rs`,
`src-tauri/src/lib.rs`, `src-tauri/src/commands/skills.rs`, `src/state/skillStore.ts`,
`src/views/SkillsView.tsx`, `src/lib/ipc.ts`.

This document is the single source of truth for how Phase 11 is built, exactly as `docs/skill-engine.md`
was for Phase 10. It must be read before any 11B code lands. Milestones 11A–11J implement exactly what is
specified here; if implementation needs to diverge, this document is updated first.

---

## 1. Problem statement

Phase 10 (`docs/skill-engine.md`) shipped a working Skill Engine: plan → execute → verify → journal, with a
minimal recovery stub and cooperative cancellation. It is stable, tested (1062 passing), and its core
vocabulary — the `Skill` trait, `SkillContext`, `ObservationService`, `CapabilityRegistry`/`SkillRegistry`,
the `SkillError` taxonomy, the plan/preview/execute journaling split — is **not being redesigned**.

What Phase 10 explicitly deferred is everything that makes an autonomous agent *reliable in production*:

- **The orchestration loop itself is untestable.** `SkillEngine::run`/`execute_step`/`try_step` — the exact
  retry/recover/cancel logic this phase hardens — has zero unit coverage, because `SkillContext` holds a
  real `tauri::AppHandle<Wry>` (confirmed in `HANDOFF.md` §3.3 as a deliberate Phase 10 scope boundary, not
  an oversight). Only pure helpers (`currency_lost`, `extract_json`, the recovery decision table) are
  tested today.
- **Recovery is a stub.** `RecoveryAction::AskUser` collapses to the same code path as `Abort` — there is no
  pause/resume. `ReResolveTarget` is not distinct from `RetryOnce`. Retry is hardcoded to at most one
  attempt, no backoff. There is no alternative-skill, replan, or rollback strategy.
- **No timeouts.** Cancellation is cooperative and checked only *between* steps; a hung `execute()` blocks
  the run forever with no way to interrupt it.
- **No crash handling.** A run left in `running` status when the app dies is never reconciled — it sits in
  the journal forever, indistinguishable from a run that's still legitimately in progress.
- **Observability is thin.** No `tracing`, only scattered `eprintln!("key={val}")` calls elsewhere in the
  codebase; the skill engine itself barely logs at all. `SkillEngine::get_run` collapses every classified
  `SkillError` variant back to a bare `ExecutionFailed(String)` on DB read-back — the original failure
  classification is lost the moment it's persisted and re-read.
- **Progress reporting is per-step only.** The frontend gets a `skill:step` event per transition but no
  run-level aggregate (percent complete, elapsed time, retry count, "why is it waiting").

Phase 11 makes the engine **detect failures generically, recover or replan safely, survive interruption,
report transparent progress, and be observable** — and, as the precondition for all of that, **testable**.

---

## 2. Runtime architecture

```
                       SkillEngine (composition root — still holds AppHandle, unchanged public API)
                                │  wires concrete ports, delegates every call
                                ▼
   ┌───────────────────────── RunOrchestrator (pure, unit-testable, zero AppHandle) ─────────────────────┐
   │  Owns the run/step STATE MACHINE (§3) and all reliability policy:                                    │
   │  retry + backoff, recovery escalation (§5), replanning (§5/§11H), timeouts (§7), cancellation (§7),   │
   │  progress computation (§9). Depends only on trait objects — never on tauri:: anything.                │
   │                                                                                                        │
   │    Journal        — read/write skill_runs + skill_steps, timings, attempts, reconcile query (§8)      │
   │    EventSink      — emit skill:step / skill:progress                                                  │
   │    StepRunner     — run ONE skill's gate→validate→execute→verify → StepAttempt                        │
   │    RecoveryEngine — SkillError + StepContext → RecoveryDecision (§5)                                  │
   │    Replanner      — re-invoke the planner under a safety guard (§5, §11H)                             │
   │    Clock          — now() + sleep(), pausable in tests, drives timeouts/elapsed (§7)                  │
   └────────────────────────────────────────────────────────────────────────────────────────────────────┘
        real impls (production):        test doubles (Phase 11 unit tests):
        DbJournal(DbState)               InMemoryJournal (rusqlite ":memory:")
        TauriEventSink(AppHandle)        RecordingEventSink
        LiveStepRunner(SkillContext)     ScriptedStepRunner (scripted StepAttempt sequences)
        DefaultRecoveryEngine            FakeClock / tokio::time::pause
        LiveReplanner(planner::plan)     ScriptedReplanner
```

### 2.1 Why this shape

The orchestrator is where *every* Phase 11 reliability behavior lives: state transitions, retry counting,
escalation, timeout enforcement, cancellation cleanup, and progress computation. Everything it depends on is
a trait object it invokes through `StepRunner`, so it never touches `AppHandle` — `ScriptedStepRunner` can
return "fail twice then succeed," "time out," "permission denied," or "invalid output" without any Tauri
runtime at all, making the whole reliability surface exhaustively unit-testable. This resolves the Phase 10
blocker (`HANDOFF.md` §3.3) without retrofitting `R: Runtime` generics through `SkillContext`/`SkillEngine`/
`Skill` — an approach Phase 10 already rejected as disproportionate and convention-breaking, and this
document reaffirms that rejection.

`LiveStepRunner` wraps the *existing* `SkillContext` and does exactly what `try_step` does today
(permission gate → `skill.validate` → `skill.execute` → `skill.verify`) — skills themselves, and their
`Skill` trait contract, are **completely unchanged**. `SkillEngine` keeps its current public API
(`plan_single`, `plan_capabilities`, `run_single`, `run_plan`, `run`, `cancel`, `get_run`) — callers
(`commands/skills.rs`, the frontend) see no breaking change; the engine becomes a thin wiring layer that
constructs a `RunOrchestrator` with real ports and delegates.

### 2.2 What is explicitly *not* redesigned

Per the brief ("do not redesign components that already work well"):

| Component | Disposition |
|---|---|
| `Skill` trait (`validate`/`execute`/`verify`/`recovery`/`permission_scope`) | Unchanged |
| `SkillContext` (per-skill handle bundle) | Unchanged shape; one additive field (§6) |
| `ObservationService` | Unchanged — still the only perception entrypoint |
| `CapabilityRegistry` / `SkillRegistry` / `Capability` trait | Unchanged |
| Planner (`skills/planner.rs`) shape (extract-json, validate-then-retry-once) | Unchanged; reused by the replanner (§5) |
| Permission gating (`permissions::is_granted`, re-checked per step) | Unchanged discipline, extended to fire per checkpoint (§4) |
| `RunMode` (`Auto`/`Preview`), `MAX_STEPS`, single-active-run discipline | Unchanged |
| `CompositeSkill` | Unchanged in this phase — its sub-steps still run outside per-step engine journaling; flagged as a known gap, not addressed here (see §12) |

---

## 3. Execution lifecycle & state machine

### 3.1 Lifecycle (per run)

```
Queued → Planning → [Preview: AwaitingApproval] → Executing
                                                       │
                                    ┌──────────────────┴───────────────────┐
                                    │ per step: gate → validate →           │
                                    │ [destructive+preview: highlight+wait] │
                                    │ → execute (deadline-bounded) →        │
                                    │ verify → detect (§4) → recover? (§5)  │
                                    └──────────────────┬───────────────────┘
                                                        ▼
                          Recovering ──► Executing (retry/alt-skill) | Replanning | AwaitingUser | Failed
                                                        │
                                          Succeeded | Failed | Cancelled
```

Between every step, and at every lifecycle boundary within a step (before `validate`, before `execute`), the
cancel token is checked (unchanged Phase 10 discipline, now upgraded — §7). A run-level deadline bounds the
whole run in addition to per-step deadlines. Every transition is written to the journal *and* pushed as an
event in the same operation — the frontend is never expected to poll.

### 3.2 Run states (`skill_runs.status`)

| State | Meaning | Transitions out |
|---|---|---|
| `queued` | Accepted, not yet started. | → `planning` |
| `planning` | Planner is running, or capability invocations are being resolved into concrete steps. | → `awaiting_approval` (Preview mode) · `executing` (Auto mode) · `failed` (planner/resolution error) |
| `awaiting_approval` | Preview-mode plan journaled; waiting on the user's explicit approval. | → `executing` (user approves) · `cancelled` (user declines) |
| `executing` | Stepping through the plan in `seq` order. | → `recovering` (a step failed) · `awaiting_user` (see below) · `replanning` · `succeeded` (all steps terminal, none failed) · `failed` (run deadline exceeded) · `cancelled` (user cancelled) |
| `recovering` | A step's `SkillError` was classified; the recovery engine (§5) is deciding/acting. | → `executing` (decision was `Retry`/`ReResolveTarget`/`AlternativeSkill`, attempts remain) · `replanning` (decision was `Replan`) · `awaiting_user` (decision was `AskUser`) · `failed` (decision was `Abort`/`GracefulFail`, or escalation exhausted) |
| `replanning` | Re-invoking the planner with failure context, under the conservative guard in §5. | → `awaiting_approval` or `executing` (new plan tail journaled) · `failed` (replan itself failed, or guard rejected it) |
| `awaiting_user` | Paused on an `AskUser` decision — a real pause, not a collapse to `Abort`. | → `executing` (user resumes via `skill_resume`) · `cancelled` (user cancels) · `failed` (user resumes but chooses "fail this run") |
| `succeeded` | Every step reached `verified` or `done`. Terminal. | — |
| `failed` | A step failed terminally, or escalation/timeout exhausted. Terminal. | — |
| `cancelled` | User cancelled, or the run-level deadline was exceeded. Terminal. | — |
| `interrupted` | **Startup reconcile only** (§8) — was non-terminal when the app last exited (crash, force-quit, unexpected shutdown). Terminal; **never** auto-resumed. | — |

`awaiting_approval` and `awaiting_user` are the only non-terminal states in which the orchestrator is not
actively driving the run forward — both require an explicit external signal (`skill_run_plan`/`skill_resume`)
to continue, exactly like today's Preview-mode gate.

### 3.3 Step states (`skill_steps.status`)

```
planned → running → verifying → { verified | done | failed | skipped | cancelled }
             │            │
             └─ recovering ┴─ retrying ─→ running   (looped by the orchestrator, bounded by RecoveryDecision::Retry.max_attempts)
```

`skipped` is declared in the original `0010_skills.sql` schema comment but never written by Phase 10's
engine — it is finally used here for steps abandoned after an upstream step's terminal failure, a
successful cancellation, or a replan that supersedes the plan's remaining tail.

### 3.4 Transition rationale

- **`executing → recovering`** on any classified `SkillError` **except** `Cancelled` (a cancelled step is a
  direct transition to the `cancelled` step status, not a recovery candidate) and except `Superseded` on
  first attempt (handled inline as a re-resolve-and-retry, preserving Phase 10's "currency loss is not a
  failure" semantics — see `docs/skill-engine.md` §8).
- **`recovering → executing`** when the decision is `Retry` or `AlternativeSkill` and attempts remain under
  that decision's own cap (§5) — the *same* step (or its alternative) re-enters `running`.
- **`recovering → awaiting_user`** on `AskUser` — persists `waiting_reason` and the failure's evidence
  (e.g. `TargetAmbiguous`'s confidence pair) so the frontend can show *why* it's waiting, not just *that* it
  is.
- **`recovering → replanning`** on `Replan` — only reachable when the guard in §5 passes (remaining steps
  non-destructive, user has confirmed). Never a silent transition.
- **`* → interrupted`** is reachable **only** from the startup reconciler (§8), never from the live
  orchestrator loop — it is not a state the running orchestrator ever assigns to a run it's still driving.
- **`Superseded` handling is unchanged from Phase 10**: it is expected, transient currency loss (the screen
  moved under the step), not counted against the run; the orchestrator re-resolves and retries once before
  it would otherwise count as a real failure.

---

## 4. Failure detection framework (generalized, not hardcoded)

The classified `SkillError` enum (`skills/result.rs`) is already Luna's failure vocabulary — Phase 11 makes
*detecting* those failures pluggable, instead of adding one-off `if` branches to the execution loop as new
cases come up.

### 4.1 Extended taxonomy

New variants, each carrying whatever evidence a recovery decision or a human needs (mirroring the existing
`TargetNotFound`/`TargetAmbiguous` precedent), all `#[serde(tag = "kind")]`-tagged so they round-trip
through the journal intact (fixing the Phase 10 lossy collapse):

```rust
pub enum SkillError {
    // ... existing variants, unchanged ...
    AppClosed { app: String },
    WindowUnexpected { expected: String, found: Option<String> },
    TargetDisappeared { description: String },
    PermissionRevoked { category: String, scope: String },
    PlannerInvalidSkill { name: String },
    SkillOutputInvalid { reason: String },
    ObservationMismatch { reason: String },
}
```

### 4.2 `FailureDetector` trait and checkpoints

```rust
pub enum Checkpoint { PreExecute, PostExecute, Watchdog }

pub struct DetectionCtx<'a> {
    pub observe: &'a ObservationService,
    pub skill: &'a dyn Skill,
    pub input: &'a SkillInput,
    pub outcome: Option<&'a SkillOutcome>,   // present at PostExecute only
    pub elapsed: Duration,                    // present at Watchdog only
}

pub trait FailureDetector: Send + Sync {
    fn detect(&self, checkpoint: Checkpoint, ctx: &DetectionCtx<'_>) -> Option<SkillError>;
}

pub struct FailureDetectorSet(Vec<Arc<dyn FailureDetector>>);
```

The orchestrator invokes the full `FailureDetectorSet` at three fixed points per step:

- **`PreExecute`** — immediately before `skill.execute()`: is the expected app/window still present, is the
  permission still granted (catches mid-run revocation between steps, not just at the top of `try_step`),
  does the resolved target still exist.
- **`PostExecute`** — immediately after `skill.verify()` returns anything other than `Verified`: did the
  target disappear, is the observed world inconsistent with what the outcome claims.
- **`Watchdog`** — driven by the `Clock` port (§7) racing the step's future; fires `Timeout` if a deadline
  elapses.

Adding a new failure type is: add a `SkillError` variant, write one `FailureDetector` impl, register it in
the `FailureDetectorSet` built at startup. **The orchestrator's loop itself never changes** — this is the
"extensible framework, no hardcoded cases" requirement. Detectors read the world exclusively through
`ObservationService` (the Phase 10 rule is preserved, not just for skills but for detection too).

`ObservationService::wait_for_settle` degrading to `Unverified` when the shared capture chain isn't
`Observing` (a known Phase 10 gap, not a bug) becomes an explicit, `tracing`-logged detector outcome in
Phase 11 rather than a silent pass-through.

---

## 5. Recovery engine

Phase 10's 4-variant `RecoveryAction` (`RetryOnce`/`ReResolveTarget`/`AskUser`/`Abort`, with `AskUser`
silently collapsing to the same code as `Abort`) becomes a real escalation ladder:

```rust
pub enum RecoveryDecision {
    Retry { max_attempts: u32, backoff: Backoff },
    ReResolveTarget,          // now genuinely distinct: re-runs ObservationService::resolve before retrying
    AlternativeSkill { skill: String },   // capability-provided fallback
    Replan,                   // conservative — see §5.3
    Rollback,                 // best-effort undo via SkillOutcome.effects
    AskUser,                  // real pause/resume, not a synonym for Abort
    GracefulFail,             // stop cleanly: run marked failed, no panic, no orphaned state
    Abort,                    // terminal, no further recovery attempted
}

pub struct Backoff { pub base: Duration, pub factor: f64, pub jitter: f64 }
```

### 5.1 Per-decision contract

| Decision | When used | Max attempts | Escalates to on exhaustion | Logged as |
|---|---|---|---|---|
| `Retry` | Transient failures the skill itself doesn't classify further (`ExecutionFailed`, `Timeout` on first occurrence). | Caller-specified (`DefaultRecoveryEngine` default: 2, exponential backoff + jitter). | `AlternativeSkill` if the capability offers one, else `AskUser`. | `tracing` event: decision, attempt, backoff duration, correlation id. |
| `ReResolveTarget` | `Superseded` (currency loss) or a `TargetDisappeared` at `PostExecute`. | 1 (Phase 10's existing "retry once on first attempt" floor). | `AskUser`. | Same, plus the old/new observation snapshot ids. |
| `AlternativeSkill` | A capability's `resolve()` names a fallback skill and the primary failed. | 1 attempt at the alternative. | `AskUser`. | Decision + chosen skill name. |
| `Replan` | A step failed **and** every remaining planned step (plus the failed one) is `RiskLevel != Destructive`, **and** the user has explicitly confirmed (§5.3). | 1 replan attempt per run. | `AskUser` if the guard fails or the replan itself errors. | Decision + failure context handed to the planner + new plan's step count. |
| `Rollback` | A skill's own `recovery()` opts in and the failed outcome (or a prior step in the same run) recorded reversible `Effect`s. | Best-effort, no retry semantics. | `AskUser`. | Decision + which effects were rolled back vs. skipped. |
| `AskUser` | `TargetAmbiguous`/`TargetNotFound` (Phase 10 default policy, preserved), or any decision above exhausted its attempts. | N/A — pauses indefinitely until `skill_resume`. | User resumes, cancels, or fails the run explicitly. | Decision + full evidence payload. |
| `GracefulFail` | The recovery engine determines no further action is safe (e.g. `PermissionRevoked`, `PlatformUnsupported`). | 0 | `failed` immediately. | Decision + reason. |
| `Abort` | No `RecoveryStrategy` applies and none of the above fit (matches Phase 10's `DefaultRecoveryStrategy` catch-all). | 0 | `failed` immediately. | Decision only. |

`DefaultRecoveryEngine` preserves Phase 10's policy as its floor (`Superseded` on first attempt →
`ReResolveTarget`; `TargetAmbiguous`/`TargetNotFound` → `AskUser`; everything else → `Abort`) and layers the
ladder above it. A skill's own `Skill::recovery()` override still takes precedence, unchanged from Phase 10.

### 5.2 `AskUser` made real

The run persists into `awaiting_user`, emits a `skill:progress` event carrying `waiting_reason` (a short
human string) plus the triggering `SkillError`'s full evidence (e.g. both confidence scores for
`TargetAmbiguous`). A new command, **`skill_resume(run_id, decision: "continue" | "cancel" | "fail")`**,
is the only way out of this state — there is no timeout-based auto-continue, because an unattended resume
of a destructive action is exactly the failure mode this phase exists to prevent.

### 5.3 `Replan`, conservatively

Replanning is the one genuinely new autonomous capability this phase introduces, and it is deliberately
narrow:

1. **Guard:** offered only when the failed step's `RiskLevel` and every *remaining* planned step's
   `RiskLevel` are `ReadOnly` or `Reversible` — never when a `Destructive` step is anywhere in the
   affected range. This mirrors the existing Preview-mode gate that already requires explicit approval
   before any `Destructive` step runs.
2. **Consent:** even when the guard passes, `Replan` routes through `awaiting_user` (or, in Preview mode,
   a fresh `awaiting_approval`) — it is never invoked silently mid-run. The user sees "the plan hit a snag;
   here's what changed" before execution resumes.
3. **Mechanism:** `Replanner::replan(request, failure_context, remaining_capabilities)` re-invokes the
   *existing* `planner::plan` (unchanged validate-then-retry-once shape from `docs/skill-engine.md` §10),
   with the failure appended to the prompt context. The new plan's steps are journaled as a fresh tail
   under the same `run_id`; every step the old plan hadn't reached yet is marked `skipped`.
4. **Out of scope for Phase 11:** fully autonomous replanning with no user gate. That remains explicitly
   deferred, matching the user's decision to implement this conservatively rather than fully autonomously.

### 5.4 `Rollback`

Uses the already-defined-but-inert `SkillOutcome.effects: Vec<Effect>` field (Phase 10 called this "never
used by the engine itself as anything but a log line") as the undo seam. `Rollback` is necessarily
best-effort: only `Effect`s a skill marks as reversible are candidates, and a skill opts into rollback
support via its own `recovery()` — there is no generic "undo any effect" mechanism, since undo semantics are
inherently skill-specific (undoing a file move is not the same operation as undoing a click).

---

## 6. Execution context (run-scoped, additive)

`SkillContext` — the per-skill handle bundle every `Skill::execute` etc. receives — keeps its exact current
shape. A new run-scoped context is introduced *alongside* it, carried by the orchestrator and exposed to
skills through one additive field:

```rust
pub struct RunContext {
    pub execution_id: Ulid,                        // correlation id — also the tracing span id (§10)
    pub run_id: i64,
    pub parent_task: Option<String>,                // originating chat/task, if any
    pub planner_meta: PlannerMeta,                  // model name, prompt hash, planning attempt count
    pub started_at: Instant,
    pub cancel: CancelToken,                        // upgraded from bare Arc<AtomicBool> — see §7
    pub retry_counts: HashMap<i64, u32>,             // per-step (seq) attempt counters
    pub observation_history: Vec<ObservationRef>,    // currency snapshots taken so far this run
    pub variables: serde_json::Map<String, Value>,  // cross-step execution variables
    pub step_outputs: HashMap<i64, SkillOutcome>,    // prior steps' outputs, readable by later steps
}
```

Wired as an additive `SkillContext.run: Arc<RunContext>` field. Every existing `Skill` implementation
compiles and behaves identically without reading it — this is purely additive surface, not a breaking
change to the trait or any shipped skill. It exists so composites and future skills can read prior steps'
outputs or cross-step variables without a new mechanism, and so the orchestrator has one place holding
everything §7–§10 need.

---

## 7. Cancellation and timeouts

- **`CancelToken`** replaces the bare `Arc<AtomicBool>` with a thin wrapper (`is_cancelled()`, `cancel(reason:
  &str)`, `reason()`) — still fundamentally the same cooperative-checked-at-boundaries mechanism Phase 10
  already uses (`ctx.is_cancelled()` before `validate`, before `execute`, before advancing), just carrying a
  reason string through to the journal and events instead of a bare bool.
- **Per-step deadline:** `StepRunner::run_step(...)` is wrapped in `tokio::time::timeout(step_deadline, ...)`.
  On elapse, the orchestrator treats it exactly like any other detected failure: `SkillError::Timeout` flows
  into the recovery engine (§5) rather than being special-cased.
- **Per-run deadline:** a total wall-clock budget for the whole run; exceeding it cancels the run (status
  `cancelled`, reason `"run deadline exceeded"`) rather than looping forever across retries.
- **Safe cleanup, one place:** the in-flight step (whatever caused the cancel/timeout) is journaled
  `cancelled` with its reason; every remaining `planned` step is marked `skipped`; the run's terminal status
  is set in a single orchestrator `finalize()` call; events are flushed before `finalize()` returns. This
  guarantees no state is left half-written and no step is left in a non-terminal status when a run ends.
- **No orphan execution:** a run's lifetime remains scoped to the Tauri command call driving it (Phase 10's
  deliberate "no detached background task to join/abort" choice, preserved — see `skills/engine.rs`'s module
  doc). There is nothing to leak because nothing runs unsupervised; a killed process simply leaves rows the
  startup reconciler (§8) cleans up on the next boot.
- **Sleep/wake need no special handling:** a deadline that elapses because the machine was asleep behaves
  identically to any other timeout — it flows into ordinary recovery. A crash during sleep is handled by §8,
  not by a sleep-specific code path.

---

## 8. Persistence and crash reconciliation

Per the explicit decision: **reconcile-only**. Execution state survives restart/crash/sleep/wake because it
already lives in SQLite (Phase 10's journal, extended here) — but a run is never silently resumed, because a
half-completed run may have already produced real, only-partially-reversible side effects (a file half
moved, a click already sent). Blind resume is unsafe; surfacing the truth to the user is not.

### 8.1 Migration `0011_skill_runtime.sql`

Additive only (new nullable columns + a new status value), following the exact `IF NOT EXISTS`/idempotent
idiom every prior migration in `db::MIGRATIONS` already uses:

```sql
ALTER TABLE skill_runs  ADD COLUMN execution_id  TEXT;
ALTER TABLE skill_runs  ADD COLUMN started_at    TEXT;
ALTER TABLE skill_runs  ADD COLUMN finished_at   TEXT;
ALTER TABLE skill_runs  ADD COLUMN updated_at    TEXT;

ALTER TABLE skill_steps ADD COLUMN started_at     TEXT;
ALTER TABLE skill_steps ADD COLUMN finished_at    TEXT;
ALTER TABLE skill_steps ADD COLUMN attempts       INTEGER NOT NULL DEFAULT 0;
ALTER TABLE skill_steps ADD COLUMN waiting_reason TEXT;
```

(`skill_runs.status`/`skill_steps.status` remain free-text columns — `interrupted` and `skipped` are new
values written into the existing column, not a schema change.) Registered as
`("0011_skill_runtime", include_str!("../../migrations/0011_skill_runtime.sql"))`, appended to
`db::MIGRATIONS` after `0010_skills`.

### 8.2 Startup reconciler

A new function, called from `lib.rs`'s `.setup()` immediately after migrations run and before the
`SkillEngine`/`SkillEngineState` are constructed:

```rust
pub fn reconcile_orphaned_runs(conn: &Connection) -> Result<usize, String>;
```

Any `skill_runs` row whose `status` is one of the non-terminal states (`queued`, `planning`, `executing`,
`recovering`, `replanning`, `awaiting_user` — deliberately **not** `awaiting_approval`, since a plan sitting
unapproved is not "interrupted," it's just waiting) is set to `interrupted`, `finished_at = now`. Every
non-terminal `skill_steps` row under it is set to `skipped`. This runs on every boot — it is what makes the
reconcile-only guarantee hold across crash, force-quit, sleep/wake cycles that never actually killed the
process (those need no reconciliation at all — the run simply resumes on its own since the process never
died), and OS-level restarts.

### 8.3 Classified-error round-trip fix

`skill_steps.error` starts storing the `serde_json`-serialized `SkillError` (tagged enum, §4.1) instead of a
bare display string. `SkillEngine::get_run` deserializes it back into the real variant instead of collapsing
everything to `SkillError::ExecutionFailed(string)` — fixing the specific Phase 10 lossy-read-back gap.

---

## 9. Progress reporting

Push-based, matching Phase 10's existing `skill:step` precedent — the frontend is never expected to poll.

- **`skill:step`** (unchanged shape) continues to report individual step transitions.
- **New `skill:progress`** event, emitted by the orchestrator on every state-machine transition (§3), not
  just step transitions:

```rust
pub struct SkillProgressPayload {
    pub execution_id: String,
    pub run_id: i64,
    pub state: String,               // one of the run states in §3.2
    pub current_seq: Option<i64>,
    pub current_skill: Option<String>,
    pub total_steps: usize,
    pub completed_steps: usize,
    pub remaining_steps: usize,
    pub elapsed_ms: u64,
    pub retry_count: u32,            // current step's attempt count
    pub waiting_reason: Option<String>,   // populated in awaiting_user / awaiting_approval
    pub estimated_fraction: f32,     // completed_steps / total_steps, refined by current step's own progress if known
}
```

Because timings and attempts are now persisted (§8.1), `skill_get_run` can reconstruct full progress even
after a page reload or app restart — progress is not purely an in-memory event stream.

**Frontend (`src/state/skillStore.ts`, `src/views/SkillsView.tsx`, `src/lib/ipc.ts`):**
- Add a `progress: SkillProgressPayload | null` field and an `onSkillProgress` listener, wired the same way
  `onSkillStep` already is.
- **Extract the merge/stale-discard logic** (`ensureListening`'s inline filtering) into a pure, exported
  reducer function — mirroring `src/state/liveShareStore.ts`'s existing `reduceIncomingSnapshot` extraction,
  which is exactly this codebase's established pattern for making event-merging logic Vitest-testable without
  React or Tauri. This is a direct fix for the one concrete testing gap the frontend exploration found:
  `skillStore.ts`'s merge logic is currently inline and untested, unlike its `liveShareStore` sibling.
- `LiveProgress` in `SkillsView.tsx` gains an aggregate bar (`estimated_fraction`), elapsed time, "step N of
  M," a retry-count badge, and — critically — surfaces `awaiting_user`/`awaiting_approval` with the
  triggering evidence and a resume/approve affordance (calling the new `skill_resume` command).

---

## 10. Observability

Per the explicit decision: adopt `tracing` + `tracing-subscriber`, scoped to the skill runtime only — the
rest of the codebase's `eprintln!("key={val}")` idiom is left alone; this is not a crate-wide rewrite.

- **Dependency:** `tracing`, `tracing-subscriber` added to `src-tauri/Cargo.toml`. A subscriber is
  initialized once in `lib.rs` (env-filtered via `RUST_LOG`, human-readable to stderr in dev — no new
  external sink).
- **Spans:** `#[tracing::instrument]` on the orchestrator's `run` (fields: `execution_id`, `run_id`,
  `request`), nested `step` (fields: `seq`, `skill_name`, `attempt`), `planner`, `observation`, `recovery`.
  Every span and every log event carries `execution_id` — the one correlation id that threads structured
  logs, `skill:step`/`skill:progress` events, and journal rows together, so a single id is enough to
  reconstruct a run's full story across all three surfaces.
- **Timing metrics:** span durations for step execution, planner calls, and observation calls (`resolve`,
  `wait_for_settle`) are captured and written into the new `started_at`/`finished_at` journal columns
  (§8.1) — so timing data is queryable after the fact, not just visible in a live log tail.
- **Failure reasons:** every recovery decision (§5.1) is logged as a structured `tracing` event with the
  classified `SkillError` variant, the decision taken, and the attempt number — this is what makes "why did
  this run fail" answerable from logs alone, without reproducing the run.

---

## 11. Testing strategy

The orchestrator extraction (§2) is the precondition for all of this — without it, none of the following
was possible in Phase 10, per `HANDOFF.md` §3.3.

### 11.1 Test doubles

| Double | Replaces | Behavior |
|---|---|---|
| `InMemoryJournal` | `DbJournal` | Real SQL against `rusqlite`'s `:memory:` mode — same schema, same queries, no file I/O. Proves journaling logic without mocking SQL semantics away. |
| `RecordingEventSink` | `TauriEventSink` | Appends every emitted payload to a `Vec` for assertion; no `AppHandle`. |
| `ScriptedStepRunner` | `LiveStepRunner` | Returns a pre-programmed sequence of `StepAttempt` results per call (e.g. `[Err(Timeout), Err(Timeout), Ok(verified)]`) — the mechanism for failure injection. |
| `FakeClock` / `tokio::time::pause` | `Clock` | Deterministic, instantly-advanceable time for timeout/backoff tests without real sleeping. |
| `ScriptedReplanner` | `LiveReplanner` | Returns a fixed replanned step sequence, for testing the `Replan` guard and journaling without a real Ollama call. |

### 11.2 Coverage plan

- **Orchestrator state machine (unit):** every transition table in §3.4 exercised directly — retry with N
  attempts and backoff, each `RecoveryDecision` in isolation, the full escalation ladder, cancellation
  checked at each boundary, timeout at both step and run granularity, and terminal-state aggregation
  (`succeeded` only when every step is `verified`/`done`). All via `ScriptedStepRunner`, zero `AppHandle`.
- **Failure injection (unit):** one test per new `SkillError` variant (§4.1) proving the right
  `FailureDetector` fires at the right checkpoint and the right `RecoveryDecision` follows: `AppClosed`,
  `TargetDisappeared`, `PermissionRevoked`, `Timeout`, `SkillOutputInvalid`, `ObservationMismatch`,
  `PlannerInvalidSkill`.
- **Planner failures:** extend the existing `planner.rs` tests (malformed JSON, unknown capability, empty
  plan) with replan-under-guard tests — guard passes/rejects correctly based on remaining `RiskLevel`.
- **Permission failures:** a scripted mid-run `PermissionRevoked` at the `PreExecute` checkpoint, proving the
  run reaches `recovering` → `GracefulFail` → `failed`, never silently continuing.
- **Timeouts:** `FakeClock`-driven — a step that "hangs" past its deadline is interrupted, classified as
  `Timeout`, and recovered/failed per the ladder, without a real wall-clock wait in the test suite.
- **Cancellation:** cooperative cancel checked at each documented boundary; a run cancelled mid-recovery
  cleans up per §7 (remaining steps `skipped`, no dangling `running` rows).
- **Recovery / resume:** `AskUser` → `awaiting_user` → `skill_resume` → `executing`, proven end-to-end
  against `InMemoryJournal` + `RecordingEventSink`.
- **Reconcile (integration):** write a `running`/`executing` row directly into an in-memory DB, run
  `reconcile_orphaned_runs`, assert it becomes `interrupted` and is never touched again by the orchestrator.
- **Classified-error round-trip:** a step fails with each `SkillError` variant, is journaled, and
  `get_run` reconstructs the exact original variant (not a collapsed `ExecutionFailed` string).
- **Frontend:** Vitest tests for the extracted `skillStore` progress/merge reducer (§9), following the
  existing `liveShareStore.reduceIncomingSnapshot` test as the template.
- **Regression:** all 1062 Phase-10 tests must remain green after every sub-phase; known pre-existing flaky/
  network-dependent tests (`HANDOFF.md` §6: `race2_step_a_late_commit_loses_to_already_current_b`, the two
  `real_*_verification` vision tests) are skipped by name, not treated as regressions.

---

## 12. Out of scope for Phase 11

Per the user's explicit decisions and the brief's own scope: fully autonomous replanning with no user
confirmation gate; retrofitting generic-runtime (`R: Runtime`) support so `SkillContext` itself becomes
mockable (superseded by the orchestrator-extraction approach in §2); resuming an `interrupted` run
automatically; a generic cross-skill undo mechanism (rollback stays skill-opt-in, per §5.4); bringing
`CompositeSkill`'s sub-steps into per-step engine journaling/recovery (a real gap, noted for a future phase,
not addressed here to keep this phase's scope bounded); a real vision-backed `ObservationService::resolve`
(unrelated pre-existing Phase 10 gap); wiring skill-triggering into the chat NLU flow (unrelated, still an
open product decision per `HANDOFF.md` §4).

---

## 13. Milestone-to-section map

| Milestone | Scope | Primary sections |
|---|---|---|
| 11A | This design document. | All |
| 11B | Testable-core extraction: `runtime/` ports + `RunOrchestrator`, zero behavior change, `SkillEngine` delegates. | §2 |
| 11C | Failure detection framework: extended `SkillError`, `FailureDetector`/`FailureDetectorSet`, checkpoints. | §4 |
| 11D | Recovery engine: `RecoveryDecision` ladder, backoff, real `AskUser` pause/resume + `skill_resume`. | §5 |
| 11E | Cancellation & timeouts: `CancelToken`, per-step/per-run deadlines, `finalize()` cleanup. | §7 |
| 11F | Persistence & reconcile: migration `0011`, startup reconciler, classified-error round-trip. | §8 |
| 11G | Observability: `tracing`/`tracing-subscriber`, spans, correlation ids, timing capture. | §10 |
| 11H | Replan, conservative: guarded `Replan` decision + planner re-invocation. | §5.3 |
| 11I | Progress reporting + frontend: `skill:progress`, extracted testable reducer, aggregate UI. | §9 |
| 11J *(optional)* | Real-device end-to-end pass (human-run). | — |
