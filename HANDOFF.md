# Luna — Handoff Report

**Written:** 2026-07-17, latest session — **Phase 12.2 (Planner Intelligence, Performance &
Workflow Gating) is complete — no new user-visible capabilities, per Rule 1.** The user specified
this phase directly, after reviewing Phase 12.1's manual-verification checklist: 12.1 made the
planner *deterministic*; this phase's explicit charter was to make it *intelligent, fast, and
honest* before Phase 13 introduces any new capabilities. Grounded via three parallel Explore agents
re-reading the post-12.1 code, then three confirmed user decisions (retry-on-transient-only,
degrade-to-`Unsupported` instead of guessing, Plan Cache scoped to `launch_app`-only), then
implemented under the approved plan
(`/Users/athar/.claude/plans/i-actually-recommend-calling-immutable-lighthouse.md`, same filename as
12.1 — overwritten fresh for this phase, not a continuation). Read this section before touching
`skills::planner`, `skills::intent`, `skills::capability`, `skills::capabilities`, `skills::engine`
(the `plan_cache`/`is_cacheable_plan` addition), `world::engine::fuse`, or `commands::skills`.

**Root-cause analysis — four gaps, all confirmed by direct code reading against the actual post-12.1
code, not assumed:**

1. **The retry loop was mostly wasted latency, a direct, previously-invisible consequence of 12.1's
   own determinism fix.** `planner::plan`/`intent::analyze_intent` both retried once on *any*
   validation failure. But `ollama::generate` now runs at `temperature: 0` with a fixed seed
   (12.1D) — retrying the byte-identical prompt reliably reproduces the byte-identical response.
   The only case a retry can legitimately differ is a genuine transport-level error from
   `ollama::generate` itself (network hiccup, Ollama momentarily unreachable); retrying a
   parsed-but-invalid response gains nothing. This was real, measurable waste (up to 2x the
   necessary LLM calls on every failure path) that simply couldn't have been noticed before 12.1
   made sampling deterministic.
2. **Intent's exhausted-retry degrade violated this phase's own "never guess" rule.** Pre-12.2,
   exhausting both attempts fell through to `IntentAnalysis::Clear { goal: request.to_string() }` —
   i.e. "no usable model signal, so guess this request is clear and plan it directly." That is
   exactly the failure class 12.1 fixed one stage later (at the planner), just recurring one stage
   earlier, and it directly contradicts Phase 12.2's Rule 3. Confirmed by reading `intent.rs`'s own
   pre-12.2 doc comment, which stated this explicitly as intentional 12A design — a real, deliberate
   prior choice that this phase's new rule makes untenable, not a bug introduced elsewhere.
3. **A genuine, distinct browser-readiness gap survives 12.1E.** `WorldModel::fuse()` waits for
   pixel-level screen stability, then reads the AX (accessibility) tree exactly once with **no
   readiness check of its own**. A freshly-focused webview can be pixel-stable while its AX tree is
   still populating (the address bar element not yet materialized). 12.1E's `wait_for_settle_before`
   fix doesn't close this: its own AX read result is discarded (`let _ = ctx.world.wait_for_settle()`),
   and `click_element` performs a separate, equally un-guarded AX read moments later. Confirmed via a
   dedicated Explore pass tracing `fuse()`'s exact operation order and `read_focused_window_tree_of_
   frontmost_app`'s single-shot read, not assumed from the symptom alone.
4. **Capability selection showed the model all 14 capabilities on every single request**, regardless
   of how narrow the request obviously was ("Open Calculator" saw the identical vocabulary as "Clean
   Downloads") — a real, avoidable prompt-size/accuracy cost with no filtering mechanism at all.

**Ten changes landed in one pass** (grouped from the plan's 12.2A–J milestone labels into
implementation units; every milestone is covered):

1. **Retry policy (12.2D).** New `ollama::RequestFailure { Transient, Unparseable }` +
   `ollama::generate_json<T>` (a shared "call the model, extract typed JSON, and distinguish *why*
   it failed" helper — `RequestFailure::is_retryable()` is the one shared "worth retrying?"
   decision, used identically by both `planner::plan` and `intent::analyze_intent`). Both retry
   loops now `continue` only on `Transient`, `break` immediately on `Unparseable` or a validation
   rejection — roughly halving worst-case planning latency on the common failure path.
2. **Honest intent degrade + confidence + ask-once (12.2A/12.2B, part of 12.2J).**
   `intent::IntentConfidence { High, Medium, Low }`, parsed leniently (`parse_confidence` — an
   unrecognized/absent value is `None`, never a hard parse failure, so one garbled field can't break
   the whole response). `IntentAnalysis` gains a third variant, `Unsupported { reason, code }`,
   reached by: (a) a `clear: true` response self-reporting `low` confidence (the model's own claim of
   certainty isn't trusted), or (b) exhausting the retry budget with no valid signal at all — both
   now `code: LowConfidence`, replacing the old guess-to-`Clear` fallback. **Ask exactly once**:
   `analyze_intent` gained `already_clarified: bool` (extracted as the pure, testable
   `apply_ask_once_policy`) — a second consecutive `NeedsClarification` finding on an
   already-clarified request converts to `Unsupported { code: AmbiguousIntent }` instead of looping;
   `skillStore.ts`'s `answerClarification` calls `plan(true)` to signal this.
3. **Structured Unsupported reason codes (12.2J).** New `skills::result::UnsupportedReasonCode {
   NoCapability, AmbiguousIntent, LowConfidence }`, mirroring the established `RiskLevel`/
   `OutcomeStatus`/`RunMode` "small enum, `snake_case` on the wire, hand-mirrored as a TS
   string-literal union" convention exactly. `PlanOutcome::Unsupported`/`SkillPlanOutcome::
   Unsupported` both gained `code`; the planner's own refusal is always `NoCapability` (the other two
   codes are intent-stage-only, per Change 2).
4. **Capability categorization & gating (12.2C).** New `capability::CapabilityCategory {
   Application, UiInteraction, FileOrganization, Browser }` — `CapabilityDescriptor` gained
   `#[serde(skip)] category` (deliberately never shown to the model — a
   `category_is_never_serialized_into_the_planner_facing_json` test guards this the same way
   12.1's `describe_for_planner_never_leaks_skill_names` does for skill names). Static
   `capabilities::category_for(name)` assigns all 14 registered capabilities. Reuses the *same*
   intent-analysis LLM call (no extra round-trip): `IntentAnalysis::Clear` gained `categories:
   Vec<CapabilityCategory>`, self-reported by the model from a fixed enum shown in the prompt, parsed
   leniently (`parse_capability_category`, unrecognized values silently dropped). New
   `CapabilityRegistry::describe_for_planner_filtered` **fails open in both directions**: empty
   `categories` → full vocabulary; a filter matching *zero* capabilities → also falls back to the
   full vocabulary (Rule 4's correctness guarantee — mis-categorization can only narrow when it's
   actually safe to, never hide something a request might need).
5. **Capability list cache (12.2G).** `CapabilityRegistry` gained `sorted_cache:
   std::sync::OnceLock<Vec<CapabilityDescriptor>>` — confirmed safe with **no invalidation logic**
   by direct inspection of `lib.rs`'s `.setup()`: `register_all` completes synchronously before
   Tauri's `invoke_handler` ever dispatches a command, so the registry is provably immutable for the
   entire time any planning command can run. `describe_for_planner`/`_filtered` both read the cached
   sorted `Vec` instead of re-collecting/re-sorting the `HashMap` on every call.
6. **Fast path for bare app-launch (12.2F).** `commands::skills::fast_path_launch` (a pure,
   directly-tested function) checks the existing, already-tested `planner::bare_launch_app_name`
   heuristic **before** `intent::analyze_intent` is ever called — a match synthesizes the
   `launch_app` invocation directly and skips straight to `run_plan`, **zero LLM calls** for "Open
   Finder"/"Launch Safari"/"Start Calculator." Confirmed safe: this only skips intent analysis and
   the planner LLM call, never feasibility — the synthesized invocation still flows through
   `LaunchAppCapability::resolve`'s fresh `platform::resolve_app_path`/already-frontmost check.
7. **Plan cache, `launch_app`-only (12.2H).** `SkillEngine` gained `plan_cache:
   Mutex<HashMap<String, Vec<CapabilityInvocation>>>` (128-entry cap, clear-on-overflow — no LRU
   crate needed for this small a vocabulary) plus `cached_plan`/`cache_plan_if_safe`. The safety
   boundary is the directly-testable pure function `is_cacheable_plan` (non-empty, every invocation
   targets `launch_app`) — deliberately narrower than the Fast Path, covering goals that don't match
   the bare text pattern but still normalize (via intent analysis) to a pure launch. Caching
   *invocations*, never resolved steps, is what makes this safe regardless of cache age:
   `LaunchAppCapability::resolve` always re-runs its feasibility/already-frontmost check fresh at
   resolve time no matter how old the cached plan is.
8. **Browser AX-readiness (12.2E).** `WorldModel` gained `read_ax_with_readiness_retry` — a bounded
   retry (`AX_READINESS_ATTEMPTS = 3`, `AX_READINESS_RETRY_DELAY = 150ms`, mirroring
   `launch_app.rs`'s own `VERIFY_ATTEMPTS`/`VERIFY_RETRY_DELAY` constant-pair convention exactly)
   around the AX read inside `fuse()`, returning as soon as a non-empty tree is read. **No new
   timeout** — a small, bounded addition folded into the existing `stable_wait_timeout` budget, fixing
   the confirmed root cause (pixel-stability and AX-population are different moments in time)
   directly rather than waiting longer on the side 12.1E already fixed. Benefits every `fuse()`
   consumer (`click_element`, `observe_ui`, `type_into_field`), not just the browser composite.
9. **Diagnostics v2 (12.2I).** Extends 12.1H's `tracing::info!` convention — no new mechanism.
   Confidence, categories, the ask-once decision, fast-path/cache hit-or-miss, and every
   `Unsupported`'s `code` alongside its `reason` are all now logged at the exact point they're
   decided.
10. **Tests + performance measurement.** 36 new Rust tests (1225 → 1261 passing, 0 failed, 1
    ignored, same known-flaky skip list as 12.1) covering every change above at the pure/
    deterministic level (the live-Ollama call path itself stays untested, matching the established
    convention). **A real, honest correction made mid-verification**: an early version of the
    cache-timing measurement test asserted a specific speedup multiplier and *failed* once under
    full-suite parallel test contention (confirmed via the actual failure output, not
    guessed) — the assertion's premise was wrong (`describe_for_planner`'s wall-clock cost is
    dominated by `serde_json` serialization that runs on every call regardless of cache state, not
    by the sort the cache actually saves). Fixed by measuring `sorted_descriptors` directly (the
    actual cached operation) with no hard threshold, only printed numbers — see the measurements
    below. Frontend: 43 passing, unchanged (see the disclosed deviation below).

**Performance — grounded in what's actually measurable here (Ollama unreachable in this sandbox, no
benchmark harness in this repo, confirmed by exploration before promising any specific methodology):**
- **Non-LLM overhead, measured directly** (`cargo test --lib -- measures_ --nocapture`, this
  session's real numbers, 100-capability registry): `sorted_descriptors` (the operation 12.2G
  caches) — cold call (collect + clone + sort) **500.875µs**; 1000 cached (`OnceLock` read) calls
  totaled **12.375µs** (**~12ns/call**, roughly a 40,000x per-call reduction). Category filtering
  (`describe_for_planner_filtered`) averaged **~38.8µs/call** over the same 100-capability set.
- **The real performance story is structural (LLM calls eliminated), not a measured millisecond
  comparison**, since no live model is reachable this session: the Fast Path (Change 6) removes 2
  LLM calls entirely for bare app-launch requests; the retry-policy fix (Change 1) removes up to 1
  wasted call per failed attempt in both intent and planning; the Plan Cache (Change 7) removes 1
  planner LLM call per repeat launch-shaped request. Each is a call eliminated, not merely sped up —
  the only latency claim honestly obtainable without a reachable model.

