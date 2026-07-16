# Intelligent Planner — Software Architecture Document

**Status:** Implemented — governs Phase 12 (12A–12I, all landed). 12B/12C/12D/12E/12F/12H all landed in
reduced or corrected scope against their own original plans — see §5/§7/§6/§8/§9/§11's correction notes.
12G (§10) is the one milestone that turned out genuinely blocked rather than narrowable — its entire
premise depends on 12F's deliberately-not-built prediction mechanism; no code changed for it. 12I (§13)
audited rather than added new tests — every scenario it named was already covered by an earlier
milestone's own tests. A real-device pass (real Ollama, real GUI) remains open and human-only, unchanged
since Phase 10.
**Owner:** Phase 12 — Intelligent Planning & Decision Engine.
**Relates to:** `src-tauri/src/skills/intent.rs` (new, 12A/12B), `src-tauri/src/ollama/mod.rs` (new shared
JSON-extraction helper, 12A), `src-tauri/src/world/snapshot.rs` (`WorldSnapshot::digest`, moved here in
12B), `src-tauri/src/commands/skills.rs`; `src-tauri/src/skills/planner.rs` only touched for its
`extract_json`/`world_digest` to delegate to the two shared helpers above — its own planning behavior is
unchanged. Read alongside `docs/skill-engine.md` (Phase 10 — the planner's original design, §9/§10),
`docs/skill-runtime-reliability.md` (Phase 11 — the reactive replan/recovery model later milestones here
make more proactive), and `docs/world-model.md` (Phase 11.5 — the perception layer this phase consumes).

This document is the single source of truth for how Phase 12 is built, exactly as the other three
governing docs were for their own phases. It must be read before any 12B code lands. If implementation
needs to diverge from what's written here, this document is updated first.

---

## 1. Problem statement

Today `skills/planner.rs::plan()` does the entire "figure out what to do" job in one Ollama call: raw
request + capability vocabulary + a world-state text digest → a JSON step list, validated only for
capability-name existence, retried once, else a hard failure. This works — Phase 10/11/11.5 deliberately
scoped "planning" to "pick capabilities from a closed vocabulary" and spent their effort on execution
reliability and perception instead, which is exactly why those foundations are solid enough to build this
on — but it conflates several genuinely different reasoning problems into a single prompt:

- **Whether the request is even clear.** Never checked. An ambiguous request ("clean my Downloads") gets a
  best-guess plan, silently, with no clarifying question ever asked.
- **Whether the goal might already be true.** Never checked. "Open Safari" plans and runs `launch_app`
  even if Safari is already frontmost.
- **Whether the goal is achievable at all.** Never checked. "Open Photoshop" plans `launch_app` even if
  it isn't installed; the failure only surfaces once execution actually starts.
- **What the safest and shortest valid plan is.** Barely addressed. `OrganizeFolderCapability`
  (`skills/capabilities.rs:95-113`) is the one place any of this happens today, and only for skipping
  folder-creation ops that already exist (`workmode/plan.rs:177`) — there is no equivalent for skipping
  already-done moves, and no optimization anywhere else (`CompositeSkill` is fully static,
  `skills/composite/mod.rs:88-107`, with zero conditional skipping).
- **What could go wrong, and what needs sign-off, before anything runs.** `RiskLevel`
  (`skills/metadata.rs:10-18`) exists but is never consulted proactively at plan time — only reactively,
  after a step has already failed, via the 11H replan guard (`skills/runtime/orchestrator.rs:295-303`), or
  via a coarse whole-plan Preview/Auto toggle that isn't risk-specific at all.
- **Whether the goal was actually achieved.** Never checked as a whole. `Skill::verify()`
  (`skills/mod.rs:62-63`) is step-scoped only; nothing verifies the overall multi-step goal.

**A correction to `docs/skill-engine.md`, found while researching this document, not introduced by it:**
§9/§10 of that doc (`docs/skill-engine.md:414`, `:423`) both state that the planner validates each step's
`params` against its capability's `params_schema`. Verified directly against
`skills/planner.rs::validate_plan` (:123-133): **it does not** — it only checks that the named capability
exists in the registry; `params` are passed through completely unvalidated. This is a real, pre-existing
gap, not something 12A fixes — it belongs to 12D (Capability Matching), where params-schema enforcement is
the natural home. Flagged here so this document doesn't repeat the same false claim `docs/skill-engine.md`
currently does; that doc itself should get a correction note when 12D lands.

---

## 2. Architecture

```
User Goal
    │
    ▼
Intent Analyzer      — is the request clear? (12A — implemented, §4)
    │
    ▼
World Analyzer       — what does the world actually look like right now? (12B, §5)
    │
    ▼
Constraint Analyzer  — is the goal already true? is it achievable at all? (12C, §7)
    │
    ▼
Goal Decomposer       — what sub-goals does this actually require? (12C, §7)
    │
    ▼
Capability Matcher    — which capabilities cover those sub-goals? (mostly exists, §6)
    │
    ▼
Plan Optimizer        — can any step be skipped or reordered? (12E, §8)
    │
    ▼
Risk Evaluator         — what could go wrong, what needs confirmation? (12F, §9)
    │
    ▼
Execution Plan  →  existing Skill Engine / Runtime / World Model (unchanged)
```

### 2.1 Why the Goal Decomposer and Capability Matcher share one milestone's boundary

Unlike the World Model's stages (which map cleanly to distinct Rust modules), decomposition and
capability-matching are already entangled in the existing code: `Capability::resolve(params, world) ->
Vec<SkillStep>` (`skills/capability.rs:50-57`) is *itself* the decomposition seam —
`OrganizeFolderCapability::resolve` already decomposes one capability invocation into many `SkillStep`s.
12C's Goal Decomposer doesn't replace this; it operates one level up, deciding *which capabilities, with
what params* a decomposed goal needs. Authoring genuinely new capabilities beyond the current mostly-1:1
set (`capabilities.rs:36-38`'s `IdentityCapability`) is a capability-authoring concern (§6), not something
12C's decomposition logic does by itself — kept as adjacent, not identical, milestones in §14's map for
this reason.

### 2.2 LLM as advisor, never owner — already this codebase's standing principle

This is not a new architectural decision Phase 12 introduces — it's already how `planner::plan` works,
verified directly:

- The model only ever picks from a closed vocabulary it's shown (`capabilities.describe_for_planner()`)
  — it cannot invent a capability name (`validate_plan` rejects unknown names outright,
  `skills/planner.rs:129`).
- Its raw output is never trusted directly — `extract_json` + `validate_plan`'s validate-then-retry-once
  loop stands between the model's text and anything that executes.
- `docs/skill-engine.md:414`'s own stated principle: "the model can only get *which* wrong, never *where
  exactly*" — coordinates, file paths, and key sequences never appear in any capability's `params_schema`
  in the first place.

Every stage below follows this same shape: the LLM (still local, still `phi3:mini` via `ollama::generate`)
proposes an interpretation, disambiguation, or ranking; deterministic Rust code validates it and —
critically, matching 12A's own design (§4) — **degrades to today's behavior on any failure**, rather than
ever making the pipeline less reliable than it was before Phase 12 existed. A new stage's own model call
failing must never be a harder failure mode than the stage not existing at all.

---

## 3. Testing strategy

Same discipline as the other three governing docs: pure-function unit tests only (prompt-shape assertions,
JSON-extraction edge cases, validation-and-degrade paths) — no real Ollama network calls in
`cargo test --lib`, matching `planner.rs`'s own established convention (`plan()`'s live-Ollama call path
itself is never unit-tested, only its constituent pure functions are). Any stage that needs a live
`SkillContext`/`WorldModel` inherits the same constraint `docs/skill-engine.md` §3 already established for
skill primitives ("`SkillContext` cannot be cheaply constructed in a unit test") — those get frontend/
manual real-device verification, not unit tests, same as skill primitives always have.

---

## 4. Intent Analyzer — implemented (12A)

**Before:** `planner::plan` receives the raw request string with no upstream triage at all — an
ambiguous request is planned exactly like an unambiguous one, with the model silently picking one
interpretation.

**After:** A new stage, `skills::intent::analyze_intent`, runs before `planner::plan` and decides one of
two things, using one Ollama call over the same closed capability vocabulary
(`capabilities.describe_for_planner()`) the planner itself already uses:

- **Clear** — the request is concrete and actionable given what Luna can actually do. The model may
  restate it as a single, normalized goal sentence (expanding vague language into something concrete
  without inventing details the user didn't imply) — this normalized `goal` is what gets handed to
  `planner::plan`, not the raw request.
- **Needs clarification** — the request is ambiguous enough that Luna could reasonably act on more than
  one meaningfully different interpretation given its actual capabilities. The model writes one short,
  specific clarifying question rather than guessing.

**Design choices, and why:**

- **No `Result`/error return.** `analyze_intent`'s signature is `async fn analyze_intent(...) ->
  IntentAnalysis`, not `Result<IntentAnalysis, SkillError>`. Same validate-then-retry-once shape as
  `planner::plan`, but on exhausting both attempts it degrades to `IntentAnalysis::Clear { goal:
  request.to_string() }` — today's exact behavior, unchanged — rather than `planner::plan`'s hard failure.
  This is a deliberate divergence: `planner::plan` has no safe fallback ("there is no safe default
  computer action," its own doc comment), but Intent Analysis does — plan the raw request, exactly as
  Luna did before this stage existed. 12A must never make planning *less* reliable than it was.
- **No `WorldModel` input this milestone.** Text + capabilities only. World-state-aware intent analysis
  (e.g. resolving "close this" using what's actually frontmost) is explicitly 12B's job — keeping this
  boundary clean the way 11.5B's bare `WorldModel` skeleton stayed clean of 11.5F's later digest
  injection.
- **No run is ever journaled for a `NeedsClarification` outcome.** `commands/skills.rs::skill_plan` only
  reaches `state.0.run_plan(...)` (the only thing that creates a `skill_runs` row) on the `Clear` branch —
  so this stage needed zero database schema changes.
- **The stored run request stays the user's literal words, not the normalized goal.** `run_plan` journals
  its `request` argument, which 11H's `replan` later reads verbatim to build its augmented failure prompt
  (`skills/engine.rs:360`) — `commands/skills.rs::skill_plan` passes the *raw* `request` there, and only
  the *normalized* `goal` into `planner::plan` itself, so replan fidelity to the user's actual words is
  unaffected by this stage existing.

**Files:** `src-tauri/src/ollama/mod.rs` (new shared `extract_json_object<T>` helper, lifting the
brace-depth-aware JSON extraction `skills/planner.rs` and `workmode/plan.rs` previously duplicated
byte-for-byte); `src-tauri/src/skills/intent.rs` (new); `src-tauri/src/skills/mod.rs` (registration);
`src-tauri/src/commands/skills.rs` (`skill_plan` wiring, new `SkillPlanOutcome` enum); frontend
`src/lib/ipc.ts`/`src/state/skillStore.ts`/`src/views/SkillsView.tsx` (new `ClarificationPanel`, mirroring
the `ResumePanel` pattern 11I already established for the `awaiting_user` pause).

---

## 5. World Analyzer — implemented (12B, reduced scope — see correction below)

**Before (12A's actual state):** 11.5F already injects a bounded world-state digest — frontmost window
identity, salient AX element text/roles, the World Model's real vision summary — into `planner::plan`'s
prompt as unstructured text (`skills/planner.rs::world_digest`). It's read once per `plan()` call and
never touched again; nothing structured is extracted from it, and Intent Analysis (12A) deliberately
doesn't consume it either (§4).

**A correction against this section's original plan, found during implementation:** the original text
proposed feeding the digest into "Intent Analysis *and* Constraint Analysis," as a genuinely *structured*
input (e.g. Constraint Analysis directly querying the AX tree rather than reading a paragraph). Constraint
Analysis (§7, 12C) does not exist yet — there is exactly one real consumer to wire today, Intent Analysis,
and it's LLM-prompted the same way `planner::plan` is, so the same *textual* digest format serves it
identically well; there was no actual need for (or possible consumer of) a non-text structured query
surface this pass. Building one now, with nothing to call it, would be speculative. The genuinely
structured-*query* half of this section's original vision (§5's own "is there a window whose title matches
X currently frontmost" example) is deferred to whichever milestone actually needs it — most likely 12C,
once Constraint Analysis exists as a real caller.

**After (as actually built):** `WorldSnapshot::digest()` (`world/snapshot.rs`) — the digest-formatting
logic itself, moved verbatim from `skills::planner::world_digest` now that a second consumer needs the
identical formatting. A method on the type it describes is the right home per `skills/mod.rs`'s own stated
dependency direction (`skills` depends on `world`, never the reverse) — putting it on `WorldSnapshot`
itself, rather than duplicating it a second time in `skills::intent` (as `ollama::extract_json_object` was
extracted in 12A for the same "about to have a second copy" reason), avoids a lateral `skills::intent` →
`skills::planner` coupling between sibling modules that would otherwise be needed to share it.
`skills::planner::plan` updated to call `WorldSnapshot::digest` instead of its own now-deleted private
copy — pure refactor, its own tests unaffected (`build_prompt`'s tests only ever needed a plain
`Option<&str>`, never the digest logic itself; the 3 `world_digest_*` tests were ported to
`world::snapshot::tests` instead of duplicated, net zero test-count change on that side).
`skills::intent::analyze_intent` gained a `world: &WorldModel` parameter and the exact same best-effort
discipline `planner::plan` already uses: one `world.snapshot()` attempt, degrading to no world context on
failure, the resulting digest reused across both attempts of the retry loop rather than re-snapshotting
per attempt.

---

## 6. Capability Matcher — implemented (12D, `params_schema` enforcement only — see correction below)

**Before:** `CapabilityRegistry`/`Capability::resolve`/`describe_for_planner` (`skills/capability.rs`)
already implemented closed-vocabulary capability matching — the planner already only ever picked from
capabilities Luna actually has, described with a name/description/`params_schema` triple. This was
substantially built; it was never a Phase 12 gap in the way the other stages were. What was missing:
`params_schema` was never actually enforced (§1's correction) — a capability's declared schema was
descriptive only, never validated against what the LLM actually supplied.

**After:** `skills::capability::validate_against_schema(params, schema) -> Result<(), String>` — a
deliberately **minimal, non-general** JSON Schema validator, scoped to exactly the subset every
`params_schema` in this codebase actually uses (verified by direct inspection of all of them): top-level
`"type": "object"`, per-field `type`, per-field `enum` (used by `press_key`'s `key` field), and
`required`. No nested schemas, no `oneOf`/pattern/`minLength`/etc. — pulling in a full JSON Schema crate
for features nothing here uses would have been speculative; this is a hand-rolled validator sized to the
real, verified need, the same discipline `extract_json_object`/`WorldSnapshot::digest` already followed
for their own shared extractions. Wired into `skills::planner::validate_plan`, which previously only
checked a step's capability *name* — it now also rejects a step whose `params` fail that capability's own
schema, feeding the existing validate-then-retry-once loop instead of silently letting malformed params
through to execution. `docs/skill-engine.md:414` (the doc whose claim turned out not to match the code,
§1) now carries a historical note rather than repeating the same inaccuracy going forward.

**A correction against this section's original plan — "capability *selection quality*"
(ranking/disambiguation when multiple capabilities could satisfy the same sub-goal) is deferred, not
built:** verified directly there's no current scenario producing multiple *candidate* capabilities for the
same sub-goal to rank between — the Goal Decomposer that would create that situation is itself deferred
(12C's own correction, §7). Building a ranking mechanism with nothing yet producing ranking candidates
would be speculative, the same "no consumer yet" reasoning already applied twice in this document (12B's
structured-query surface, 12C's Goal Decomposer generalization). Revisit alongside whichever milestone
first needs it.

---

## 7. Constraint Analyzer — implemented (12C, reduced scope — see correction below); Goal Decomposer — deferred

**Before:** No feasibility or already-satisfied check existed anywhere. "Open Photoshop" was planned and
attempted even if Photoshop isn't installed; "open Safari" launched `launch_app` even if Safari was
already the frontmost, focused application.

**A correction against this section's original plan, found during implementation:** the plan proposed "an
optional, capability-level hook — mirroring how `Skill::recovery()` is an optional trait method with a
default." Verified directly: **no new trait method is actually needed.** `Capability::resolve` already
returns `Result<Vec<SkillStep>, SkillError>` — an empty `Vec` already means "nothing to do" and
`Err(SkillError::PreconditionFailed(...))` already means "can't be done," both usable *today* by any
capability's own `resolve()` implementation (`OrganizeFolderCapability` already does the feasibility half,
via `scan::scan(&root_path).map_err(SkillError::PreconditionFailed)?`). Adding a second, parallel
`already_satisfied` trait method with a default would have been new surface duplicating a decision the
existing contract already expresses — simpler to just use it.

**After (as actually built):** `LaunchAppCapability` (`skills/capabilities.rs`) — a bespoke `Capability`
impl replacing `launch_app`'s generic `IdentityCapability` registration (same "genuinely divergent
capability" pattern `OrganizeFolderCapability` already established), demonstrating both checks through the
existing contract:
- **Feasibility:** rejects with `PreconditionFailed` if no application exists at the given `app_path`,
  before ever producing a step.
- **Already-satisfied:** resolves to an empty step list if the target app is already frontmost (the exact
  same `app_display_name`/frontmost-match comparison `launch_app::verify` already uses for its own success
  condition — extracted to a shared `launch_app::is_frontmost` so both call sites, "was it launched" and
  "does it need launching," stay in sync).

The decision logic itself (`capabilities::launch_app_decision`) is a pure function over an
already-fetched `Option<&WorldSnapshot>`, not the live `WorldModel` `Capability::resolve` receives — kept
directly unit-testable with a plain `WorldSnapshot` fixture, no fake `ScreenStateDetector`/vision pipeline
needed, mirroring the pure-core-thin-async-shell discipline every other stage in this document follows.

**Goal Decomposer — deferred, not built this pass.** The design doc's own §2.1 already flagged this as
entangled with capability-authoring; verified directly there is still only one real multi-step decomposer
in the codebase (`OrganizeFolderCapability`) and no second dynamic capability yet needing a generalized
version of its scan→classify→plan shape. Generalizing a pattern with exactly one consumer would be
speculative — the same "no real consumer yet" reasoning 12B already applied to its own deferred
structured-query surface. Revisit once a second capability genuinely needs multi-step decomposition.

---

## 8. Plan Optimizer — implemented (12E, narrowed scope — see correction below)

**Before:** The only existing optimization anywhere was `OrganizeFolderCapability`'s mkdir-skip
(`workmode/plan.rs:177`, filtering folder-creation ops against `existing_top_level_dirs`). `CompositeSkill`
is fully static (`skills/composite/mod.rs:88-107`) — it always runs its complete fixed step list.

**A correction against this section's original plan, found during implementation:** the plan proposed
generalizing "skip a step if its effect is already true" as a *new*, separate pass over the resolved
`SkillStep` sequence, "the same already-satisfied primitive 12C builds... applied per-step across a whole
plan." Verified directly: **this is already what happens, structurally, with no new pass needed.** 12C's
correction (§7) established that "already satisfied" is expressed through `Capability::resolve` itself
returning an empty `Vec<SkillStep>` — and `plan_capabilities` (`skills/engine.rs`) already accumulates
every capability's resolved steps by extending one `Vec`, so a capability resolving to zero steps (12C's
`LaunchAppCapability`, or `OrganizeFolderCapability`'s own pre-existing mkdir-skip) already, today,
produces exactly the "shorter plan" outcome this section wanted — no second pass over an already-assembled
`SkillStep` list was ever necessary. Building one would have duplicated a decision the capability layer
already made once, correctly.

**What's genuinely new and real, found by looking past the original plan's framing:** nothing catches
*redundant* steps within a single resolved plan — e.g. the LLM proposing the same click twice in a row.
**After:** `dedup_adjacent_steps` (`skills/engine.rs`) drops exact-duplicate *consecutive* resolved steps
(same skill, identical params) before journaling — a pure function over `Vec<SkillStep>`, called from
`plan_capabilities` right after accumulating every capability's resolved steps, before the `MAX_STEPS`
check. Deliberately adjacent-only, not whole-plan dedup: the same step recurring later, separated by other
steps, may be intentional. 5 unit tests (consecutive duplicate collapses, non-adjacent duplicates
preserved, different params/skills preserved, a longer run of 3 identical steps collapsing to 1).
Reordering (the other half of the original architecture diagram's "skipped or reordered") remains
undesigned — no concrete, observed case motivating it yet.

---

## 9. Risk Evaluator — implemented (12F, narrowed scope by deliberate choice — see correction below)

**Before:** `RiskLevel` (`ReadOnly`/`Reversible`/`Destructive`, `skills/metadata.rs:10-18`) existed on
every skill's metadata, but nothing proactively gated on it at plan time. Its only two consumers: the 11H
replan guard and the coarse, non-risk-specific whole-plan Preview/Auto mode toggle. Verified while
implementing this section: `docs/skill-engine.md:411` separately claims a "risk-tiered safety flow" —
`Destructive` steps get resolve → highlight → explicit approval → only-then-execute, per-step, in Preview
Mode — but this **also doesn't exist**, the same kind of doc/code mismatch as §1's `params_schema` finding.
Preview mode's approval is a single whole-plan gate; nothing pauses a run specifically because one step's
risk is `Destructive`. And, more concretely: **before this milestone, the Preview-mode plan wasn't even
shown to the user before approval at all** — `skillStore.ts`'s `plan()` action never fetched the journaled
plan's steps in Preview mode (only Auto mode did, after the fact, once already executed), so "approve" was
approving a plan the user had never actually seen.

**A correction against this section's original plan, found during implementation:** the plan proposed a
predictive "what could go wrong" pass mirroring `FailureDetector`. Verified directly: `FailureDetector`'s
own checks (`AppPresenceDetector`, `TargetDisappearedDetector`, etc.) are all about *live, observable*
conditions at execution time — there's no deterministic way to predict a `TargetDisappeared`- or
`PermissionRevoked`-shaped failure ahead of time without either real historical failure-rate data (Luna
collects none) or duplicating 12C's feasibility check (already real). Building a second, speculative
"prediction" mechanism with no concrete signal to predict from would have been exactly the kind of
non-evidence-based addition this document's own §2.2 principle argues against. **Also deliberately not
built:** making `RunMode::Auto` pause on `Destructive` steps despite the user having explicitly chosen a
mode whose entire contract is "don't ask." Changing when a `Destructive` action requires confirmation is a
safety-relevant product decision, not an internal refactor — not something to change unilaterally under a
broad "proceed through remaining milestones" instruction.

**After (the real, safe, concrete piece):** Preview mode's *existing* single approval gate is now actually
informed. `StepResult` gained a `risk: Option<String>` field, populated by `Journal::get_run` (which
already read every other `skill_steps` column but never this one) — `None` on the live per-step event
path (`runtime::orchestrator`'s constructions), since every consumer that needs it is reading an
*unapproved* plan via `get_run`, not a live-executing one. `skillStore.ts`'s `plan()` now fetches
`skillGetRun` in both modes, not just Auto, so a Preview-mode plan's steps (skill name, and a risk badge
for anything above `ReadOnly`) render before the user ever clicks "Approve." Fixed a real regression this
surfaced while implementing it: `SkillsView.tsx`'s `awaitingApproval`/row-source logic previously used
`run === null` as its "not yet approved" signal, which broke once `run` became populated pre-approval —
corrected to key off `run?.status === "planned"` instead, and `approve()` now clears `run` back to `null`
right as execution starts so the live step-by-step display isn't masked by the stale pre-approval snapshot
during the run itself.

---

## 10. Adaptive Replanning, made predictive (12G) — genuinely blocked, not built this pass

**Before:** 11H's `Replan` (`skills/engine.rs::replan`) is entirely reactive — it only runs after a step
has already failed, re-invoking `planner::plan` with the failure appended as context. It already benefits
from 12B's world-digest injection automatically (it calls the same `planner::plan`), so no changes were
needed there.

**Why this milestone is not built, rather than narrowed like the others:** its entire premise —
"feed §9's predicted-failure findings back into planning before a risky step runs" — depends on a
predictive-failure mechanism from 12F (§9) that was **deliberately not built**, because no real,
deterministic signal existed to predict from (verified there, not re-litigated here). 12G cannot be
narrowed to something real the way 12B/12C/12D/12E/12F each were, because there is no smaller version of
"predictive replanning" that doesn't first require the prediction mechanism itself — building a hollow
version now would mean inventing exactly the speculative machinery 12F already declined to invent, just
one milestone later. Checked for a genuinely different, non-predictive improvement to replanning itself
that might be hiding under this milestone's name: none found — `replan` is otherwise sound and unchanged
by anything else in this phase.

**Revisit condition:** if a future need introduces a real, evidence-based failure-likelihood signal (e.g.
Luna starts tracking per-skill failure rates, or a user-reported pattern emerges), 12G becomes buildable
then, grounded in that real signal rather than an imagined one now.

---

## 11. Goal Completion Verification — implemented (12H, small correction — see below)

**Before:** `Skill::verify()` (`skills/mod.rs:62-63`) verifies exactly one step's own outcome. Nothing
checked whether the *overall* multi-step user goal was actually achieved — a run was `"done"` purely
structurally, when every step finished without failure or pause, never by re-checking the original goal
against the world.

**A small correction against this section's original plan:** it proposed re-asking "12A's own normalized
goal statement." Verified directly: 12A's normalized goal is never persisted anywhere past the single
`skill_plan` call that produces it — `commands/skills.rs::skill_plan` deliberately journals `run_plan`
with the *raw* `request` (12A's own correction, §4/§9), so 11H's `replan` reads the user's literal words,
not the LLM's rewritten version. Re-deriving the normalized goal for this check would mean either a second
schema column or a redundant intent-analysis call. Simpler: this check is advisory, not precise-enough-to-
need the normalized phrasing — the raw stored `request` (already read via the existing
`Journal::run_request`, built for `replan`) works exactly as well as a goal statement to hand the model.

**After:** `skills::goal_verification::verify_goal_completion(request, ollama_client, model, world)` — one
`world.snapshot()` (not retried; a snapshot failure means nothing to honestly verify against, so the whole
check returns `None` rather than guessing), then a validate-then-retry-once model call asking "given what's
now on screen, does it look like this request was accomplished" — same shape as `analyze_intent`/
`planner::plan`. Purely advisory: never blocks, never changes a run's `status`, degrades to `None` on any
failure. Wired into `SkillEngine::run()` (not the pure `RunOrchestrator` core, which stays free of network
calls per Phase 11B's own design) — computed once, only after a run reaches `"done"`, using the same
`Journal::run_request` read `replan` already established. `RunSummary` gained a `goal_verification: Option
<GoalVerification>` field, `None` from every other source (`Journal::get_run`'s plain DB read, any
non-`"done"` outcome) since recomputing it on every reload isn't worth the extra model call for an
advisory signal. Surfaced in the frontend as a small banner next to the step list once a run finishes.

---

## 12. Out of scope for Phase 12

- **Fully autonomous, ungated replanning or execution** — every stage above still routes through the
  existing Skill Engine's approval/pause machinery (Preview/Auto modes, `awaiting_user`,
  `awaiting_approval`); Phase 12 makes planning smarter, it does not remove the human from the loop any
  more than Phase 11 already conservatively chose to (§10's citation).
- **A new LLM provider or model.** Every stage stays on local `phi3:mini` via the existing
  `ollama::generate` — no cloud dependency, matching Luna's privacy-first stance unchanged.
- **Rewriting `Capability::resolve`'s trait shape or `SkillStep`.** 12D extends what capabilities can be
  matched/validated against, not the trait contract itself.
- **Fixing `docs/skill-engine.md:414`/`:423`'s params-schema claim in that document directly** — noted
  here as a correction (§1), actually fixed (both in code and in that doc) when 12D lands.

---

## 13. Planner Intelligence Validation — audited (12I, no gaps found; real-device pass still human-only)

**What this milestone actually turned out to be, verified by auditing rather than assumed:** the original
plan proposed "a broader integration-style test suite exercising realistic ambiguous/already-satisfied/
infeasible/risky goal scenarios through every stage together." Checked directly against the same hard
constraint every prior phase in this codebase has hit (`docs/skill-engine.md` §3: `SkillContext`/
`SkillEngine` cannot be cheaply constructed in a unit test — no fake `AppHandle` exists for the concrete
Tauri runtime type every handle-holding type here hardcodes) — a true integration test exercising the real
`commands::skills::skill_plan` end-to-end (real Ollama call, real `AppHandle`) is not buildable as a unit
test here, exactly as it wasn't for Phase 10/11/11.5's own "real device pass" milestones (10I/11J,
11.5's own real-device notes).

**Audit performed instead: does the scenario coverage 12I wanted already exist, scattered across 12A–12H's
own milestone tests?** Checked each scenario named in this document's own problem statement (§1) against
the actual test suite:

| Scenario | Covered by |
|---|---|
| Ambiguous request → clarifying question | `intent::tests::validate_intent_accepts_an_unclear_response_with_a_question` |
| Clear request → normalized goal | `intent::tests::validate_intent_accepts_a_clear_response_with_a_goal` |
| Already-satisfied (app already frontmost) | `capabilities::tests::launch_app_decision_is_already_satisfied_when_the_app_is_already_frontmost` |
| Infeasible (app doesn't exist) | `capabilities::tests::launch_app_decision_rejects_a_nonexistent_app_path` |
| Malformed/invalid params rejected | `capability::tests::validate_against_schema_*`, `planner::tests::validate_plan_rejects_params_that_fail_the_capabilitys_own_schema` |
| Redundant consecutive steps collapsed | `engine::tests::dedup_adjacent_steps_*` |
| Risk surfaced before approval | `orchestrator::tests::get_run_surfaces_each_steps_journaled_risk_level` |
| Goal achieved / not achieved | `goal_verification::tests::validate_accepts_an_achieved_response_with_a_reason` / `..._a_not_achieved_response...` |

**Result: no gap found.** Every scenario this document names is already exercised by a pure-function unit
test, built as part of the milestone that introduced it — not because 12I added anything new, but because
each earlier milestone's own "verify before building" discipline already produced this coverage as a
byproduct. Writing new tests here would have duplicated existing ones rather than closing a real gap.

**What remains genuinely open, unchanged from every prior phase:** an actual live run through the real
Tauri GUI with a real Ollama instance — confirmed again this session (as it was right after 12A) that
Ollama isn't reachable in this sandboxed environment. This needs a human with a real macOS session, exactly
like 10I/11J and Phase 11.5's own real-device gap. Not a new limitation 12I discovered — the same one this
whole project has carried since Phase 10.

---

## 14. Milestone-to-section map

| Milestone | Scope | Primary section | New/changed files |
|---|---|---|---|
| 12A | Intent Analyzer — clarity check + goal normalization, purely additive, degrades to today's behavior on any failure. | §4 | `ollama/mod.rs`, `skills/intent.rs`, `skills/mod.rs`, `commands/skills.rs`, `src/lib/ipc.ts`, `src/state/skillStore.ts`, `src/views/SkillsView.tsx` |
| 12B | World Analyzer, reduced scope (§5's correction): `WorldSnapshot::digest` shared between `planner::plan` and `intent::analyze_intent`, the only real consumer today. The structured-*query* half of the original vision deferred to 12C, once Constraint Analysis exists to actually call it. | §5 | `world/snapshot.rs`, `skills/planner.rs`, `skills/intent.rs`, `commands/skills.rs` |
| 12C | Constraint Analyzer, reduced scope (§7's correction): both checks expressed through the existing `Capability::resolve` contract, no new trait method. Demonstrated via `LaunchAppCapability`. Goal Decomposer deferred — no second consumer yet. | §7 | `skills/capabilities.rs`, `skills/primitive/launch_app.rs`, `skills/primitive/mod.rs` |
| 12D | Real `params_schema` enforcement (closes §1's correction), a minimal purpose-scoped validator. Selection-quality ranking deferred — no consumer yet (§6's correction). | §6 | `skills/capability.rs`, `skills/planner.rs`, `docs/skill-engine.md` (historical note) |
| 12E | Plan Optimizer, narrowed scope (§8's correction): the original "skip already-satisfied steps" goal turned out already achieved structurally by 12C. What's actually new: `dedup_adjacent_steps` drops consecutive redundant steps. Reordering undesigned. | §8 | `skills/engine.rs` |
| 12F | Risk Evaluator, narrowed scope (§9's correction): predictive failure analysis and per-step Destructive gating both deliberately not built (no real signal to predict from; changing Auto mode's contract is a product decision, not the agent's to make). What's real: risk surfaced through Preview mode's existing approval gate, which previously didn't even show the plan before approving. | §9 | `skills/engine.rs`, `skills/runtime/{journal,fakes,orchestrator}.rs`, `src/lib/ipc.ts`, `src/state/skillStore.ts`, `src/views/SkillsView.tsx` |
| 12G | **Not built** — genuinely blocked on 12F's deliberately-not-built prediction mechanism (§10). No files changed. Revisit only once a real failure-likelihood signal exists. | §10 | none |
| 12H | Goal Completion Verification, small correction (§11): uses the already-stored raw request (via the `replan`-established `Journal::run_request`) rather than re-deriving 12A's normalized goal. Advisory-only banner in the UI. | §11 | `skills/goal_verification.rs`, `skills/engine.rs`, `skills/runtime/{journal,fakes,orchestrator}.rs`, `src/lib/ipc.ts`, `src/views/SkillsView.tsx` |
| 12I *(testing, cross-cutting)* | Audited, not built new — every named scenario already covered by 12A–12H's own tests (§13's table). Real-device pass remains human-only, unchanged since Phase 10. | §13 | None (audit only) |

Each milestone gets explicit go-ahead before implementation, exactly as Phase 11.5 was staged;
`cargo check`/`cargo test --lib` stay green after every milestone.
