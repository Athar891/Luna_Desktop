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

---

## 15. Deterministic Intent Fast Path — implemented (Phase 12.3)

**Before:** every request, however lexically obvious, went through `intent::analyze_intent`'s Ollama
call. Real-device testing (post-12.2) found `phi3:mini` occasionally judging a fully deterministic
request — "Search Google for Rust ownership" — as ambiguous. Because 12.2B's ask-once policy converts a
second consecutive `NeedsClarification` into `Unsupported { code: AmbiguousIntent }`, an unlucky second
judgment on the clarified resubmission degraded straight to an honest refusal instead of ever reaching
the planner, even though nothing about the request was actually ambiguous.

**After:** `skills::intent::fast_path::recognize(request) -> Option<IntentAnalysis>` — a lexical
classifier, not an intelligent one — runs before `analyze_intent` is even called
(`commands/skills.rs::skill_plan`). It recognizes three narrow, deterministic shapes and produces
`IntentAnalysis::Clear` directly, with **zero Ollama calls**:

- **Application launch** — "open/launch/start &lt;app&gt;", reusing the already-tested
  `planner::bare_launch_app_name` rather than re-implementing the same rule twice. In practice this
  exact shape is normally already intercepted one layer earlier, by the pre-existing (12.2F)
  `commands::skills::fast_path_launch`, which bypasses intent *and* planner entirely — this recognizer
  exists so the fast path module is complete and independently testable, and as a safety net for the
  (normally unreachable) case where `launch_app` isn't registered.