**Files modified:** `src-tauri/src/ollama/mod.rs`, `src-tauri/src/skills/result.rs`,
`src-tauri/src/skills/intent.rs`, `src-tauri/src/skills/planner.rs`,
`src-tauri/src/skills/capability.rs`, `src-tauri/src/skills/capabilities.rs`,
`src-tauri/src/skills/engine.rs`, `src-tauri/src/world/engine.rs`,
`src-tauri/src/commands/skills.rs`, `src/lib/ipc.ts`, `src/state/skillStore.ts`,
`src/views/SkillsView.tsx`.

**Verified this session:** `cargo test --lib` (standard known-flaky skip list, unchanged from
12.1/§6): **1261 passing**, 0 failed, 1 ignored — up from 1225 at the end of 12.1 (36 new tests, all
independently reconfirmed). `cargo build --lib` clean — 53 warnings, identical count and files to
12.1's own confirmed-pre-existing baseline (`platform/macos.rs` cocoa-deprecation noise, `overlay/*`,
`openai_realtime/*` — none in any file this session touched). Frontend: `npx tsc --noEmit` clean,
`npm test` **43 passing** (unchanged), `npm run build` clean (598ms, no new warnings).

**A deliberate, disclosed deviation from the plan, same class as 12.1's own:** the plan mentioned
`skillStore.test.ts` gaining coverage for the new `unsupportedCode` field. On implementation,
confirmed (again) that no test in this repo exercises `plan()`'s full async/IPC-driven branches at
all — not even the sibling `unsupportedReason` field this mirrors exactly, set in the same branch.
Inventing new `invoke`-mocking infrastructure for one parallel field alongside an already-untested
one would be new machinery for a change with no independent logic of its own. Verified instead via
`tsc --noEmit` (the type flows correctly end-to-end) and direct code reading.

**Not verified this session, and cannot be by the agent — the real-device pass, same class of gap
every prior phase has carried:** Ollama is unreachable in this sandboxed environment (confirmed
again). The manual checklist below needs a human with a live `phi3:mini` and a real macOS GUI
session:
- `Open Finder` / `Open Calculator` — should feel near-instant (Fast Path, zero LLM calls; confirm
  this is actually perceptible, not just structurally true).
- `Clean Downloads` — must ask a clarifying question (or, if the model still can't after one round,
  refuse with `ambiguous_intent`), never build a workflow, never launch an unrelated app.
- `Create Folder LunaTest` / `Delete Folder` — immediate `Unsupported` (`code: no_capability`), no
  retry delay perceptible.
- `Search Google for Rust ownership` — browser address bar resolves reliably; specifically confirm
  the AX-readiness fix (Change 8) actually eliminates the "app no longer frontmost"/stability
  failures a fresh browser focus previously produced.
- Same prompt run 10× — identical plan, and now noticeably *faster and more consistent* latency,
  not just identical output (12.1 already proved output-determinism; this phase's new claim is
  latency).
- Answer a clarification whose follow-up is *still* ambiguous — confirm it terminates as
  `Unsupported` (`code: ambiguous_intent`) rather than asking a second time.
- A request phrased so it doesn't match the bare "open X" pattern but clearly means launching an app
  (e.g. "I need to check Safari") — confirm the Plan Cache actually produces a fast repeat on the
  *second* identical request (should visibly skip the planner LLM call on repeat, per the diagnostics
  logging).

**Known limitations, disclosed up front, not discovered later:**
1. Confidence/category self-reporting adds two more fields to a small model's (`phi3:mini`) JSON
   contract. Both are lenient and fail open by design (an unrecognized/absent value never blocks the
   rest of the response, missing categories fall back to the full vocabulary), so reliability is
   bounded, but real accuracy on novel phrasing can only be judged by the real-device pass above —
   same caveat class as everything in this pipeline since Phase 12 began.
2. No live end-to-end latency numbers are obtainable this session — the performance claim is
   structural (calls eliminated) plus directly-measured non-LLM overhead, not a measured wall-clock
   before/after. The real-device pass is where "feels near-instant" gets its first real check.
3. Real create/delete/rename file operations remain unimplemented by design (Phase 13, unchanged
   from 12.1).

**Next action for whoever resumes this:** the real-device pass above is the single highest-value
next step — nothing in this session (or 12.1's) has been exercised against a live Ollama call or a
real GUI session yet. This session's work remains uncommitted, same as every phase before it (§1
below, further down this file).

---

**Written:** 2026-07-17, prior session — **Phase 12.1 (Planner Stabilization & Capability
Reliability) is complete — strictly corrective, no new capabilities or features.** The user supplied
a detailed spec after real-device testing surfaced the planner substituting an unrelated application
for requests no capability actually covers: `Clean my Downloads` → opened System Settings,
`Delete LunaTest` → opened Safari, `Create folder LunaTest` → no valid plan at all. Root-caused via two
parallel Explore agents plus direct code reading, then fixed under an approved plan
(`/Users/athar/.claude/plans/i-actually-recommend-calling-immutable-lighthouse.md`). Read this section
before touching `skills::planner`, `skills::intent`, `skills::capability::describe_for_planner`,
`skills::composite::search_in_browser`, or `ollama::generate`.

**Root cause, confirmed by direct code reading, not assumed:** intent classification and capability
selection have always been 100% delegated to the local Ollama model (`phi3:mini`) — there is no
Rust-side scoring/ranking anywhere in this codebase to tune. Three concrete defects in that
model-driven path explain every reported regression:
1. **No sampling controls.** `ollama::generate` (`ollama/mod.rs`) sent only `{model, prompt,
   stream:false}` — no `options` block at all — so Ollama ran at its own default temperature
   (~0.8). Identical requests could yield different plans run-to-run.
2. **Randomized capability ordering.** `CapabilityRegistry::describe_for_planner`
   (`skills/capability.rs`) iterated a `HashMap`, whose order is randomized per process launch — the
   same request was shown the capability vocabulary in a different order on every app restart, which
   alone changes a small model's output.
3. **No honest "I can't do that" channel.** There is no `create_folder`/`delete` capability at all.
   When the model couldn't find a real match it either hallucinated a capability name (rejected by
   `validate_plan`, hard-failing after one retry with an opaque "could not produce a valid plan" —
   the Create-Folder bug) or landed on a real-but-wrong one like `launch_app`→Safari/System Settings,
   which passed validation and executed (the Delete/Clean-Downloads bugs).

A fourth, independent defect explained a separate browser-reliability complaint: `search_in_browser`'s
first `click_element` step (`skills/composite/search_in_browser.rs`) had `wait_for_settle_before:
false`, so it tried to resolve the address/search bar before a freshly-focused browser window had
stabilized, producing "app no longer frontmost"/"screen never stabilized" failures.

**Fix — five changes, all landed in one pass, confirmed against the user's own two explicit scope
decisions (asked via `AskUserQuestion` before writing the plan): no new capabilities (Create/Delete/
Rename get a graceful refusal, not a real implementation — deferred to Phase 13), and deterministic
sampling applied globally to every `generate()` caller, not just the planner/intent path:**

1. **Determinism.** `ollama::generate` (`ollama/mod.rs`) now sends `options: {temperature: 0, seed:
   DETERMINISTIC_SEED, top_p: 1.0}` on every call — planner, intent, goal_verification,
   `workmode::{classify,plan}`, and map-reduce summarization all inherit this via the one shared
   function. Body construction was extracted into a pure `build_generate_body(model, prompt)` so it's
   unit-testable without a network call. `CapabilityRegistry::describe_for_planner`
   (`skills/capability.rs`) now `sort_by_key(|d| d.name)`s its descriptors before emitting them, so the
   vocabulary shown to the model is stable across process restarts, not just within one run.
2. **Graceful refusal — the core structural fix (`skills/planner.rs`).** New `pub enum PlanOutcome {
   Steps(Vec<CapabilityInvocation>), Unsupported { reason: String } }`; `plan()`'s return type changed
   from `Result<Vec<CapabilityInvocation>, SkillError>` to `Result<PlanOutcome, SkillError>`. `LlmPlan`
   gained `#[serde(default)] unsupported: bool` / `#[serde(default)] reason: Option<String>`.
   `build_prompt` now explicitly instructs the model: if none of the listed capabilities can
   accomplish the request, reply `{"unsupported": true, "reason": "..."}` instead of substituting an
   unrelated capability (e.g. opening an application for a request about files it can't act on).
   `validate_plan`'s signature changed to `Result<PlanOutcome, String>` (the `String` is a rejection
   reason, used both for the retry loop and for the new diagnostics logging) — it accepts a
   well-formed `unsupported` declaration immediately as a legitimate outcome (never retried past, same
   as a valid steps plan), and rejects an `unsupported: true` with a missing/empty reason as malformed,
   same discipline as every other invalid shape. This is a planner **control-flow outcome**, not a new
   capability — Rule 2 of the user's spec ("do NOT invent new planner capabilities") holds.
   - `commands/skills.rs::skill_plan`: new `SkillPlanOutcome::Unsupported { reason }` variant, mirrors
     the existing `NeedsClarification` branch exactly — no run is ever journaled on this branch either.
   - `skills/engine.rs::replan` (the other `planner::plan` call site, 11H's Adaptive Replanning): an
     `Unsupported` outcome during a replan now fails cleanly with a descriptive `ExecutionFailed`
     rather than being a type error to route around.
   - Frontend, mirroring the existing `clarificationQuestion`/`ClarificationPanel` pattern exactly:
     `src/lib/ipc.ts`'s `SkillPlanOutcome` union gained `{kind: "unsupported"; reason: string}`;
     `skillStore.ts` gained an `unsupportedReason` field (reset alongside `clarificationQuestion`
     everywhere that field is reset); `SkillsView.tsx` gained an `UnsupportedPanel` (styled like
     `ClarificationPanel` but with no input — there's nothing to answer, just a plain refusal message).
3. **Browser reliability (`skills/composite/search_in_browser.rs`).** First step's
   `wait_for_settle_before` flipped `false` → `true` — root-cause fix using the flag's own documented
   purpose, no timeout inflation, no change to the existing `assert_current`→`RetryOnce` recovery path
   that already covers mid-step focus loss.
4. **Diagnostics (`skills/planner.rs`, `skills/intent.rs`, `commands/skills.rs`).** `tracing::info!`
   added at every intent/planner decision point: per-attempt parse/validate outcome, the specific
   rejection reason now surfaced by `validate_plan` (unknown capability / schema failure / empty /
   malformed-unsupported), the chosen capability names on success, the `unsupported` reason when
   declared, whether the `bare_launch_app_name` fallback fired, and the intent decision (clear /
   needs-clarification / degraded-after-retries). `skill_plan` logs the resulting outcome kind
   alongside its existing `intent_ms`/`plan_ms` timing.
5. **Regression tests, 13 new, all passing** (following the established convention that the live-Ollama
   call path itself is never unit-tested — only its pure/deterministic constituents are): 4 for
   `build_generate_body` (temperature, seed, call-to-call identity, model/prompt/stream still carried),
   1 for `describe_for_planner`'s name-sorted output regardless of registration order, 2 for
   `search_in_browser`'s settle-wait flag, 6 for the `unsupported` branch (`validate_plan` accepts a
   well-formed declaration / rejects missing or empty reason / still validates a normal plan when
   `unsupported` is absent-and-false, `extract_json` parses the new shape, `build_prompt` contains the
   anti-substitution instruction). The pre-existing `validate_plan_*` tests were updated in place for
   the `Result<PlanOutcome, String>` signature change (`.is_none()`→`.is_err()`, `.is_some()`→`.is_ok()`,
   destructuring `PlanOutcome::Steps`) — no coverage lost, same assertions, new return shape.

**Files touched:** `src-tauri/src/ollama/mod.rs`, `src-tauri/src/skills/capability.rs`,
`src-tauri/src/skills/planner.rs`, `src-tauri/src/skills/intent.rs`, `src-tauri/src/skills/engine.rs`,
`src-tauri/src/skills/composite/search_in_browser.rs`, `src-tauri/src/commands/skills.rs`,
`src/lib/ipc.ts`, `src/state/skillStore.ts`, `src/views/SkillsView.tsx`.

**Verified this session:** `cargo test --lib` (with the standard known-flaky skip list — `race2`/
`race4`/both `real_*_verification` tests, unchanged from §6 below): **1225 passing**, 0 failed, 1
ignored — up from the prior session's 1219 baseline (net +6 after accounting for the pre-existing
`validate_plan_*` tests being edited in place rather than added fresh; all 13 new tests independently
re-run by name and confirmed passing). `cargo build --lib` clean — 53 warnings, all confirmed
pre-existing and in files this session never touched (`platform/macos.rs` cocoa-deprecation noise,
`overlay/*` unused-variant/unnecessary-unsafe warnings, `openai_realtime/*` unused-mut — the same
families noted clean in every prior session). Frontend: `npx tsc --noEmit` clean, `npm test` **43
passing** (unchanged — no new frontend unit test was added; see next paragraph for why), `npm run
build` clean (554ms, no new warnings).

**A deliberate, disclosed deviation from the approved plan:** the plan promised a `skillStore.test.ts`
test for the new `unsupported` outcome branch. On implementation, direct inspection showed **no
existing test ever exercises the `plan()` store action's async/IPC-driven branches at all** — not even
the `needs_clarification` branch this new code mirrors line-for-line; `skillStore.test.ts` only tests
pure extracted helpers (`reduceSkillStepEvent`, `reduceSkillProgressEvent`, `buildClarifiedRequest`),
with no `skillPlan`/`invoke` mocking scaffolding anywhere in the repo. Inventing new mocking
infrastructure to test one trivial 3-line branch (that mirrors an already-untested sibling branch
exactly) would have been new machinery for its own sake, contradicting the phase's own "don't invent
what isn't needed" spirit. Verified instead via `tsc --noEmit` (the discriminated union usage
typechecks) and direct code reading. Flagged here rather than silently dropped.

**Not verified this session, and cannot be by the agent — the real-device pass, same class of gap
every prior phase has carried:** Ollama is not reachable in this sandboxed environment (confirmed
again). Every scenario in the plan's manual checklist needs a human with a live `phi3:mini` and a real
macOS GUI session:
- App launch (Finder/Safari/Notes/Calculator) still single-step and fast.
- **The actual point of this phase**: Create Folder / Delete Folder / Rename Folder now produce a
  clean "Luna can't do that yet" message and **never** launch an unrelated app.
- Clean Downloads / Organize Desktop / Sort Documents still route to `organize_folder` or a
  clarifying question, never an unrelated app.
- Browser search (Google/GitHub/YouTube) resolves the address bar reliably post-settle.
- Determinism: the same request run 10× produces an identical plan every time.
- Recovery: interrupting/switching/closing the browser mid-search still recovers cleanly.

**Known limitations, disclosed in the plan and unchanged by implementation:**
1. With a small model, the refusal channel is best-effort — temperature 0 + sorted vocabulary + the
   anti-substitution prompt make wrong-app-substitution far less likely and, for the first time,
   perfectly reproducible run-to-run, but the model still ultimately makes the call. The structural
   guarantee this session adds is that a *correct* refusal now has a clean, honest home instead of
   nowhere to go; `phi3:mini`'s actual classification accuracy on novel phrasings can't be unit-proven
   and is exactly what the real-device pass above needs to validate.
2. Real create/delete/rename file operations remain unimplemented by design — Phase 13's job, not this
   one's.

**Next action for whoever resumes this:** the real-device pass above is the single highest-value next
step — nothing in this session has been exercised against a live Ollama call or a real GUI session.
This session's work remains uncommitted, same as every phase before it (§1 below).

---

**Written:** 2026-07-16, prior session — **App-launch reliability fix (post-Phase-12, not itself a
numbered phase milestone).** The user manually tested "Computer tasks" against real apps and found
Calculator opened (slowly, over-planned) but Finder and Safari both failed outright. Root-caused via
three parallel Explore agents plus direct code reading, then fixed under an approved plan
(`/Users/athar/.claude/plans/nifty-bubbling-donut.md`). Read this section before touching
`launch_app`/`focus_window`, `skills::capabilities::LaunchAppCapability`, or `skills::planner`.