- **Browser search** — "search &lt;engine&gt; for &lt;query&gt;", "search for &lt;query&gt;" (engine
  defaults to Google), and "&lt;engine&gt; &lt;query&gt;" as a bare verb (e.g. "google Rust ownership"),
  across the four engines Luna's `search_in_browser` capability is actually used for in practice
  (Google/GitHub/YouTube/StackOverflow). Normalizes to `Search {Engine} for "{query}"`, category
  `Browser`. Deliberately does **not** match a completely bare "search &lt;query&gt;" with neither "for"
  nor a recognized engine — a shape too easily a non-browser request in disguise (e.g. "search my
  Downloads for invoices") to guess safely.
- **Simple UI actions** — "click &lt;description&gt;", "press &lt;key&gt;", "type &lt;text&gt;", category
  `UiInteraction`. Only the lexical shape is recognized; which of `click_element`/`press_key`/`type_text`
  actually applies, and how to fill each one's own schema-validated `params`, is still entirely the
  planner's job.
- **Window operations** ("close/maximize/minimize window") are deliberately **not** recognized: no
  `close_window`/`maximize_window`/`minimize_window` capability exists in the registry. Recognizing the
  lexical shape with nothing for the planner to route it to would just relabel an honest "no capability"
  refusal as a fast-path bug — add a recognizer once one of those capabilities actually ships.

**What the fast path never does** (enforced by review, not just convention): call Ollama, inspect the
`WorldModel`, inspect the screen, execute a capability, or invoke the planner. It only inspects the raw
request string and produces the same `{goal, categories}` shape `analyze_intent`'s own `Clear` branch
already produces. Everything downstream — the planner's own Ollama call, capability selection, and
`params_schema` validation — runs exactly as it did before this phase; a fast-path match only ever skips
the *intent* stage's LLM call, never planner-stage reasoning or validation. `NeedsClarification` and
`Unsupported` are never produced by the fast path — anything it isn't confident about returns `None`
and falls through to `analyze_intent` unchanged, so ambiguous requests ("Clean my Downloads") and
requests with no matching capability ("Delete folder") still go through the exact same LLM-mediated path
they always did.

**Observability (12.3D):** `commands/skills.rs::skill_plan` now logs, on every call, whether the fast
path matched or was skipped (`"skill_plan: fast path matched..."` / `"...fast path skipped, using intent
LLM"`), the resulting `goal`/`categories`, and — inside `analyze_intent` itself — the model's raw
self-reported `confidence` alongside every existing `Clear`/`NeedsClarification`/`Unsupported` log line
(previously parsed and consumed internally by `validate_intent`'s low-confidence override, but never
itself surfaced in a log). `planner::plan` now logs the `categories` it's filtering the vocabulary to,
at the start of every call, independent of the eventual outcome.

**Local metrics (12.3E):** `skills::metrics::PlannerMetrics` — a small set of relaxed atomic counters
(fast-path hits/misses, LLM intent calls, clarification count, unsupported count, planner
success/failure, average intent/planner latency in ms), managed as their own Tauri state
(`PlannerMetricsState`) rather than a new field on `SkillEngine`, so this is purely additive — no
existing public API changed. Readable via the new `skill_metrics` command. Local-only: nothing here is
ever sent anywhere. Deliberately scoped to only the Phase 12.3A fast path, not the older 12.2F bare-launch
shortcut (which already bypasses both stages and has its own dedicated log line) — folding both into one
counter would blur exactly the comparison these metrics exist to make.

**Files:** `skills/intent/mod.rs` (moved from `skills/intent.rs` to a directory module so
`fast_path.rs` could live alongside it; confidence now threaded into the existing log lines),
`skills/intent/fast_path.rs` (new), `skills/metrics.rs` (new), `skills/planner.rs` (one new log line,
no behavior change), `skills/capabilities.rs` (three new regression tests proving the real, fully
registered vocabulary actually respects the categories the fast path/intent stage hand the planner),
`commands/skills.rs` (fast-path wiring, `PlannerMetricsState`, `skill_metrics` command), `lib.rs`
(state registration, handler registration).

**Testing:** pure-function unit tests only, same discipline as every other stage in this document — no
live Ollama call. `fast_path::tests` covers every example in the phase brief (app launch, all four
search-engine shapes, UI actions) plus two negative-space guarantees: genuinely ambiguous requests
("Clean my Downloads", "Fix my files", "Organize Desktop") and requests with no matching capability
("Delete folder", "Rename file", "Move folder", the three window operations) all correctly return `None`
rather than being fast-pathed — the deterministic, unit-testable half of "still asks for clarification" /
"still refuses honestly," respectively; the LLM-mediated half of those two behaviors is exercised the
same way it always has been (`intent::tests`, unchanged). `capabilities::tests` gained three
registry-level regression tests confirming `describe_for_planner_filtered` actually narrows to
`search_in_browser`/`launch_app`/`click_element`+`press_key`+`type_text` under
`Browser`/`Application`/`UiInteraction` respectively, against the real, fully-registered capability
vocabulary (`primitive::register_all` + `composite::register_all` + `capabilities::register_all`), not
just a synthetic fixture — closing the gap between "the fast path assigns category X" and "the planner
actually sees the right capabilities when filtered to X."

**Build/test verification (this sandbox):** `cargo fmt` clean; `cargo build --lib` clean (53
pre-existing warnings, identical set to the 12.2 baseline, none in any file this phase touched);
`cargo clippy --lib --all-features` clean in every file this phase touched (81 total warnings, all
pre-existing and unrelated — confirmed by grepping the full clippy output for each changed path); `cargo
test --lib` (with the documented known-flaky skip list, §6 of `HANDOFF.md`, unchanged from every prior
phase): **1286 passing**, 0 failed, 1 ignored — up from 1261 at the end of 12.2 (net +25 tests: 15 in
`fast_path::tests`, 4 in `metrics::tests`, 3 new registry-level regression tests in `capabilities::tests`,
plus a small number from pre-existing suite growth between sessions). No test was skipped, disabled, or
weakened to make the suite pass.

**Real-device verification (human-only, same standing limitation as every prior Phase 12 milestone):**
this sandbox has no live Ollama instance and no real macOS AX/GUI session (confirmed again this phase,
unchanged since Phase 10/11.5/12A) — the manual acceptance checklist below must be run by a human on a
real machine before this phase is considered fully closed, exactly as 12I's own audit (§13) flagged for
the rest of Phase 12.

### 15.1 Manual acceptance checklist (run on a real machine, with Ollama running)

**Must pass — fast path, zero clarification, zero ambiguity:**

| # | Request | Expected |
|---|---|---|
| 1 | Open Finder | Finder launches directly, no clarifying question |
| 2 | Open Calculator | Calculator launches directly |
| 3 | Open Safari | Safari launches directly |
| 4 | Search Google for Rust ownership | Browser opens/focuses, searches Google for "Rust ownership" — **this is the regression this phase exists to fix**; must never say "still ambiguous after asking once" |
| 5 | Search GitHub for Tokio | Searches GitHub for "Tokio" |
| 6 | Search YouTube for Rust | Searches YouTube for "Rust" |
| 7 | Search StackOverflow for Axum | Searches StackOverflow for "Axum" |

For 4–7, confirm in the logs (`RUST_LOG=info` or higher) that `"skill_plan: fast path matched, no intent
LLM call"` appears — proof the intent LLM was genuinely skipped, not just that the request happened to
succeed.

**Must clarify exactly once, never twice:**

| # | Request | Expected |
|---|---|---|
| 8 | Clean my Downloads | One clarifying question; answering it proceeds to a plan (or an honest refusal if the clarified request still has no matching capability) — never a second question |
| 9 | Organize Desktop | Same — exactly one clarifying round |

**Must honestly refuse, never invent a workflow:**

| # | Request | Expected |
|---|---|---|
| 10 | Create folder LunaTest | Honest `Unsupported` response — Luna has no folder-creation capability |
| 11 | Delete folder LunaTest | Honest `Unsupported` response |
| 12 | Rename folder LunaTest | Honest `Unsupported` response |

**Must never, under any of the above:** invent a capability that doesn't exist; launch an unrelated
application (e.g. opening Safari for a file-deletion request); hallucinate a multi-step workflow for a
request nothing in the registry actually covers; ask more than one clarifying question for the same
original request.

### 15.2 Performance comparison — Phase 12.2 vs Phase 12.3

No live Ollama instance is reachable in this sandbox (the same standing limitation noted throughout
this document), so the numbers below are derived from direct code-path reasoning, not a measured
benchmark — a human with a real Ollama instance should record actual wall-clock numbers alongside this
table during the manual acceptance pass above.

| Request shape | Phase 12.2 path | Phase 12.3 path | Change |
|---|---|---|---|
| "Open Finder" | 12.2F bare-launch fast path (unchanged) — 0 LLM calls | Same 12.2F path, unaffected | none |
| "Search Google for Rust ownership" | 1 intent LLM call (sometimes 2, on a retry) + 1 planner LLM call — and, if the intent call misjudged ambiguity on a clarified resubmission, an outright `Unsupported` refusal with **no planner call at all** | `fast_path::recognize` matches in-process (µs, no I/O) → 1 planner LLM call only | **one full Ollama round trip removed** (typically 100s of ms to low seconds on a local `phi3:mini` call, per `HANDOFF.md`'s own prior latency notes on similar single-call paths) for every request the fast path recognizes; the misjudged-ambiguity failure mode is eliminated entirely for these shapes, not just made faster |
| "Search GitHub for Tokio" / YouTube / StackOverflow | Same as above | Same as above | Same improvement |
| "click Save" / "press Enter" / "type hello" | 1 intent LLM call + 1 planner LLM call | `fast_path::recognize` matches in-process → 1 planner LLM call only | One LLM round trip removed; planner LLM call is unchanged (still resolves which primitive and what params) |
| "Clean my Downloads" (genuinely ambiguous) | 1 intent LLM call | Unchanged — `fast_path::recognize` returns `None`, falls through to `analyze_intent` exactly as before | No change (correctly so — this phase must never fast-path a genuinely ambiguous request) |
| "Delete folder" (unsupported) | 1 intent LLM call, likely followed by a planner LLM call before an honest refusal, or an intent-stage refusal depending on the model's own judgment | Unchanged | No change |

**Net effect:** for every request shape the fast path recognizes — the exact set the phase brief calls
out (application launches, browser searches, simple UI actions) — one full Ollama round trip is removed
from the critical path, and the specific failure mode that motivated this phase (a deterministic browser
search occasionally misjudged as ambiguous, then hard-refused after the ask-once policy) is structurally
eliminated rather than merely made less likely. Requests outside the fast path's narrow, deterministic
vocabulary see no behavior change and no regression — they still go through the identical LLM-mediated
intent → planner pipeline Phase 12.2 established. `skill_metrics` (12.3E) lets a human confirm the actual
`avg_intent_latency_ms` improvement on their own machine by comparing it against a pre-12.3 build, or by
watching `fast_path_hits` climb relative to `llm_intent_calls` during real usage.

---

## 16. Execution Fast Path, Verification & World-Context Policy — implemented (Phase 12.4)

**Before Phase 12.4:** with the planner deterministic (12.1), intelligent (12.2), and fast at the
*intent* stage for obvious requests (12.3), two gaps remained, both confirmed by direct code reading
rather than measurement:

1. Only bare app-launch (`commands::skills::fast_path_launch`, 12.2F) skipped **both** LLM calls.
   `click`/`press`/`type` requests were recognized deterministically at the intent stage
   (`intent::fast_path::recognize`) but still incurred a full **planner** LLM call — and its own
   `world.snapshot()` — on a cold plan cache, even though their invocation is fully determined by
   the request text alone.
2. `SkillEngine::run` unconditionally ran `goal_verification::verify_goal_completion` after *every*
   successful (`"done"`) run — a fresh `world.snapshot()` (screenshot + vision, up to the ~8s
   stable-wait budget) plus up to two more Ollama calls — even for a plan as simple as a single
   `launch_app` step, which already confirmed itself cheaply via its own `verify()`
   (`platform::frontmost_app_name()`, no vision call). This redundant check was the single largest
   obstacle to a fast, perceptible app launch.

**After:** two additive, narrowly-scoped changes close both gaps, plus instrumentation to make the
result measurable on a real device.

### 16.1 Execution fast path for deterministic primitives (12.4A)

`skills::intent::fast_path::recognize_deterministic_action(request) -> Option<CapabilityInvocation>`
sits alongside `recognize` in the same module, sharing its parse (`parse_ui_action`) so the goal
string `recognize` surfaces and the invocation this function synthesizes can never drift apart from
an edit touching only one of the two. It recognizes exactly the three shapes `recognize_ui_action`
already did — "click &lt;description&gt;", "press &lt;key&gt;", "type &lt;text&gt;" — and returns the
concrete `click_element`/`press_key`/`type_text` invocation directly, with no model reasoning
involved in choosing it.

`commands::skills::skill_plan` gained a second fast-path branch, `fast_path_exec`, checked
immediately after the existing bare-launch branch (12.2F) and before intent analysis: if
`recognize_deterministic_action` matches **and** the target capability is actually registered
(mirroring `fast_path_launch`'s own registered-capability guard, so a textual match alone can never
synthesize an invocation for a capability the registry doesn't have), the invocation goes straight to
`run_plan` — **zero LLM calls**, intent or planner. Safety is identical to every prior fast path in
this codebase: only the *reasoning* is skipped, never the capability's own execution-time resolution
(`click_element`'s AX element lookup still happens fresh, exactly as if the planner had chosen it).

**Deliberately excluded:** application launch (already fully covered by 12.2F) and browser search.
`search_in_browser` doesn't launch a browser and its params don't encode which search engine to use
— synthesizing it directly would risk silently diverging from what the planner today actually
produces (a `launch_app` + `search_in_browser` sequence, engine-aware). Browser search stays on the
intent-fast-path + planner + plan-cache path established in 12.3/12.2H; a repeated identical search
still gets the plan-cache's one-LLM-call saving.

### 16.2 Lightweight verification policy (12.4B)

`skills::engine::plan_is_lightweight_verifiable(steps: &[StepResult]) -> bool` is `true` for an empty
plan (the capability resolved to "nothing to do" — e.g. `launch_app` finding the target already
frontmost) or a single step whose capability already performs its own cheap correctness check:
`launch_app` and `focus_window`, both verified via `platform::frontmost_app_name()`. It is `false`
for everything else, including a single `click_element`/`type_text`/`press_key` step — confirming a
click or keystroke actually landed genuinely requires looking at the screen, unlike confirming an app
came to front, so those keep the full holistic check even though 16.1 lets them skip planning.

`SkillEngine::run()` gates the existing 12H `goal_verification::verify_goal_completion` call on
`!plan_is_lightweight_verifiable(&summary.steps)`. When skipped, `RunSummary.goal_verification` stays
`None` — already a valid, frontend-handled value (the same one a snapshot failure produces) — and a
`tracing::info!` line records the skip explicitly, distinct from a genuine snapshot failure.

### 16.3 World-context policy

Not a new mechanism — a direct, structural consequence of 16.1 and 16.2 together, deliberately not
implemented as a separate snapshot-gating layer (nothing new to invalidate or get out of sync): a
request recognized by either fast path (12.2F's bare launch, or 12.4A's deterministic primitives)
never reaches `analyze_intent` or `planner::plan`, so neither of their pre-planning
`world.snapshot()` calls ever fires; a run whose plan is lightweight-verifiable never reaches the
post-execution `goal_verification` snapshot either. The result: a recognized "Open Finder" takes
**zero** world snapshots end to end. A recognized "click Save" takes zero *pre-planning* snapshots
but still takes the post-execution one (16.2) — correctly, since nothing about a click's success is
knowable from the request text alone.

### 16.4 Latency instrumentation (12.4D)

`skills::metrics::PlannerMetrics` gained three counters, additive to the existing 12.3E set and kept
in their own scope for the same reason `fast_path_hits`/`llm_intent_calls` are already scoped
narrowly (each counter should answer one clean question):

- `exec_fast_path_hits` — a 12.4A deterministic-primitive execution fast-path hit, distinct from
  12.3A's intent-only `fast_path_hits` and from 12.2F's bare-launch shortcut (still uncounted, as
  before).
- `verification_run` / `verification_skipped` — whether a successful run's holistic goal
  verification (12H) actually ran or was skipped per 16.2's policy.

All three are surfaced through the existing `skill_metrics` command/`PlannerMetricsSnapshot`, no new
command. `SkillEngine` now holds an `Arc<PlannerMetrics>` (constructed once in `lib.rs`'s `.setup()`
and shared with `commands::skills::PlannerMetricsState` via the same `Arc`) so the verification-skip
decision — made inside `SkillEngine::run()`, not at the command layer — can record its own counters
at the exact point it's decided.

`commands::skills::skill_plan` also gained a `total_ms` wall-clock timer spanning the whole command,
logged on every branch alongside the existing `intent_ms`/`plan_ms` — the single number to check
directly against the performance targets below, rather than summing per-stage logs by hand.

### 16.5 Performance targets

| Target | Mechanism |
|---|---|
| App launches < 300 ms | 12.2F (0 LLM calls, 0 pre-planning snapshot) + 16.2 (0 post-execution snapshot for a single `launch_app` step) |
| Browser searches < 500 ms | 12.3A intent fast path (0 intent LLM call) + 12.2H plan cache on repeat (0 planner LLM call); first-time searches still pay one planner LLM call by design (§16.1's exclusion) |
| No LLM call for a deterministic request | 12.2F (launch) + 16.1 (click/press/type) — both fully bypass intent and planner reasoning |

As with every prior Phase 12 milestone, **no live Ollama instance or real macOS GUI session is
reachable in this sandbox**, so these targets are argued from the code path (calls/snapshots
provably eliminated), not measured. §16.6 is the checklist for the human real-device pass that gives
them their first real numbers.

### 16.6 Manual acceptance checklist (run on a real machine, with Ollama running, `RUST_LOG=info`)

| # | Request | Expected |
|---|---|---|
| 1 | Open Finder | Launches directly; log line for the run shows no `goal_verify_ms` (verification-skipped line instead); `total_ms` should read well under 300 ms |
| 2 | click Save | Log shows `"skill_plan: fast path (deterministic action), no LLM call"`; a `goal_verify_ms` line still appears afterward (16.2 does not skip verification for this shape) |
| 3 | press Enter | Same as #2 |
| 4 | type hello | Same as #2 |
| 5 | Search Google for Rust ownership (first time) | Still resolves correctly, identical behavior to 12.3; `total_ms` should read under 500 ms |
| 6 | Same search repeated | Plan-cache hit (`"plan cache hit, no planner LLM call"`); faster than #5 |
| 7 | Clean my Downloads | Unchanged — one clarifying round, full verification if it ever completes a run |

Also confirm via `skill_metrics`: `exec_fast_path_hits` increments for #2–4; `verification_skipped`
increments for #1 (and any other lightweight run); `verification_run` increments for #2–7.

**Known limitations, disclosed up front:** `click`/`press`/`type` requests gain the LLM-call
elimination but not the verification-snapshot elimination — by design, not an oversight (§16.2).
Browser-search direct synthesis is deliberately deferred (§16.1) — first-time searches still pay one
planner LLM call. All latency numbers above are code-path-reasoned until the real-device pass records
actual wall-clock times.