**Root cause, confirmed by direct code reading, not assumed:** Luna launched apps by *filesystem path*,
and that path was invented by the small local Ollama planner — there was no name→path resolver
anywhere in the codebase. `launch_app`/`focus_window` took a literal `app_path: String` handed straight
to `tauri_plugin_opener::open_path`; the only guardrail was `Path::exists()` in
`capabilities::launch_app_decision`, which just turned a wrong guess into a hard `PreconditionFailed`.
Calculator worked because it genuinely lives at `/System/Applications/Calculator.app` — exactly the one
folder the model defaulted to guessing. Finder (`/System/Library/CoreServices/Finder.app`) and Safari
(on this machine, actually mounted under
`/System/Volumes/Preboot/Cryptexes/App/System/Applications/Safari.app`, not even the "expected"
`/Applications/Safari.app`) live anywhere else, so every guess for them was wrong. Secondary symptoms
were downstream of the same design: the planner over-plans (no shortest-plan instruction, no step cap)
and hard-fails with no fallback (`planner::plan`'s `ExecutionFailed` after one retry, unlike
`intent::analyze_intent`'s graceful degrade); `verify()` was slow because it called a full
`world.snapshot()` (up to 8s stable-wait + a real vision call) up to 3× just to check which app is
frontmost.

**Fix — full hardening, all four changes landed in one pass:**

1. **Name-based resolution (the core fix).** `platform::macos::resolve_app_path(name: &str) ->
   Option<String>` — a new NSWorkspace/LaunchServices call (`fullPathForApplication:`, reusing the
   existing `nsstring_to_string`/`autoreleasepool`/`msg_send!` FFI pattern already in that file) that
   finds an app's real path regardless of which folder it lives in. Also added
   `platform::macos::frontmost_app_name()` (a cheap NSWorkspace-only frontmost query, no AX/vision) for
   change 3. Both exported from `platform::mod` with `windows.rs` stubs returning `None` (matches this
   module's existing per-platform stub convention). `launch_app`/`focus_window` now take `app_name`
   (e.g. `"Safari"`) instead of `app_path`, with `#[serde(alias = "app_path")]` kept for back-compat
   with any in-flight plan. `capabilities::launch_app_decision`'s feasibility check now calls the
   resolver instead of `Path::exists()` — its pure-core/injected-dependency shape (already resolved
   path + snapshot passed in, not fetched inside) was kept, just re-parameterized.
2. **Planner tightened** (`skills/planner.rs::build_prompt`): explicit "produce the SHORTEST plan...
   exactly ONE `launch_app` step and nothing else" instruction, directly countering the world-digest
   injection's nudge toward `observe_ui`/`click_element`. Also added a narrow, regex-free graceful
   fallback (`bare_launch_app_name`, mirroring `intent::analyze_intent`'s own never-hard-fail
   discipline): if both model attempts fail validation *and* the raw request is literally
   "open/launch/start &lt;app&gt;", `plan()` now returns a single `launch_app` invocation instead of
   surfacing `"planner could not produce a valid plan after retrying once"`. Everything else still
   hard-fails exactly as before — this is deliberately narrow, not a general NLU pass.
3. **Fast verify.** `launch_app`/`focus_window`'s `verify()` now poll `platform::frontmost_app_name()`
   instead of a full `ctx.world.snapshot()` — same 3-attempt/400ms-retry loop, but no vision call or
   8s stable-wait on the launch hot path, since a plain "did the app come to front" check never needed
   on-screen understanding.
4. **Per-stage timing.** `tracing::info!` timing added around `intent`/`plan` (`commands/skills.rs`),
   capability `resolve` and `goal_verification` (`skills/engine.rs`), and launch/verify themselves
   (`launch_app.rs`/`focus_window.rs`) — previously the only timing anywhere was one run-total log in
   `orchestrator.rs`; latency was unmeasurable per-stage before this.

**Files touched:** `src-tauri/src/platform/{macos,mod,windows}.rs`,
`src-tauri/src/skills/primitive/{launch_app,focus_window}.rs`, `src-tauri/src/skills/capabilities.rs`,
`src-tauri/src/skills/planner.rs`, `src-tauri/src/skills/engine.rs`, `src-tauri/src/commands/skills.rs`.
**Not touched, deliberately:** the pre-existing uncommitted "verification-fixes" pass already in the
working tree when this session started (`skills/result.rs`'s adjacently-tagged `SkillError` serde fix,
`launch_app`/`focus_window`'s `permission_scope` fix, `src/lib/skillErrors.ts` + its test, `src/lib/
ipc.ts`/`src/views/SkillsView.tsx` frontend error-presentation changes) — unrelated, coherent, already
correct; confirmed its tests still pass after this session's changes.

**Verified this session:** `cargo test --lib`: **1219 passing** (up from the Phase-12-end baseline
below), 0 failures, 1 ignored (pre-existing, unrelated) — includes a native-verification test
(`platform::macos::tests::native_verification_resolve_app_path_finds_apps_in_different_locations`,
unconditional, no AX-trust gate needed since `resolve_app_path` is a plain NSWorkspace/LaunchServices
query) that ran for real on this machine and printed the actual resolved paths for Finder/Safari/
Calculator/System Settings, confirming all four resolve to genuinely different, correct, existing
locations — proof the fix works, not just that it compiles. `cargo build --lib` clean (only
pre-existing, unrelated warnings — confirmed by inspecting each one touching a changed file, all are
the file's existing `cocoa`-deprecation/`cargo-clippy`-cfg noise, none new). Frontend: `npm test`
(full suite) **43 passing across 6 files**, including the pre-existing `skillErrors` suite untouched
by this session's changes.

**Not verified this session, and cannot be by the agent:** a real end-to-end run through the actual
Tauri GUI issuing "Open Finder"/"Open Safari" and confirming a single-step plan, a fast launch, and
correct verification — same class of human-only gap every prior phase has carried (Ollama isn't
reachable in this sandboxed environment; confirmed again this session).

**Next action for whoever resumes this:** functionally complete as scoped. If picking this up again:
1. The real-device pass above is the highest-value next step — nothing in this fix has been exercised
   against a live Ollama planner call yet, only unit tests and the native LaunchServices verification.
2. Consider whether `bare_launch_app_name`'s three-verb heuristic (`open`/`launch`/`start`) is worth
   widening later if real usage shows other common phrasings ("switch to Safari", "bring up Finder")
   hitting the hard-fail path instead of the fallback — deliberately left narrow this session rather
   than guessed at without real usage data.
3. This session's work remains uncommitted, same as every phase before it (§1 below).

---

**Written:** 2026-07-16, earlier session — **Phase 12 (Intelligent Planning & Decision Engine) is complete —
all nine milestones (12A–12I) landed**, at the user's explicit direction to proceed through the whole
phase in one session rather than the usual per-milestone go-ahead. Six of nine milestones (12B/12C/12D/
12E/12F/12H) landed in scope *reduced or corrected* from their own original design-doc plans, discovered
by verifying each against the real code before building — see `docs/intelligent-planner.md`'s own §5/§7/
§6/§8/§9/§11 correction notes. One milestone (12G) turned out genuinely blocked, not narrowable — no code
changed for it. One (12I) was an audit that found no gap to fill. Phase 11.5 (World Model, 11.5A–11.5J)
and Phase 11 (11A–11I) are complete background context, unchanged since their own last updates.
**Purpose:** Let the next context window resume with zero re-derivation. Read this before touching
`src-tauri/src/skills/`, `src-tauri/src/world/`, `src-tauri/src/live_share/`, or anything reachable from the
"Computer tasks" view.

---

## -2. Phase 12 status (read this first — supersedes nothing below, adds to it)

**What Phase 12 is:** Phases 10/11/11.5 built Luna's execution *body* — a Skill Engine that runs actions
reliably and a World Model that perceives the screen accurately. Phase 12 builds the *brain*:
`skills/planner.rs` today does the entire "figure out what to do" job in one Ollama call with no intent
disambiguation, no goal-already-satisfied check, no feasibility check, and almost no plan-time risk/
optimization reasoning. Phase 12 breaks planning into a proper multi-stage pipeline (Intent → World →
Constraints → Decomposition → Capability Matching → Optimization → Risk → Execution Plan). Full design:
**`docs/intelligent-planner.md`** (mirrors the other three governing docs' structure/rigor). Its §14 has
the milestone-to-section map; §1 has a table of what already existed per pipeline stage before this phase,
verified by direct code reading rather than assumed.

**A real, load-bearing finding from that research, worth knowing before touching `docs/skill-engine.md`:**
`docs/skill-engine.md:414`/`:423` both claim the planner validates each step's `params` against its
capability's `params_schema`. Verified directly against `skills/planner.rs::validate_plan` (:123-133):
**it does not** — only the capability *name* is checked; `params` pass through completely unvalidated.
This is a real, pre-existing gap, not introduced this session — logged in `docs/intelligent-planner.md`
§1 as a correction, and explicitly scoped to 12D (not fixed by 12A). `docs/skill-engine.md` itself still
has the stale claim; leave it until 12D actually closes the gap (fixing the doc first without the fix
landing would just trade one inaccuracy for another).

**12A — Intent Understanding — complete.** A new pre-planning stage, `skills::intent::analyze_intent`,
runs before `planner::plan` and decides: is the request clear enough to plan directly (optionally
restating it as a normalized goal sentence), or ambiguous enough to need a clarifying question first.
Purely additive — matches `docs/world-model.md`'s own established discipline for early-phase additive
work (11.5B/11.5F): on any failure (Ollama unreachable, malformed output twice), degrades to
`IntentAnalysis::Clear { goal: request.to_string() }` — today's exact pre-12A behavior — rather than
`planner::plan`'s hard-fail-after-retry. Deliberately does **not** take a `WorldModel` input this
milestone (text + capabilities only); world-state-aware intent analysis is 12B's job, kept as a clean
boundary.

- **`src-tauri/src/ollama/mod.rs`**: new `pub fn extract_json_object<T: DeserializeOwned>(text: &str) ->
  Option<T>` — lifts the brace-depth-aware JSON extraction (guards against a small model hallucinating a
  second JSON blob after answering correctly) that `skills/planner.rs::extract_json` and
  `workmode/plan.rs::extract_json` previously duplicated byte-for-byte, differing only in the target
  deserialize type. Both refactored into thin private wrappers delegating to the shared helper — pure
  refactor, both files' own existing test suites kept compiling unchanged as the safety net (confirmed:
  all pre-existing tests still pass after the refactor, no behavior change).
- **`src-tauri/src/skills/intent.rs`** (new): `IntentAnalysis` enum (`Clear { goal }` /
  `NeedsClarification { question }`), `analyze_intent()` — same validate-then-retry-once shape as
  `planner::plan`, but no `Result`/error return (see "purely additive" above). 8 new unit tests
  (prompt-shape, `validate_intent`'s both branches × both failure modes) — no network calls, matching
  `planner.rs`'s own established convention that the live-Ollama call path itself isn't unit-tested, only
  its pure constituent functions are (a real network call to a possibly-running local Ollama instance
  would be non-deterministic, not a reliable test).
- **`src-tauri/src/commands/skills.rs::skill_plan`**: calls `intent::analyze_intent` first. A
  `NeedsClarification` outcome returns immediately with **no run ever journaled** — `state.0.run_plan(...)`
  is the only thing that creates a `skill_runs` row, and it's simply never reached on that branch, so this
  needed zero database/migration changes. A `Clear { goal }` outcome calls the existing
  `planner::plan(&goal, ...)` unchanged — but `run_plan` is still journaled with the **original raw
  `request`**, not the normalized `goal`, since that stored string is what 11H's `replan` reads verbatim
  to build its augmented failure prompt (`skills/engine.rs`'s `replan`); only the *planning* call itself
  benefits from the normalized goal. New `SkillPlanOutcome` enum (`Planned { run_id }` /
  `NeedsClarification { question }`) replaces `skill_plan`'s old `Result<i64, String>` return — confirmed
  single call site for this Tauri command before making the change, so this was a contained (if breaking)
  signature change, not a wide-blast-radius one.
- **Frontend** (`src/lib/ipc.ts`, `src/state/skillStore.ts`, `src/views/SkillsView.tsx`): new
  `SkillPlanOutcome` union type; `skillStore`'s `plan()` branches on `outcome.kind`, setting a new
  `clarificationQuestion` field instead of a `runId` on the ambiguous path; new `answerClarification(answer)`
  action built on a pure, separately-exported, unit-tested helper (`buildClarifiedRequest`, mirroring this
  store's existing `reduceSkillStepEvent`/`reduceSkillProgressEvent` pure-extraction convention) that
  composes a follow-up request and re-calls `plan()`. New `ClarificationPanel` component in `SkillsView.tsx`
  mirrors `ResumePanel`'s visual style but is rendered in the main view body (between the `{error}` block
  and `<LiveProgress/>`), not inside `LiveProgress` — confirmed during planning that `LiveProgress` early-
  returns when `runId == null`, and a `NeedsClarification` outcome never produces a `runId`, so `ResumePanel`'s
  own render site genuinely couldn't be reused.
- **Known minor rough edge, not fixed this pass:** `plan()`'s existing `computer_control` permission
  consent prompt (`skillStore.ts`) fires again on `answerClarification`'s re-call to `plan()`. Not blocking
  — flagged during planning as worth a quick look in a future pass, not chased down this session.

**Test count:** Rust `cargo test --lib` (four known-flaky skips, see §6 far below): **1166 passing** (was
1155 at the end of Phase 11.5), 0 failures — 4 new tests in `ollama::tests` (the shared JSON-extraction
helper) + 8 new tests in `skills::intent::tests`. `cargo check` clean, zero new warnings (confirmed by
direct diff of the warning list — all warnings present are pre-existing and unrelated, e.g.
`platform/macos.rs`'s cocoa-deprecation noise). Frontend: `npx tsc --noEmit` clean, `npm run build` clean,
`npx vitest run`: **34 passing** (was 33) — 1 new test for `buildClarifiedRequest`.

**Not verified this session, and cannot be by the agent:** an actual live end-to-end run (real Ollama
instance + the real Tauri GUI, submitting an ambiguous request like "clean my Downloads" through the
Computer Tasks view and confirming the clarification panel renders correctly, then answering it and
confirming planning proceeds). Confirmed directly: Ollama is not running in this sandboxed environment
(`curl http://localhost:11434/api/version` refused the connection) — this is the same class of "needs a
human with a real macOS GUI session" gap Phase 11's own 11J and Phase 11.5's own real-device-pass notes
already established, not a new limitation. Everything short of that (unit tests, typecheck, production
build) is verified clean.

**12B — World Analyzer — complete, reduced scope by a correction found during implementation (logged in
full in `docs/intelligent-planner.md` §5, summarized here).** The design doc's original plan was to feed
`WorldSnapshot` into both Intent Analysis *and* Constraint Analysis, as a genuinely *structured* (non-text)
input. Verified directly: **Constraint Analysis doesn't exist yet** (that's 12C) — there was exactly one
real consumer to wire this pass, Intent Analysis, and it's LLM-prompted the same way `planner::plan` is, so
the same *textual* digest format serves it identically well. Building a structured-query surface with
nothing to call it would have been speculative, so 12B didn't:

- `WorldSnapshot::digest()` (`world/snapshot.rs`) — the digest-formatting logic itself, moved verbatim
  from the now-deleted `skills::planner::world_digest`, since a second consumer needing the identical
  formatting made a method on the type it describes the right home (`skills` depends on `world`, never the
  reverse, per `skills/mod.rs`'s own stated dependency direction — putting it on `WorldSnapshot` avoids a
  lateral `skills::intent` → `skills::planner` coupling between sibling modules). `skills::planner::plan`
  now calls `WorldSnapshot::digest` instead of its own deleted private copy — pure refactor, its own
  `build_prompt` tests unaffected; the 3 `world_digest_*` tests were ported to `world::snapshot::tests`
  rather than duplicated (net zero test-count change on that side, confirmed by re-running the full suite
  before and after: unchanged pass count).
- `skills::intent::analyze_intent` gained a `world: &WorldModel` parameter and the exact same best-effort
  discipline `planner::plan` already uses (11.5F): one `world.snapshot()` attempt, degrading to no world
  context on failure, the resulting digest reused across both attempts of the retry loop rather than
  re-snapshotting per attempt. `commands/skills.rs::skill_plan` passes `state.0.world()` through. 2 new
  tests (`build_prompt_injects_the_world_digest_when_present`/`..._omits_..._when_no_digest_is_available`,
  mirroring `planner.rs`'s own pair exactly).
- **The genuinely structured-query half of 12B's original vision is deferred**, not abandoned — most
  likely lands as part of 12C once Constraint Analysis exists as a real caller for it (e.g. "is there a
  window whose title matches X currently frontmost" as a direct AX-tree query rather than a paragraph the
  LLM has to notice).

**Test count:** **1168 passing** (was 1166), 0 failures, `cargo check` clean, zero new warnings (confirmed
by direct diff — nothing changed in the warning list beyond what 12A already introduced/left alone).
Frontend untouched this pass (no `src/` changes needed — `analyze_intent`'s new parameter is entirely a
backend concern); `npx tsc --noEmit`/`npx vitest run` both re-confirmed clean anyway (34 passing, unchanged).

**12C — Constraint Analyzer — complete, reduced scope.** The plan proposed "an optional, capability-level
`already_satisfied` hook mirroring `Skill::recovery()`." Verified: no new trait method was actually
needed — `Capability::resolve` already returns `Result<Vec<SkillStep>, SkillError>`, and an empty `Vec`
already means "nothing to do," `Err(PreconditionFailed)` already means "can't be done." Built
`LaunchAppCapability` (`skills/capabilities.rs`) — a bespoke capability replacing `launch_app`'s generic
`IdentityCapability` registration, demonstrating both checks through the *existing* contract: rejects if no
app exists at the given path (feasibility), resolves to zero steps if the target's already frontmost
(already-satisfied, reusing the exact comparison `launch_app::verify` already used for its own success
condition — extracted to a shared `launch_app::is_frontmost`). The decision logic
(`capabilities::launch_app_decision`) is a pure function over `Option<&WorldSnapshot>`, directly
unit-tested with a plain fixture, no fake `WorldModel` needed. **Goal Decomposer deferred** — still only
one real multi-step decomposer (`OrganizeFolderCapability`); generalizing its pattern with no second
consumer would be speculative.

**12D — Capability Matcher — complete, `params_schema` enforcement only.** Built
`skills::capability::validate_against_schema` — a deliberately minimal, non-general JSON Schema validator
(verified by inspecting every `params_schema` in the codebase: only `type`/`properties.*.type`/
`properties.*.enum`/`required` are ever used, so that's all this validates) — wired into
`planner::validate_plan`, which previously only checked a step's capability *name*. This closes the real
gap `docs/skill-engine.md:414`/`:423` claimed was already closed but wasn't (that doc now carries a
historical note). **Selection-quality ranking deferred** — no scenario yet produces multiple candidate
capabilities to rank between (needs Goal Decomposer, itself deferred in 12C).

**12E — Plan Optimizer — complete, narrower than planned.** The plan proposed a *new* pass over the
resolved `SkillStep` sequence re-checking "already satisfied." Verified: this is **already what happens**
— `plan_capabilities` already accumulates every capability's resolved steps by extending one `Vec`, so a
capability resolving to zero steps (12C's `LaunchAppCapability`, or `OrganizeFolderCapability`'s
pre-existing mkdir-skip) already produces the shorter plan this section wanted; no second pass needed.
What was actually missing: nothing caught *redundant* steps within one plan. Built `dedup_adjacent_steps`
(`skills/engine.rs`) — drops exact-duplicate *consecutive* resolved steps before journaling. Reordering
remains undesigned (no concrete case motivating it).

**12F — Risk Evaluator — complete, narrowed by deliberate choice.** Two things the plan wanted were not
built: (1) a predictive "what could go wrong" pass — verified `FailureDetector`'s own checks are all about
*live* conditions with no deterministic way to predict them ahead of time without real historical
failure-rate data Luna doesn't collect; (2) making `RunMode::Auto` pause on `Destructive` steps despite the
user having explicitly chosen a mode whose entire contract is "don't ask" — a safety-relevant product
decision, not the agent's to make unilaterally under a broad "proceed through remaining milestones"
instruction. What *was* built, and is real: **Preview mode's plan wasn't even shown to the user before
approval** — `skillStore.ts`'s `plan()` never fetched the journaled steps in Preview mode. Fixed:
`StepResult` gained `risk: Option<String>` (populated by `Journal::get_run`, which read every other
`skill_steps` column but never this one); `plan()` now fetches `skillGetRun` in both modes; `SkillsView.tsx`
shows a risk badge per step before approval. Fixed a real regression this surfaced while implementing it:
the frontend's `awaitingApproval`/row-source logic used to key off `run === null`, which broke once `run`
became populated pre-approval — corrected to key off `run?.status === "planned"`, and `approve()` now
clears `run` back to `null` right as execution starts so live step events aren't masked by the stale
pre-approval snapshot.

**12G — Adaptive Replanning, made predictive — genuinely blocked, nothing built.** Its entire premise
("feed §9's predicted-failure findings back into planning") depends on 12F's prediction mechanism, which
was deliberately not built (no real signal to predict from). Unlike every other milestone this phase, this
one could not be narrowed to something real — building a smaller version would mean inventing exactly the
speculative machinery 12F declined to invent, one milestone later. No files changed. Revisit only if a real
failure-likelihood signal ever exists (e.g. tracked per-skill failure rates).

**12H — Goal Completion Verification — complete, small correction.** The plan proposed re-asking "12A's
own normalized goal statement" — verified that's never persisted past the single `skill_plan` call that
produces it (12A's own correction: `run_plan` journals the *raw* request, not the normalized goal, so 11H's
`replan` reads the user's literal words). Used the already-stored raw `request` instead (read via the
`replan`-established `Journal::run_request`) — works just as well for an advisory check. Built
`skills::goal_verification::verify_goal_completion`: one `world.snapshot()` (not retried — a failure means
nothing to honestly verify against, so the whole check returns `None`), then a validate-then-retry-once
model call asking whether the request looks accomplished given what's now on screen. Purely advisory —
never blocks, never changes a run's status. Wired into `SkillEngine::run()` (not the pure `RunOrchestrator`
core, kept free of network calls per 11B's own design) — computed once, only after a run reaches `"done"`.
`RunSummary` gained `goal_verification: Option<GoalVerification>`, surfaced as a small banner in
`SkillsView.tsx` next to the step list.

**12I — Planner Intelligence Validation — audited, nothing new built.** Its "broader integration-style test
suite" isn't buildable here — same hard constraint every prior phase hit (`SkillContext`/`SkillEngine`
can't be cheaply constructed in a unit test, no fake `AppHandle` for the concrete Tauri runtime type).
Audited instead: checked every scenario this document names against the actual test suite. Result: **no
gap found** — ambiguous-request clarification, already-satisfied, infeasible, malformed-params rejection,
redundant-step dedup, risk-before-approval, and goal-achieved/not-achieved are all already covered by a
test from the milestone that introduced them (full table in `docs/intelligent-planner.md` §13). The
real-device pass remains open and human-only, unchanged since Phase 10's own 10I/11J precedent.

**Test count, end of Phase 12:** Rust `cargo test --lib` (four known-flaky skips, §6): **1194 passing**
(was 1166 at the end of 12B), 0 failures, `cargo check` clean, zero new warnings anywhere touched. Frontend:
`npx tsc --noEmit` clean, `npx vitest run` **34 passing** (unchanged since 12A — the 12F/12H frontend
changes had no new test surface beyond what `buildClarifiedRequest` already covered), `npm run build`
clean.

**Not verified this session, and cannot be by the agent:** a real end-to-end run through the actual Tauri
GUI with a live Ollama instance — confirmed again (as it was after 12A) that Ollama isn't reachable in this
sandboxed environment. This is the same open, human-only gap Phase 10/11/11.5 have each carried forward
(10I/11J, 11.5's own real-device notes) — not new to Phase 12.

**Next action for whoever resumes this:** Phase 12 is functionally complete as scoped, with two open items,
neither blocking, both requiring a human:
1. **The real-device pass** noted above and by every prior phase — the single most valuable thing a human
   session could do next, since nothing in 12A–12H has been exercised against a real Ollama call or a real
   GUI session yet.
2. **12G's revisit condition** (`docs/intelligent-planner.md` §10) — only relevant if/when a real
   failure-likelihood signal exists; not something to chase speculatively.
Otherwise, this is a natural point for the user to review the six correction notes in
`docs/intelligent-planner.md` (§5/§7/§6/§8/§9/§11) and confirm each narrowed scope was the right call, and
to consider the still-fully-uncommitted state of this repo (§1 above — every phase's work, including all
of Phase 12, remains one giant uncommitted working tree). `cargo check`/`cargo test --lib` must stay clean
(≥1194 passing, four known-flaky tests skipped per §6) throughout any future work.

---

## -1. Phase 11.5 status (read this first — supersedes nothing below, adds to it)

**What Phase 11.5 is:** giving the skill engine one real, fused, currency-tracked perception layer — a
**World Model** — replacing the fake-vision `skills::ObservationService` and consumed not just at execution
time but by planning, failure detection, verification, and recovery. Full design:
**`docs/world-model.md`** (mirrors `docs/skill-runtime-reliability.md`'s structure/rigor). Its §14 has the
milestone-to-section map. The approved implementation plan is at
`/Users/athar/.claude/plans/cosmic-sniffing-heron.md`.

**The core problem this phase solves** (verified by direct code reading, not assumed): the same
"wait for a stable screen → get vision evidence → read AX → rank via `TargetResolver` → bind to a currency
identity" pipeline exists **three separate times** in this codebase — `skills::ObservationService`
(AX-only, fake vision, the skill engine's only perception API today), `live_share::LiveShareOrchestrator::
observe` (the one *complete, correct* implementation — real vision, real currency tracking — but coupled to
`guidance::GuidanceRegistry`'s one-session-at-a-time model and not reachable from any production UI action),
and `live_share::voice_session::controller::resolve_and_present_target` (AX-only, fake vision, the one path
actually driving production voice guidance today). Full writeup in `docs/world-model.md` §1.

**Explicitly out of scope, per the user's own decision** (do not touch, do not "helpfully" converge):
`live_share::voice_session::controller::resolve_and_present_target` and its turn-epoch/overlay machinery;
`live_share::LiveShareOrchestrator`/`AppLiveShareRuntime::VisualGuidanceCapability`/the orphaned Phase 9
automatic-guidance chain (`observation_loop`, `reasoning_planner`, `guidance_decision_engine`,
`guidance_executor`); `guidance::GuidanceRegistry`. See `docs/world-model.md` §1.1/§13 for the full list and
why.

### What's done so far this session

**11.5A (design doc) — complete.** `docs/world-model.md` written and approved (before any code landed —
same discipline Phase 11 followed).

**11.5B + 11.5C + 11.5D — complete, implemented together as one deliverable** (the design doc itself calls
this out in its own §4/§5: "these are one deliverable... split into two milestones because they are two
distinct concerns, not because they are two separate modules" — 11.5C's `WorldSnapshot` type is a hard
prerequisite either way, so building a hollow 11.5B skeleton without it would have been throwaway work).
New module tree `src-tauri/src/world/{mod,snapshot,engine}.rs`, declared in `lib.rs` (`mod world;`) but
**not yet wired into `SkillContext`/`.setup()`** — that migration is 11.5E's job, deliberately deferred so
this pass stays a clean, reviewable, self-contained unit (mirrors 11B's own "zero behavior change" discipline
from Phase 11).

- **`world/snapshot.rs`**: `ObservationCurrency` (moved verbatim from `live_share::orchestrator`, same
  `{capture_generation, stable_state_id}` shape and generation-first comparison discipline) and
  `WorldSnapshot` (the fused observation type — `snapshot_id`, `currency`, `frame_sequence` (logging-only,
  never identity), `captured_at`/`last_confirmed_at`, `ax_nodes`, `vision: Arc<VisionAnalysis>` (now real),
  `resolved: Option<ResolvedTarget>`), plus `is_fresh`/`is_current`/`changed_since` — the three staleness
  primitives `docs/world-model.md` §3.2 specifies, generalizing `click_element::currency_lost` and the voice
  controller's screen-identity re-check into one shared place.
- **`world/engine.rs`**: `WorldModelConfig` (mirrors `LiveShareOrchestratorConfig`'s validation shape, plus a
  `max_snapshot_age` field reserved-but-not-yet-enforced for 11.5J) and `WorldModel` — the session-less
  fusion engine. `fuse()` forks `LiveShareOrchestrator::run_observation`'s body almost line-for-line (stable
  wait → currency bind → vision → AX → `TargetResolver::resolve` → package, with drift checks at each
  boundary) with every `session_is_active` check deleted (there is no session).
- **`world/mod.rs`**: `WorldError` (the module's own error vocabulary) with a `From<WorldError> for
  SkillError` conversion, preserving `ObservationService`'s own stated rationale ("the one vocabulary every
  skill actually consumes").

**A real correction made *during* implementation, not assumed in the design doc** (worth knowing before
touching this code): `docs/world-model.md`'s original text assumed a standalone, already-constructed
`VisionPipeline` instance sits somewhere in `lib.rs` ready to hand to `WorldModel`. **This is false** —
verified directly: `AppLiveShareRuntime` only ever builds a `VisionPipeline` *lazily*, inside its private
`VisualGuidanceCapability::lazy_ollama` (`live_share/runtime.rs`'s `LazyCapability::resolve`), deferring the
Ollama vision-capable-model probe (`ollama::find_vision_capable_model`, one cheap `/api/tags` request) to
first use specifically so `.setup()`'s synchronous closure never blocks on a network call, and truthfully
returning "unavailable" rather than guessing a model name. Since `VisualGuidanceCapability`/
`LiveShareOrchestrator` are explicitly off-limits this phase, `WorldModel` needed its **own** lazy-resolution
mechanism mirroring this exact pattern rather than reusing it as a black box: a private `VisionSource` enum
(`Ready(Arc<VisionPipeline>)` for tests/pre-resolved wiring, or `Lazy { ollama_client, cached, resolution_lock
}` for production — same cache/lock/probe shape as `LazyCapability`), exposed via two constructors,
`WorldModel::new` (`Ready`) and `WorldModel::new_lazy_ollama` (`Lazy`). A `resolve_vision()` failure (no
model installed) is treated identically to a vision call failing or timing out mid-`fuse()` — both fall
back to AX-only resolution (see next paragraph) rather than being a separate error path.

**Another real correction found during implementation**: `target_resolver::TargetResolver::resolve` outright
**rejects** a `VisionAnalysis` whose `summary` AND `observations` are both empty
(`TargetResolverError::InvalidVisionAnalysis`) — so `fuse()`'s vision-failure fallback cannot substitute a
truly empty analysis when an `intent` is present. It falls back to the intent's own query text as the
summary instead — exactly the fallback `ObservationService::resolve` used *unconditionally* before this
phase, now a genuine degraded-mode path triggered only when real vision is actually unavailable/fails, not
the only mode. When `intent` is `None` (the plain `snapshot()`/`wait_for_settle()` case), `TargetResolver`
is never called at all, so an empty fallback analysis there is harmless.

**Test count:** Rust `cargo test --lib`: **1142 passing** (was 1116 at the end of Phase 11), 0 failures — 26
new tests in `world::{mod,snapshot,engine}::tests`, ported/adapted from `live_share::orchestrator`'s own
~700-line currency/drift test suite (config validation, snapshot-id allocation, the happy path with real
fake-vision, vision-failure/absence fallback, AX-failure-is-fatal-unlike-vision, stable-wait timeout, currency
drift mid-fuse, lazy-vision-resolution behavior). `cargo check` clean, zero warnings anywhere in `world/`.

**An unrelated environment issue hit and fixed this session, worth knowing about**: the build disk was at
100% capacity system-wide (123Mi free out of 228Gi) when `cargo test` first ran, causing a `rustc` SIGBUS
crash on an unrelated compile step (not a bug in this code). `src-tauri/target/` alone was 27GB;
`cargo clean` freed ~46GB (26GB free afterward) and unblocked the build. If a `rustc`/linker crash happens
again with no obvious code cause, check `df -h` before assuming a real compiler bug.

**11.5E — complete.** Public `WorldModel` API finalized (`snapshot`/`resolve`/`wait_for_settle`/
`is_current`/`current_source_generation`, all already built in 11.5B/D — 11.5E's own delta was the
migration + real `lib.rs` wiring, not new API surface) and every consumer migrated off
`ObservationService` in one pass:

- `skills/context.rs`: `observe: Arc<ObservationService>` → `world: Arc<WorldModel>`.
- `skills/engine.rs`: `SkillEngine`'s own `observe` field/constructor param → `world` (this wasn't called
  out explicitly in `docs/world-model.md` §6.1's migration list — a real omission found during
  implementation — `SkillEngine` holds its own `Arc<ObservationService>` distinct from `SkillContext`'s,
  used by `fresh_context` and both `plan_capabilities`/`replan`'s `capabilities.resolve(...)` calls).
- `skills/capability.rs` + `skills/capabilities.rs`: `Capability::resolve`'s `obs: &ObservationService` →
  `world: &WorldModel` (signature-only change, bodies already ignored the parameter).
- `skills/planner.rs`: test double signature updated.
- `skills/primitive/{observe_ui,focus_window,launch_app}.rs`: `ctx.observe.ui_snapshot()` →
  `ctx.world.snapshot()`.
- `skills/composite/mod.rs` + `skills/composite/type_into_field.rs`: `ctx.observe.*` → `ctx.world.*`;
  `type_into_field`'s `resolve()` caller now unwraps `snapshot.resolved` (`WorldModel::resolve` guarantees
  `Some` on success, since target-resolution failure already propagates as an `Err` inside `fuse()`).
- `skills/primitive/click_element.rs`: fully migrated, and **simplified beyond a 1:1 swap** — the old
  `BeforeAfterState`/`currency_lost` machinery (a hand-rolled second `wait_for_settle()` call plus a
  standalone comparison function) is deleted outright. `ctx.world.resolve(&intent)` already returns a
  currency-bound `WorldSnapshot`, so no separate "settle at resolve time" call is needed at all; the
  pre-click re-check is now one cheap, synchronous `ctx.world.is_current(&snapshot)` call instead of a
  second async settle-wait plus manual tuple comparison. `ObservationCurrency` (gained `Serialize`/
  `Deserialize` derives for this) is round-tripped through `SkillOutcome.data` as `before_currency` for
  `verify()` to compare against. The four `currency_lost` unit tests were deleted — that exact
  generation-first drift logic is already centrally tested in `world::snapshot::tests`
  (`is_current_false_when_live_state_has_drifted`, `changed_since_true_when_currency_differs`, etc.), so no
  coverage was lost, just de-duplicated.
- `skills/observation.rs` deleted; `skills/mod.rs` drops `pub mod observation;`/`pub use
  observation::ObservationService;`.
- **`lib.rs` — `WorldModel` finally wired into `.setup()` for real** (11.5B deliberately left this
  unwired). Constructed via `WorldModel::new_lazy_ollama(WorldModelConfig::default(), skill_ollama.clone(),
  live_share_runtime.screen_state_detector(), Arc::new(world::NativeWorldAxSource::new()),
  TargetResolver::new(Default::default()))` and passed into `SkillEngine::new` in place of the old
  `ObservationService`.

**A third real correction found during 11.5E implementation** (beyond the two already logged for
11.5B/D): `docs/world-model.md`'s original `WorldSnapshot` design (§3) had no window-identity field —
`observe_ui`/`focus_window`/`launch_app` all need `GuidableWindow.app_name`/`window_title` (via the old
`ObservationService::ui_snapshot`), but the reused `live_share::AxSnapshotProvider` trait deliberately
discards window identity (`NativeAxSnapshotProvider::read_snapshot` does `.map(|(_, nodes)| nodes)` — none
of `live_share`'s own consumers need it). Fix: a new, `world`-scoped `WorldAxSource` trait
(`fn read_snapshot(&self) -> Result<(GuidableWindow, Vec<UiNode>), String>`) with a `NativeWorldAxSource`
production impl calling `platform::read_focused_window_tree_of_frontmost_app` directly —
`live_share::AxSnapshotProvider` itself is untouched (this phase's "leave `live_share` alone" boundary
holds). `WorldSnapshot` gained a `window: GuidableWindow` field. All 26 `world::` tests were updated
accordingly (`FakeAxSnapshotProvider` now implements `WorldAxSource`, returning a fake window too) and all
still pass. `docs/world-model.md` §4/§5/§6 updated with correction notes; `docs/skill-engine.md` §4 got a
short retirement note (mirroring `live_share/mod.rs`'s own established "retired, superseded by X" pattern)
rather than being silently left stale.

**Test count:** Rust `cargo test --lib` (with the standard skip flags — see §6 below): **1138 passing**
(down from 1142 — the four now-redundant `currency_lost` tests were deleted, coverage preserved centrally;
no other regressions). `cargo check` clean, zero warnings in `world/`/`skills/`/`lib.rs`. Frontend untouched
this pass (no `src/` changes); `npx tsc --noEmit` still clean.

**11.5F — complete.** `planner::plan()` (`skills/planner.rs`) gains a `world: &WorldModel` parameter and a
new `world_digest(&WorldSnapshot) -> String` helper (frontmost window identity, up to 40 salient AX
element roles/text — elements with no title/value skipped, `snapshot.vision.summary`). `build_prompt` gains
a `world_digest: Option<&str>` parameter, injecting a "Here is what is currently visible on screen: ..."
clause only when a digest is available — a `world.snapshot()` failure degrades gracefully (no clause), never
a hard error. The snapshot is taken **once** per `plan()` call, reused across both attempts of the existing
retry loop (re-snapshotting per attempt would re-trigger a real vision call for no benefit). Both call sites
updated: `commands/skills.rs::skill_plan` (via a new `SkillEngine::world()` getter, mirroring the existing
`registry()`/`capabilities()` getters) and `skills/engine.rs::replan` (the Phase 11H replan path — a replan
is now also world-informed, not just the initial plan). 5 new pure unit tests, no network calls.
**Correction to `docs/world-model.md` §7's original text:** the replan path lives in
`skills/engine.rs::replan`, not `skills/runtime/orchestrator.rs` (the orchestrator only decides *whether* to
replan; `SkillEngine`, the composition root, does the actual re-planning call) — fixed in the doc.

**Test count:** **1143 passing** (was 1138), 0 failures, `cargo check` clean.

**11.5G — complete.** Failure detectors (`skills/runtime/failure.rs`) actually wired to live `WorldModel`
signals instead of being permanently inert, per `docs/world-model.md` §8 (which itself got two corrections
against its own original plan during implementation — both logged there, summarized here):

- **`app_present`.** Not sourced from a full `world.snapshot()` (that would fire a real vision inference
  call on every single step of every run, which the presence check never needed) — a new, cheap
  `WorldModel::ax_present() -> bool` (`world/engine.rs`) does an AX-only read, no stable-state wait, no
  vision. Gated on a new `SkillMetadata::requires_frontmost_app: bool` field so `AppPresenceDetector` can't
  false-positive on a skill like `launch_app` running as a plan's first step with nothing open yet
  (`AppPresenceDetector::detect` now checks `ctx.requires_frontmost_app && !ctx.app_present`);
  `LiveStepRunner` (`skills/runtime/step_runner.rs`) only pays the AX-read cost when the skill's own
  metadata says it's needed. Per-skill values, set by direct reasoning about each skill's actual
  dependency on an existing frontmost window: `true` for `observe_ui`, `click_element`,
  `type_into_field`, and the two composites whose first step is one of those (`click_and_type`,
  `search_in_browser`); `false` for everything else — `launch_app`, `focus_window`, `press_key`,
  `reveal_in_finder`, `move_files`, `type_text`, `move_and_reveal` (pure filesystem + Finder-reveal, no
  window dependency), and `open_app_and_click` (launches the app itself first — nothing needs to be open
  yet, even though its *second* step clicks).
- **`target_present`.** The original design assumed `LiveStepRunner` could reach into a specific skill's
  previously-resolved `WorldSnapshot`, but resolution happens inside each skill's own `execute()` and
  `LiveStepRunner` is generic across all of them. Fixed with a new first-class
  `SkillOutcome.resolved_target_currency: Option<ObservationCurrency>` field (not buried in skill-specific
  `data` JSON) that `click_element`/`type_into_field` populate with the currency they resolved against;
  `LiveStepRunner` computes `target_present` via a new `WorldModel::is_current_currency(currency) -> bool`
  (a currency-only variant of `is_current`, no `Arc<WorldSnapshot>` needed) whenever
  `resolved_target_currency` is `Some`, and leaves it `None` (harmless no-op) otherwise.
  `CompositeSkill::execute` (`skills/composite/mod.rs`) propagates the last sub-step's
  `resolved_target_currency` up to its own outcome, so `click_and_type`/`search_in_browser` get real
  `TargetDisappearedDetector` coverage too, not just `click_element` run standalone.

`DetectionCtx` kept its existing plain-bool shape (plus the new `requires_frontmost_app` field) rather than
being replaced with a snapshot reference, so it stays pure and synthesized-data-testable.

**Test count:** **1149 passing** (was 1143), 0 failures — `cargo check --lib` clean (only pre-existing,
unrelated warnings elsewhere in the crate — none in `world/`/`skills/`). Frontend untouched this pass (no
`src/` changes, matches §14's file list for 11.5G).

**11.5H — complete.** Verification via a shared snapshot-diff primitive, per `docs/world-model.md` §9 —
with one real correction against that section's own original plan, found during implementation (logged in
full in the doc, summarized here): the plan assumed Phase 11 had already built a
`RunContext.observation_history: Vec<ObservationRef>` field as an inert placeholder ready to retype to
`Vec<Arc<WorldSnapshot>>`. Direct code reading showed **`RunContext` doesn't exist anywhere in the shipped
code** — `docs/skill-runtime-reliability.md` §6 designed it, Phase 11 never built it, `SkillContext` has no
`run` field of any kind. Building that whole unbuilt, unrelated cross-cutting subsystem as a side effect of
a World Model milestone would have been real scope creep, so 11.5H didn't — see §9 for the narrower fix that
delivers this section's actual goal instead:

- A second correction, found right after the first: even a full in-memory `WorldSnapshot` can't cross a
  `Skill::verify()` call in general, because `CompositeSkill::execute` (`skills/composite/mod.rs`)
  round-trips every sub-step's `SkillOutcome` through *real* `serde_json` serialization (`CompositeRecord`,
  so `CompositeSkill::verify` can reconstruct it later) — and `WorldSnapshot` holds `Instant`s and an
  `Arc<VisionAnalysis>`/AX-node tree, not cheaply or meaningfully serializable. A `#[serde(skip)]` field
  would have silently gone `None` for `click_element` running inside `click_and_type`/`search_in_browser`,
  a real regression from the working JSON-safe `before_currency` this replaces.
- Fix: `WorldSnapshot::changed_since_currency(&self, prev: ObservationCurrency) -> bool` (`world/
  snapshot.rs`) — the same comparison the existing-but-previously-unused `changed_since(&self, prev:
  &WorldSnapshot)` already did, just taking the small, `Copy`, JSON-safe `ObservationCurrency` instead of a
  full snapshot. `changed_since` now delegates to it instead of duplicating the comparison, so both
  call shapes are backed by one method (both centrally tested; `changed_since` had zero non-test call sites
  before this).
- `click_element.rs`: dropped the redundant `before_currency` field from `ClickElementData`'s JSON `data` —
  it duplicated what `SkillOutcome.resolved_target_currency` (11.5G) already carries as a first-class field.
  `verify()` now reads `outcome.resolved_target_currency` directly and calls
  `after.changed_since_currency(before)` in place of the old hand-inlined `after.currency != before`.
  Behaviorally identical to the pre-11.5H comparison — the change centralizes it through one
  centrally-tested primitive and removes a duplicate JSON field, not a change in what "changed" means.

**A real environment gotcha hit while verifying this milestone, worth logging:** `cargo test --lib` with the
three previously-known skip flags (§6 above) stalled for 10+ minutes on a fourth, previously-undocumented
flaky test — confirmed via `sample <pid> 3` (macOS's built-in stack sampler) rather than guessed: dozens of
`live_share::orchestrator::tests::*`/`commands::live_share::full_chain_tests::*` tests share an
`active_session()` helper (`live_share.rs:996`, `orchestrator.rs:562`) that polls in a `sleep` loop waiting
for the capture pipeline to go "active," contending on a `parking_lot::Mutex` under cargo's default full-
parallelism test execution — real, counted CPU time, not a deadlock. The specific straggler the harness
itself flagged ("has been running for over 60 seconds"):
`live_share::observation_loop::tests::race4_same_session_id_restart_old_generation_cannot_publish` — the
same flavor of flakiness as the already-known `race2` (§6), just not previously on the skip list. Added to
§6's list below. Unrelated to this session's actual code change (confirmed: the `world::`/`skills::`/
`target_resolver::`/`vision::`/`capture::` tests this milestone touches had already all passed before the
run stalled on `race4`).

**Test count:** **1151 passing** (was 1149), 0 failures, `cargo check` clean. (+3 new tests in
`world::snapshot::tests` — `changed_since_currency_true_when_currency_differs`,
`changed_since_currency_false_when_currency_matches`, `changed_since_delegates_to_changed_since_currency` —
net +2 against the 1149 baseline because `race4` moved from "passed" to "filtered out" once added to the
skip list.)

**11.5I — complete, reduced scope by explicit user decision.** The design doc's original plan for this
milestone ("the orchestrator itself calls `world.resolve(&intent)`... appends it to `RunContext.
observation_history`... then re-runs the step") turned out to be impossible as written, for two independent
reasons verified by direct code reading (both logged in full in `docs/world-model.md` §10, summarized here):

1. `RunContext` doesn't exist (11.5H already established this).
2. `RunOrchestrator<J, E, S>` (`skills/runtime/orchestrator.rs`) is generic over `Journal`/`EventSink`/
   `StepRunner` ports *by design* (Phase 11B's testable-core extraction, so it never touches a real
   `AppHandle`). It has no `WorldModel` field and talks to skills only through the opaque
   `StepRunner::run(&skill_name, &SkillInput)` port — it structurally cannot call `world.resolve(&intent)`,
   and has no generic way to pull a `TargetIntent` out of an arbitrary skill's opaque input anyway.

This was significant enough (redefines what the milestone even means, not a small in-place correction) that
the agent stopped and asked rather than silently reinterpreting scope. The user chose the narrow real fix
over rebuilding `RunContext` or breaking Phase 11B's port-genericity boundary:

- New `WorldModel::assert_current(&self, snapshot: &WorldSnapshot) -> Result<(), WorldError>` (`world/
  engine.rs`) — the one shared "still safe to act on this" gate, wrapping the already-existing `is_current`.
  Deliberately not folded into `resolve()` itself, since the whole point is catching drift that happens
  *after* resolving (e.g. during an overlay-highlight presentation) — each caller checks at its own
  right-before-act point.
- `click_element::execute`: swapped its old hand-rolled `if !ctx.world.is_current(&snapshot) { Err(...) }`
  for `ctx.world.assert_current(&snapshot)?` — same behavior, now through the shared, centrally-tested
  method instead of an inline copy.
- `type_into_field::execute`: **gained this check for the first time** — before 11.5I it had none at all,
  meaning it could click-and-type into bounds that had gone stale during its own overlay-highlight
  presentation. A real gap closed, not just a refactor.
- **Not done, and consciously deferred rather than silently left stale:** `RecoveryDecision::
  ReResolveTarget`'s orchestrator arm is still `attempt += 1; continue`, indistinguishable from a bare
  `Retry`. Fixing that for real needs one of the two architectural decisions above (a real
  `RunContext`-equivalent, or giving the orchestrator a `WorldModel` handle) — both explicit future asks,
  not part of this milestone.

Two new tests in `world::engine::tests` (`assert_current_ok_when_snapshot_matches_live_state`,
`assert_current_is_superseded_once_the_live_state_has_drifted` — the latter needed a big enough pixel-value
jump between settles, `1` → `200`, to register as a genuinely new stable state; `1` → `2` silently never
drifted and hung the test on its retry loop until fixed, mirroring the exact value choice `world::
snapshot::tests::is_current_false_when_live_state_has_drifted` already uses for the same reason).

**Test count:** **1153 passing** (was 1151), 0 failures, `cargo check` clean.

**11.5J — complete. This closes out Phase 11.5 as originally scoped (11.5A–11.5J, all landed).**
Production-reliability pass, per `docs/world-model.md` §11 — two of its four points needed real
correction against the original plan, found during implementation (both logged in full in the doc):

- **`max_snapshot_age` enforcement** — a real, previously-declared-but-unconsulted gap, closed for real:
  `WorldModel::is_current` (`world/engine.rs`) now also checks `snapshot.is_fresh(config.max_snapshot_age)`
  alongside the existing currency match, so a snapshot that's aged out fails `is_current`/`assert_current`
  even if the screen genuinely hasn't visibly changed since. Two new tests.
- **Vision-provider timeout — found already satisfied, not new code.** Verified directly: both
  `OllamaVisionProvider` and `OpenAIVisionProvider` (`vision/{ollama,openai}_provider.rs`) already wrap
  their own HTTP call in `tokio::time::timeout` with a 45s `DEFAULT_TIMEOUT`, applied unconditionally in
  production, one layer below where the design doc assumed a `fuse()`-level wrapper would live. No
  duplicate wrapper added.
- **Fusion-determinism test** — new test verifying the same AX tree resolves to the same target regardless
  of an empty, garbage, or actively-contradictory vision summary (`TargetResolver` treats vision as
  re-rank-only over AX geometry, per §2.2, unchanged).
- **Tracing — plain field-style `tracing::debug!`, not `#[tracing::instrument]`.** Verified `#[tracing::
  instrument]` has zero existing uses anywhere in this codebase — Phase 11's own tracing convention
  (`orchestrator.rs`) is explicit `tracing::info!(run_id, seq, ..., "...")` calls, not attribute-macro
  spans. Matched that instead of introducing a new style. `fuse()` now logs once on entry and once on
  success, carrying `snapshot_id`/`capture_generation`/`stable_state_id`; since `resolve`/`snapshot`/
  `wait_for_settle` all delegate straight to `fuse()`, this covers all three public call sites without
  duplication. **Not done, and not currently possible:** threading Phase 11's `execution_id` through this
  logging, as the doc originally proposed — `fuse()` is called from deep inside a skill's own `execute()`
  and nothing plumbs `execution_id` down that far, the same `RunContext`-shaped gap already established as
  out of scope in 11.5H/11.5I.

**Test count:** **1155 passing** (was 1153), 0 failures, `cargo check` clean.

**Next action for whoever resumes this:** Phase 11.5 (World Model) is functionally complete as originally
scoped. What's left is not on the original milestone list — an explicit follow-up the user would need to
ask for separately:

1. **The deferred `ReResolveTarget`/orchestrator work** (11.5I's correction, `docs/world-model.md` §10) —
   making `ReResolveTarget` genuinely distinct from a bare `Retry` needs one of two architectural decisions
   the user hasn't made yet: build a real `RunContext`-equivalent the orchestrator can own, or give the
   orchestrator a `WorldModel` handle (breaking Phase 11B's port-genericity boundary). Needs its own scoping
   conversation, not a default next step.
2. **A human real-device pass specifically exercising the World Model** — mirroring 11J from Phase 11
   (§5 below), nothing in 11.5B–11.5J has been exercised against a real AX tree/real Ollama vision call
   end-to-end in this session; only pure/fake-backed logic is unit-tested. Cannot be done by the agent.
3. Whatever Phase 11 open product decisions (§4/§5 below) the user still wants to resolve — those predate
   and are independent of Phase 11.5.

`cargo check`/`cargo test --lib` must stay clean (≥1155 passing, with the now-four known-flaky tests in §6
skipped) throughout any future work.

---

## 0. Phase 11 status (read this first — supersedes nothing below, adds to it)

**What Phase 11 is:** hardening the Skill Engine (built in Phase 10, described in §1–§6 below) into a
production-reliable runtime — failure detection, recovery/replanning, safe cancellation, crash reconciliation,
transparent progress, and observability. Full design: **`docs/skill-runtime-reliability.md`** (the Phase 11
analog of `docs/skill-engine.md`, same governing-document status). Its §13 has the milestone-to-section map.

**Test count:** Rust `cargo test --lib`: **1116 passing, 1 ignored**, 0 failures (`skills::` subtree 98,
`runtime` subtree 54). Frontend `npx vitest run`: **33 passing** across 5 files (added
`src/state/skillStore.test.ts`, 8 tests). `cargo check`/`npx tsc --noEmit`/`npm run build` all clean.

### Milestone-by-milestone verdict

- **11A–11G — DONE**, unchanged from earlier in this session (design doc; testable-core extraction with
  `RunOrchestrator` + `Journal`/`EventSink`/`StepRunner` ports; failure detection framework; recovery engine
  with real `AskUser` pause/resume; cancellation + timeouts (mechanism complete, no live defaults configured
  yet — still an open product decision, see §4/§5); persistence + startup reconciler; `tracing` observability
  scoped to the skill runtime). See git history of this file if the blow-by-blow per-milestone evidence is
  ever needed again — not repeated here to keep this file from growing unbounded.
- **11H (replan, conservative) — DONE.** `RecoveryDecision::Replan` now gets its own guarded pause path,
  distinct from the plain `AskUser`/`Rollback` pause: `RunOrchestrator::pause_for_replan`
  (`skills/runtime/orchestrator.rs`) checks `Journal::risk_at_or_after(run_id, seq)` — the failed step and
  every step still ahead of it — and only sets `replan_eligible = true` when none of them is `Destructive`
  (migration `0012_skill_replan.sql` added the `skill_steps.replan_eligible`/`replanned_from` columns). The
  pause itself always happens either way — a failed guard degrades to an ordinary `AskUser` pause with no
  replan option, never a silent discard. `SkillEngine::resume`'s new `ResumeDecision::Replan` arm (`skills/
  engine.rs`) re-checks `is_step_replan_eligible` server-side (never trusts the caller), re-invokes
  `planner::plan` with the original request plus the failure appended as context, resolves the new
  `CapabilityInvocation`s through the same `CapabilityRegistry::resolve` path `plan_capabilities` uses, and
  journals the result as a fresh tail via the new `Journal::replace_remaining_with` (marks the old un-reached
  `planned` tail `skipped`, leaves the failed step itself untouched as history, inserts the new steps
  continuing the `seq` numbering). `commands/skills.rs::skill_resume` accepts `"replan"` as a fourth decision
  string. 15 new backend tests (guard-pass/guard-fail/single-step-remaining orchestrator tests, `Journal`
  mechanics tests for `replace_remaining_with`/`run_request`/`is_step_replan_eligible`).
- **11I (progress reporting + frontend) — DONE.** New `skill:progress` Tauri event
  (`SkillProgressPayload` in `skills/engine.rs`: `execution_id`, `run_id`, `state`, `current_seq`,
  `current_skill`, `total_steps`, `completed_steps`, `remaining_steps`, `elapsed_ms`, `retry_count`,
  `waiting_reason`, `estimated_fraction`) emitted by `RunOrchestrator::progress` on every state-machine
  transition — before each step starts, on every retry/re-resolve/alternative-skill attempt mid-step, after
  each step finishes, and once more with the run's final state — not just per-step `skill:step` transitions.
  Closed a real gap this uncovered: `skill_steps.attempts` (added in 11F) was declared but never written;
  `Journal::set_step_attempts` now persists it at every terminal-for-this-cycle step transition, and
  `get_run`/`skill_get_run` read it back into `StepResult.attempts` — so progress (and replan eligibility, via
  the same mechanism) survives a page reload or app restart, not just the live event stream, per §9's stated
  goal. Frontend: `src/lib/ipc.ts` adds `SkillProgressPayload`, `onSkillProgress`, `skillResume`/
  `SkillResumeDecision`, and `attempts`/`replan_eligible` on `SkillStepResult`. `src/state/skillStore.ts`
  extracts two pure, exported, Vitest-tested reducers — `reduceSkillStepEvent` and `reduceSkillProgressEvent`
  — mirroring `liveShareStore.ts`'s `reduceIncomingSnapshot` pattern (this was a named, explicit goal of §9:
  the merge logic was previously inline and untested). Adds a `progress` field, a `resume(decision)` action
  calling the new `skillResume` IPC wrapper, and an `onSkillProgress` listener alongside the existing
  `onSkillStep` one. `src/views/SkillsView.tsx` gains a `ProgressBar` (aggregate fraction bar, "step N of M",
  elapsed time, retry-count badge) and a `ResumePanel` shown whenever `run.status === "awaiting_user"` — shows
  the paused step's `waiting_reason`, a "Retry" button (`resume("continue")`), a "Replan" button gated on the
  paused step's `replan_eligible` (`resume("replan")`), and "Cancel run" (`resume("cancel")`).
- **11J (optional real-device pass) — NOT STARTED**, and can't be done by the agent (see §5) — needs a human
  with a real macOS GUI session and `computer_control`/AX trust granted.

**Next action for whoever resumes this:** Phase 11 as scoped is functionally complete pending 11J. There is
no more designed-but-unbuilt work in `docs/skill-runtime-reliability.md`. What's left is the open product
decisions in §4/§5 below (timeout defaults, chat integration, vision provider) plus the human real-device
pass — none of which the agent can resolve unilaterally. If the user wants further Phase 11 work, the most
likely next asks are: (a) pick real timeout defaults and wire `.with_deadlines(...)` in `SkillEngine::run`,
or (b) the 11J real-device pass itself. Otherwise this is a natural point to get the user's sign-off and
make the very first `git commit` (see §1 — the whole repo, including Phase 10 and all of Phase 11, is still
one uncommitted working tree).

---

## 1. Where things stand right now

- Repo: `/Users/athar/Documents/Assignments/Luna_Desktop/luna`, branch `main`.
- **The entire repo is still one commit** (`7d12007 Initial commit: Luna local-first AI desktop assistant`) — every session's work, including this one, is uncommitted working-tree state. Nothing has been committed or pushed at any point. **Do not `git add -A` blindly** if a commit is ever requested; stage deliberately and check for anything that looks like a secret first (none expected).
- No PR exists. No push has happened.
- The approved implementation plan for Phase 10 lives at `/Users/athar/.claude/plans/phase-10-skill-partitioned-owl.md`. The governing architecture document for Phase 10 is `docs/skill-engine.md`; for Phase 11 it's `docs/skill-runtime-reliability.md`.

## 2. What was built in Phase 10 (all nine milestones, 10A–10I) — unchanged, background only

Phase 10 introduces the **Skill Engine**: Luna's unified execution runtime for computer actions (clicking, typing, launching apps, moving files), separating planning (an LLM deciding *what* to do) from execution (the engine deciding *how* to do it safely). Before Phase 10, Luna could observe and guide but had **no actuation layer at all**.

- **10A** — `docs/skill-engine.md`, the architecture document.
- **10B** — Core runtime: `src-tauri/src/skills/{mod,metadata,context,result,registry,engine,observation,capability,recovery}.rs`. The `Skill` trait (`validate → execute → verify`, plus optional `recovery()`), `SkillRegistry`, `CapabilityRegistry`, `SkillEngine`. New table pair `skill_runs`/`skill_steps` (`migrations/0010_skills.sql`).
- **10C** — Actuation: `src-tauri/src/input/{mod,macos,windows}.rs` — real `CGEvent`-based mouse/keyboard synthesis. Six primitive skills: `observe_ui`, `launch_app`, `reveal_in_finder`, `move_files`, `click_element`, `type_text`.
- **10D** — `CompositeSkill` (generic wrapper composing sub-skills). Two proofs: `open_app_and_click`, `click_and_type`.
- **10E** — `skills/planner.rs`: local-Ollama planner mirroring `workmode::plan`'s shape, reasoning over **capabilities**.
- **10F** — Verification & recovery. `DefaultRecoveryStrategy`, currency-loss detector in `click_element` (produces `Superseded`).
- **10G** — Permission/safety. `computer_control` category added to `PermissionModal.tsx`/`PrivacyView.tsx`.
- **10H** — Five more skills: `press_key`, `focus_window`, `type_into_field`, `search_in_browser`, `move_and_reveal`. `OrganizeFolderCapability` (dynamic multi-step expansion via `workmode::{scan, classify, plan}`).
- **10I** — Frontend: `src/lib/ipc.ts`, `src/state/skillStore.ts`, `src/views/SkillsView.tsx` ("Computer tasks" nav item). **Not built:** skill-triggering from chat NLU — left as a product decision.

## 3. Concrete, load-bearing corrections made during Phase 10 (still true, still worth knowing)

1. **`CGEvent`'s mouse coordinate space is the same *global* space `platform::BoundingBox`/AX already use** — not the per-display-*local* space `coordinate_mapping::CoordinateMapper::map_target` produces. `click_element` computes its click point directly from `ResolvedTarget.bounds`'s center.
2. **`tauri-plugin-opener` v2's Rust API** and the exact `objc2-core-graphics` `CGEvent` surface were verified against docs.rs before writing `input/macos.rs`.
3. **`SkillContext` cannot be cheaply constructed in a unit test** (`tauri::test::mock_app()` returns a different concrete runtime type than `AppHandle<Wry>`, which every Tauri-handle-holding type in this codebase hardcodes). Retrofitting generic-runtime support was rejected as disproportionate — this is *exactly* the gap Phase 11's `runtime/` ports module (11B) was built to close, and it now has: every pure orchestration path — including the full 11H replan-guard and 11I progress-emission logic — is unit-tested via `InMemoryJournal`/`RecordingEventSink`/`ScriptedStepRunner`/`FakeClock`, with only the true I/O edges (`DbJournal`, `TauriEventSink`, `LiveStepRunner`, and `SkillEngine::replan`'s own Ollama/`CapabilityRegistry` calls) remaining untested-by-unit-test (exercised by the human real-device pass, 11J, instead).

## 4. Known, deliberate scope boundaries (not bugs, not forgotten — read before "fixing")

- **No real vision pipeline is wired into `ObservationService::resolve`.** Builds a self-referential `VisionAnalysis` from the target description text, same fallback convention `live_share::voice_session::controller::resolve_and_present_target` uses in production.
- **`ObservationService::latest_frame` always returns `None`** — `AppLiveShareRuntime::capture()` is `#[cfg(test)]`-only by design; no consumer needs a public accessor yet.
- **`ObservationService::wait_for_settle` requires Live Share's capture chain to already be `Observing`** — degrades to `Unverified`, not a crash, if capture hasn't started.
- **The Capability Layer's registered capabilities are almost all 1:1 identity mappings** — `organize_folder` is the one genuinely dynamic capability. Honest bootstrap, not the design's end state.
- **`type_text`/`press_key`'s `verify()` is always `Unverified`** — no targeted "read this specific field's AX value" primitive exists (only `type_into_field` does real value verification).
- **Skill-triggering is not wired into chat.** "Computer tasks" (`SkillsView.tsx`) remains a dedicated panel; nothing lets a chat message trigger `skill_plan` automatically. Deliberately left to the user.
- **11E's timeout mechanism exists but has no live defaults configured.** `RunOrchestrator::with_deadlines` is fully implemented and tested; `SkillEngine::run` (`engine.rs` ~line 248) still calls it with no arguments (`None, None` — never-times-out, identical to Phase 10). A product decision on actual per-step/per-run timeout durations is needed before this is turned on — not a bug, an open question only the user can answer (what's a reasonable timeout for, say, `click_element` vs. an LLM-backed planning step?).
- **11H's replan mechanism is only as good as the planner it re-invokes** — `SkillEngine::replan` re-runs the same local-Ollama `planner::plan` Phase 10E built, just with failure context appended to the prompt. There's no special-cased "smarter" replanning logic; if the planner produces the same bad plan twice, the replan will too. This is the intended conservative scope (§5.3 explicitly defers "fully autonomous replanning with no user gate"), not a gap.
- **11J (human real-device pass) is still outstanding** — nothing in 11H/11I has been exercised against a real AX tree/real Ollama call end-to-end; only the pure orchestration logic is unit-tested (see §3.3).

## 5. What the user needs to do next (cannot be done by the agent)

1. **Grant `computer_control` permission + AX trust**, then try a real task from "Computer tasks" on an actual Mac with a GUI session — the Phase 10I/11J real-device demo, now also covering 11H's replan flow (trigger a failure, confirm the "Replan"/"Retry"/"Cancel run" panel appears correctly and behaves) and 11I's progress bar. Cannot be done by the agent.
2. **Decide real per-step/per-run timeout defaults** for 11E (see §4) — currently a mechanism with the dial not turned on.
3. **Decide whether/how skill-triggering should integrate into chat** — still an open product decision, unchanged from Phase 10.
4. **Consider whether to wire a real vision provider into `ObservationService::resolve`** — currently degrades gracefully but never uses actual screen pixels.
5. **The first real `git commit`** — still open. The whole repo (Phase 10 + all of Phase 11) is one uncommitted working tree. Also still open: the pre-existing repo-wide `cargo fmt` diff (no `rustfmt.toml` exists).

## 6. Known test-run gotchas (pre-existing, not caused by any particular session)

- `cargo test --lib` with no thread-count flag occasionally hangs on `live_share::observation_loop::tests::race2_step_a_late_commit_loses_to_already_current_b` under sandbox contention — not a regression, skip by name if it happens. A sibling test, `live_share::observation_loop::tests::race4_same_session_id_restart_old_generation_cannot_publish`, hit the same class of stall during 11.5H's verification run (confirmed via `sample <pid> 3`, not guessed — see 11.5H's writeup above) — skip both by name. More broadly: many `live_share::orchestrator::tests::*`/`commands::live_share::full_chain_tests::*` tests share an `active_session()` helper that polls in a `sleep` loop under a contended `parking_lot::Mutex`, so this whole family can run slow (not hung) under cargo's default full-parallelism test execution, especially alongside heavy background system load.
- `vision::ollama_provider::tests::real_local_ollama_verification` and `vision::openai_provider::tests::real_openai_verification` make real network calls and can hang if unreachable — skip both by name in sandboxed/offline environments.
- `capture::macos::tests::native_verification_capture_primary_display` is slow (real screen capture) but not flaky.
