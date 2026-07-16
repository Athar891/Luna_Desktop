# World Model — Software Architecture Document

**Status:** Implemented — governs Phase 11.5 (11.5A–11.5J), all landed. §14 has the per-milestone
implementation notes and corrections found along the way (a few sections describe a reduced or
differently-shaped delivery than this document's own original plan — read each "implemented" section
heading's own text, not just this line, before relying on it).
**Owner:** Phase 11.5 — World Model for the Skill Engine.
**Relates to:** new `src-tauri/src/world/` (this document's main subject), `src-tauri/src/skills/`
(`observation.rs` retired, `context.rs`/`capability.rs`/`capabilities.rs`/`planner.rs`/`primitive/
click_element.rs`/`composite/type_into_field.rs`/`runtime/{step_runner,failure,orchestrator}.rs` migrated),
`src-tauri/src/lib.rs`. Read alongside `docs/skill-engine.md` (Phase 10, the Observation Service's original
design — §4) and `docs/skill-runtime-reliability.md` (Phase 11, whose recovery/verification/progress model
this phase plugs real perception into).

This document is the single source of truth for how Phase 11.5 is built, exactly as `docs/skill-engine.md`
was for Phase 10 and `docs/skill-runtime-reliability.md` was for Phase 11. It must be read before any 11.5B
code lands. Milestones 11.5A–11.5J implement exactly what is specified here; if implementation needs to
diverge, this document is updated first.

---

## 1. Problem statement

The skill engine's perception layer (`SkillContext.observe: Arc<ObservationService>`,
`src-tauri/src/skills/observation.rs`) never uses real vision. `ObservationService::resolve` fabricates a
self-referential `VisionAnalysis` — it echoes the target description's own query text back as both
`summary` and the sole `VisionObservation.description` — then resolves purely against the AX tree. This has
been a known, explicitly documented Phase 10 deferral since it shipped (`docs/skill-engine.md` §4's own
note: "wiring a real vision backend later only changes this method's body, never its signature or
callers"), not a defect introduced here.

Direct code reading for this phase found the deeper problem: this is one instance of a **three-way
duplication**. The same pipeline — *wait for a stable screen → get vision evidence → read the AX tree →
rank via `TargetResolver` → bind the result to a currency identity* — is implemented three separate times
in this codebase, at three different levels of completeness, none of which share state or call into each
other:

1. **`skills::ObservationService`** — the skill engine's only perception API today. AX-only, fake vision, no
   screen-state currency tracking at all (`resolve()` builds `VisionAnalysis { request_id: 0,
   stable_state_id: 0, frame_sequence: 0, ... }` — all-zero placeholders, never populated from a real
   `StableScreenState`). `latest_frame()` is a hardcoded `None` stub. `wait_for_settle()` requires
   `AppLiveShareRuntime::status() == Observing` already, or returns `PreconditionFailed` immediately — it
   never starts capture itself.
2. **`live_share::LiveShareOrchestrator::observe`** (`live_share/orchestrator.rs`) — the *complete, correct*
   reference implementation. Real `vision::VisionPipeline::analyze` calls (backed by real, working
   `OllamaVisionProvider`/`OpenAIVisionProvider` — genuine HTTP calls to `localhost:11434` or
   `api.openai.com`), a real AX read via the `AxSnapshotProvider` trait, `TargetResolver::resolve`, and a
   nine-checkpoint currency/drift-checking discipline built on `ObservationCurrency { capture_generation,
   stable_state_id }` and a compare-exchange `allocate_observation_id` idiom. Confirmed directly
   (`orchestrator.rs:366-444`, `run_observation`): checkpoints run before/after the stable-state wait,
   before/after vision, before/after AX, before/after resolution, and before publication — nine in total.
   Fully unit-tested (~700 lines covering supersession, generation drift, state drift, and timeout).
   **However**, every checkpoint calls `session_is_active(session_id)` (`orchestrator.rs:197`), which
   requires `guidance::GuidanceRegistry::current()` to return a matching session — a "one active
   voice-guidance session at a time" model. This makes the orchestrator unusable as a black box for skill
   runs: a skill run has no "guidance session," and faking one would either collide with — or be starved
   by — an actual concurrent voice-guidance session, which is exactly the kind of cross-purpose coupling
   Phase 10/11 have consistently avoided. Confirmed not reachable from any current production UI action —
   `live_share/mod.rs`'s own header doc states the automatic chain built on top of it "is retained in the
   tree... but is no longer reachable from any production UI action" since the frontend flow that used to
   invoke it was deleted in the Live Share 2.0 redesign.
3. **`live_share::voice_session::controller::resolve_and_present_target`** — the path actually driving
   production voice guidance today. Also AX-only, also fabricates a fake `VisionAnalysis` (the same
   anti-pattern as #1), then hands off to `CoordinateMapper::map_target`/`overlay.show` for on-screen
   highlighting, with its own separate turn-epoch and screen-identity staleness checks layered on top.

Beyond the duplication itself, direct reading of every consumer confirmed observation is a dead end almost
everywhere it should matter:

- **The planner never sees the world.** `skills/planner.rs::plan()` only calls
  `CapabilityRegistry::describe_for_planner()` (static JSON) — no AX, vision, or screen state ever reaches
  the prompt.
- **Capabilities ignore the observation handle they're given.** `Capability::resolve(&self, params, obs: &
  ObservationService)` threads `obs` through, but every shipped and test implementation (`skills/
  capabilities.rs`, `skills/capability.rs`) ignores it as `_obs`.
- **Failure detectors get no observation signal.** `skills/runtime/failure.rs`'s `DetectionCtx.app_present`/
  `target_present`/`target_description` fields exist but are never populated by `LiveStepRunner::run`
  (`skills/runtime/step_runner.rs`); `AppPresenceDetector` is deliberately excluded from
  `FailureDetectorSet::live_set()`; `TargetDisappearedDetector` is a permanent no-op because nothing ever
  sets `target_present`.
- **Verification is ad hoc, per-skill.** Only `Skill::verify()` implementations touch observation at all
  (e.g. `click_element::verify` calls `ctx.observe.wait_for_settle()` directly) — there is no central,
  shared "did the world change" primitive.
- **Recovery's `ReResolveTarget` doesn't centrally re-observe.** The orchestrator's `ReResolveTarget if
  attempt == 0` arm (`skills/runtime/orchestrator.rs`) is just `attempt += 1; continue` — the actual
  re-resolve happens by accident, inside `click_element::execute` re-calling `ctx.observe.resolve()`
  itself. `Superseded` (currency loss) detection is hand-rolled per-skill in `click_element`'s own
  `currency_lost` helper, comparing two settle-state snapshots — not derived from any shared identity.

Phase 11.5 gives the skill engine one real, fused, currency-tracked perception layer — a **World Model** —
wired to real vision, consumed not just at execution time but by planning, failure detection, verification,
and recovery.

### 1.1 Explicitly out of scope

Per the user's explicit decision: **voice-guidance convergence and the orphaned Phase 9 automatic-guidance
chain are both left alone.** `live_share::voice_session::controller::resolve_and_present_target` and its
turn-epoch/overlay machinery are unrelated to this phase's goal (making the *skill engine* perceive the real
screen) and touching them risks regressing the one part of this whole area that is actually live in
production today, for no skill-engine benefit. `live_share::LiveShareOrchestrator`,
`AppLiveShareRuntime`'s `VisualGuidanceCapability`, and the orphaned Phase 9 chain (`observation_loop`,
`reasoning_planner`, `guidance_decision_engine`, `guidance_executor`, ~3000 lines) are left exactly as they
are — retained per `live_share/mod.rs`'s own documented deferral, not deleted or refactored to make room for
`world::`. `guidance::GuidanceRegistry` is untouched; the World Model has no session concept at all. See §12
for the complete out-of-scope list.

---

## 2. Architecture

```
                          SkillContext (per-skill handle bundle — observe: Arc<ObservationService>
                                        becomes world: Arc<WorldModel>)
                                     │
                                     ▼
   ┌─────────────────────────────── WorldModel (composition root, session-less) ───────────────────────┐
   │  Public API (§6): snapshot() / resolve(intent) / wait_for_settle() / is_current(snapshot) /         │
   │  current_source_generation()                                                                        │
   │                                                                                                       │
   │    FusionEngine::fuse(intent: Option<&TargetIntent>) -> Result<Arc<WorldSnapshot>, WorldError>       │
   │       1. wait for a fresh stable state  (§4, sourcing)                                               │
   │       2. bind an ObservationCurrency to it                                                            │
   │       3. call REAL vision::VisionPipeline::analyze against that exact state (§4, §11.5J fallback)    │
   │       4. read the AX tree via AxSnapshotProvider                                                      │
   │       5. run TargetResolver::resolve (unchanged, pure, AX-authoritative)                              │
   │       6. package everything into a WorldSnapshot (§3), checking currency drift at each step          │
   └───────────────────────────────────────────────────────────────────────────────────────────────────────┘
                                     │
                     reuses, does not reinvent, does not touch:
        vision::VisionPipeline  screen_state::ScreenStateDetector  live_share::AxSnapshotProvider
                target_resolver::TargetResolver   (all four unchanged, all already fakeable)
```

### 2.1 Why this shape

`WorldModel` is a **session-less fork/generalization** of `LiveShareOrchestrator`'s internals (§1), not a
reuse of `LiveShareOrchestrator` as a black box and not a from-scratch reinvention. Concretely: `fuse()`
forks `run_observation`'s body almost line-for-line, keeping every currency/drift check, but deletes the
`session_is_active` half of every `check_current` call (there is no session — a skill run has no
`guidance::GuidanceRegistry` entry and never will) and replaces the fabricated `VisionAnalysis` with a real
`vision.analyze(...)` call.

`FusionEngine` takes four concrete dependencies — `Arc<VisionPipeline>`, `Arc<ScreenStateDetector>`,
`Arc<dyn AxSnapshotProvider>`, `TargetResolver` — the exact same four `LiveShareOrchestrator::new` already
takes. **No new trait-port layer is introduced for these**, unlike Phase 11B's `Journal`/`EventSink`/
`StepRunner` ports. That seam existed in Phase 11 because a real `AppHandle` cannot be constructed in a unit
test; none of these four types touch Tauri at all, and each is already independently fakeable (a fake
`vision::provider::VisionProvider` passed into a real `VisionPipeline` at construction; `AxSnapshotProvider`
is already a trait with a real `NativeAxSnapshotProvider` impl; `ScreenStateDetector` is already a pure,
directly-driveable state machine). Wrapping already-fakeable concrete types in a fresh port layer here would
be duplication for its own sake, not a testability fix.

### 2.2 What is explicitly not redesigned

- `target_resolver::TargetResolver::resolve(intent, vision_analysis, ax_nodes)` — unchanged. It remains the
  pure, synchronous *ranking* step: AX geometry is authoritative (every target originates from a real
  `platform::UiNode`), vision only re-ranks via semantic evidence, never invents geometry. Fusion (§4) is the
  new asynchronous orchestration *around* this call, not a replacement for it.
- `coordinate_mapping::CoordinateMapper::map_target` — untouched, stays downstream of resolution, used only
  by overlay-presenting consumers (which the skill engine's `click_element` does not need — it clicks in
  global AX space directly, per Phase 10's own documented coordinate-space distinction).
- `capture::CaptureManager` / `screen_state::ScreenStateDetector`'s continuous capture→screen-state loop —
  unowned by `WorldModel`. Exactly like `ObservationService` today, `WorldModel` only *reads* from the
  already-running `AppLiveShareRuntime`-managed chain; it never calls `.start()`/`.stop()` on it (starting
  capture is a privacy-sensitive action gated by its own permission flow elsewhere).

---

## 3. `WorldSnapshot` — the snapshot lifecycle

```rust
pub struct WorldSnapshot {
    pub snapshot_id: u64,                 // allocate_id idiom — 0 reserved for "none", forked verbatim
                                           // from orchestrator.rs's allocate_observation_id
    pub currency: ObservationCurrency,    // { capture_generation, stable_state_id } — moved here from
                                           // live_share::orchestrator, unchanged shape and semantics
    pub frame_sequence: u64,              // logging only — NEVER part of identity comparison
    pub captured_at: Instant,
    pub last_confirmed_at: Instant,       // drives freshness — copied from the StableScreenState this
                                           // snapshot was fused from
    pub ax_nodes: Arc<Vec<UiNode>>,
    pub vision: Arc<VisionAnalysis>,      // REAL evidence — the substantive change from Phase 10
    pub resolved: Option<ResolvedTarget>, // present only when this snapshot answered a resolve() call
}
```

### 3.1 Currency identity and comparison order

The identity is the pair `(capture_generation, stable_state_id)`, carried in `ObservationCurrency` —
**moved, not reinvented**, from `live_share::orchestrator::ObservationCurrency`. Comparison is
**generation-first, then `state_id`** — this ordering is mandatory, not stylistic, and is copied verbatim
from `check_no_drift`'s own documented rationale: `state_id` is only unique *within one capture-source
generation* (`ScreenStateDetector::start` always constructs a fresh tracker whose `state_id` sequence
restarts at 1 on every capture-source restart — e.g. the user switching to a different application).
Comparing `state_id` alone would let `(generation 8, state_id 1)` be silently mistaken for a mismatch of
`(generation 7, state_id 1)` — numerically distinct, but for the wrong reason. `frame_sequence` is
deliberately excluded from identity: it advances on every reconfirmation of an unchanged screen, and
treating it as part of drift identity would reintroduce false "stale result" rejections on a screen that
never actually changed.

### 3.2 Three staleness axes

1. **Freshness at acquisition** — `last_confirmed_at.elapsed() <= maximum_stable_state_age` (§9's
   `WorldModelConfig`), forked verbatim from `is_fresh` (uses `last_confirmed_at`, the explicit
   reconfirmation signal, never `became_stable_at`, which is a frozen historical fact and would let an old,
   never-reconfirmed "stable" state look artificially fresh).
2. **Drift during fusion** — the checkpoint pattern (§4): at each point `fuse()` crosses an await boundary
   (vision call, AX read, resolution), it re-checks the live currency against the one bound at
   acquisition and aborts with `WorldError::Superseded`/`WorldError::CaptureGenerationChanged`/
   `WorldError::ScreenStateChanged` (the exact three-way classification `LiveShareError` already makes) if it
   moved.
3. **Expiry for holders of an already-returned snapshot** — `WorldSnapshot::is_current(&self, live: &
   ScreenStateDetector) -> bool`, the one shared method that generalizes both `click_element::
   currency_lost`'s ad hoc two-snapshot comparison (Phase 10F) and the voice controller's
   `screen_identity_at_resolution` re-check into a single, central primitive. This is the method §7's
   failure detectors, §8's verification, and §9's recovery integration all call — it is deliberately public
   and central so none of those integrations re-derives its own drift check.

### 3.3 What crossing the Tauri boundary would look like (not built in this phase)

`snapshot_id`'s monotonic-allocator shape gives exactly the same stale-discard guarantee
`live_share::voice_session::state::VoiceSessionSnapshot.generation` already provides at the frontend
boundary (`src/state/liveShareStore.ts`'s `reduceIncomingSnapshot`: `if incoming.generation <
highestGenerationSeenSoFar: discard`). No `WorldSnapshot` crosses the Tauri boundary in this phase (nothing
in 11.5A–11.5J touches `src/`) — this note exists only so a future phase that does expose world-model state
to the frontend reuses this exact pattern rather than inventing a new one.

---

## 4. Observation Engine (sourcing) and Observation Fusion (combining)

These are one deliverable (`world/engine.rs`) split into two milestones because they are two distinct
concerns, not because they are two separate modules:

- **Sourcing (11.5B):** the raw inputs `fuse()` composes — a fresh stable state from `ScreenStateDetector`,
  real vision evidence from `VisionPipeline`, a fresh AX read via a new `WorldAxSource` trait — plus the
  `snapshot_id` allocator (`allocate_snapshot_id`, forked verbatim from `allocate_observation_id`: starts at
  1, `checked_add`, compare-exchange loop, typed `WorldError::SnapshotIdExhausted` on overflow instead of
  silently wrapping and reusing an already-issued id).
  **Correction found during implementation:** this section originally assumed `live_share::AxSnapshotProvider`
  could be reused as-is. It can't — `NativeAxSnapshotProvider::read_snapshot` explicitly discards window
  identity (`.map(|(_, nodes)| nodes)`), but `observe_ui`/`focus_window`/`launch_app` need
  `GuidableWindow.app_name`/`window_title` too. `world::engine::WorldAxSource` is a small, new,
  `world`-scoped trait (`fn read_snapshot(&self) -> Result<(GuidableWindow, Vec<UiNode>), String>`) with a
  `NativeWorldAxSource` production impl wrapping `platform::read_focused_window_tree_of_frontmost_app`
  directly — `live_share::AxSnapshotProvider` itself is untouched, keeping this phase's "leave `live_share`
  alone" boundary intact. `WorldSnapshot` gained a `window: GuidableWindow` field to carry this through.
  **Second correction:** there is no standalone, pre-built `VisionPipeline` sitting in `lib.rs` — production
  `WorldModel` construction uses a new `WorldModel::new_lazy_ollama` constructor mirroring
  `live_share::runtime::VisualGuidanceCapability::lazy_ollama`'s own lazy-probe-and-cache pattern exactly (a
  private `VisionSource::Lazy` variant), rather than the eager `Arc<VisionPipeline>` dependency this section
  originally assumed. See §6.1 and `HANDOFF.md` for the full rationale.
- **Combining (11.5D):** `FusionEngine::fuse(&self, intent: Option<&TargetIntent>) -> Result<Arc<
  WorldSnapshot>, WorldError>` — the deterministic async pipeline that turns those three raw inputs into one
  `WorldSnapshot`, forked from `run_observation`'s body (`orchestrator.rs:366-444`) with the session-liveness
  half of every checkpoint deleted:

  1. Checkpoint: still the live snapshot request (no session check).
  2. Wait for a fresh stable state (`wait_for_fresh_stable_state`'s logic, forked, minus session).
  3. Bind `currency = ObservationCurrency::from_stable_state(&stable_state)`.
  4. Checkpoint (after stable wait).
  5. Checkpoint (before vision).
  6. Call **real** `vision.analyze(stable_state.clone(), instruction)` — `instruction` is
     `intent.map(|i| i.query()).unwrap_or("describe what is currently on screen")` when `intent` is `None`
     (the plain "what's on screen" case `ui_snapshot`/`wait_for_settle` callers need).
  7. Checkpoint (after vision) + drift check.
  8. Checkpoint (before AX) + drift check.
  9. Read AX via `ax_source.read_snapshot()` (`spawn_blocking`, unchanged from `ObservationService::
     ui_snapshot`'s own discipline) — now also carrying window identity (`WorldAxSource`, see the correction
     note above).
  10. Checkpoint (after AX) + drift check.
  11. Checkpoint (before resolution).
  12. If `intent.is_some()`: `resolver.resolve(intent, &vision_analysis, &ax_nodes)` → `WorldSnapshot.resolved`.
  13. Checkpoint (after resolution) + checkpoint (before publication) + drift check.
  14. Package into `Arc<WorldSnapshot>`.

  Nine checkpoints total when resolving (matching the reference exactly); fewer when `intent` is `None` and
  resolution is skipped.

**New in this phase, not present in the reference implementation:** a vision timeout/error, or no
vision-capable model being available at all, is *non-fatal* (§11.5J §9.2). Because `TargetResolver` treats
vision as re-rank-only over authoritative AX geometry, a resolve without real vision evidence still produces
a valid geometric target — just without semantic re-ranking. `fuse()` catches this and substitutes a
fallback `VisionAnalysis`, logged via `tracing::warn!`, rather than propagating the error and aborting the
whole resolve. **Correction found during implementation:** the fallback cannot be truly empty —
`TargetResolver::resolve` outright rejects a `VisionAnalysis` whose `summary` AND `observations` are both
empty (`TargetResolverError::InvalidVisionAnalysis`). The fallback instead carries the intent's own query
text as `summary` — exactly the fallback `ObservationService::resolve` used *unconditionally* before this
phase, now a genuine degraded-mode path rather than the only mode. (When `intent` is `None`, `TargetResolver`
is never called at all, so a genuinely empty fallback analysis there is harmless.) This is a strict
improvement over both Phase 10 paths, which fabricate fake-but-present vision text unconditionally.

**Touches `lib.rs`:** `WorldModel` is constructed via `WorldModel::new_lazy_ollama` in `.setup()`, reusing
the exact same `ScreenStateDetector` (`AppLiveShareRuntime::screen_state_detector()`) and `ollama_client`
already built for `AppLiveShareRuntime`/`OllamaClientState` today — never a second, competing capture chain
or HTTP client. This mirrors `ObservationService`'s own documented discipline of reusing `AppLiveShareRuntime`
rather than starting a
second capture chain.

---

## 5. Naming note (11.5A/11.5B/11.5D)

11.5B ("Observation Engine") and 11.5D ("Observation Fusion") read as synonyms under those names alone. This
document resolves the ambiguity as above (§4): B is the sourcing layer, D is the combining pipeline. Both
land in `world/engine.rs` together in practice — the letter split reflects two distinct concerns worth
separately reviewing, not two separate files or a staged two-week gap.

---

## 6. Public API

`world/mod.rs` exposes the API replacing `ObservationService`, mapping every error into `SkillError` via a
`From` impl — preserving `observation.rs`'s own stated rationale ("that's the one vocabulary every skill
actually consumes — this avoids forcing each call site to convert"):

```rust
// As implemented: `fuse()` is a private method directly on `WorldModel` (no separate `FusionEngine`
// type — the "sourcing vs. combining" split in §4/§5 is conceptual, not a second struct).
pub struct WorldModel { /* config + vision source + screen_state + ax_source + resolver; no AppHandle, no session state */ }

impl WorldModel {
    pub fn new(config: WorldModelConfig, vision: Arc<VisionPipeline>, screen_state: Arc<ScreenStateDetector>, ax_source: Arc<dyn WorldAxSource>, resolver: TargetResolver) -> Self;
    // for tests and any pre-resolved production wiring — no lazy capability probe

    pub fn new_lazy_ollama(config: WorldModelConfig, ollama_client: reqwest::Client, screen_state: Arc<ScreenStateDetector>, ax_source: Arc<dyn WorldAxSource>, resolver: TargetResolver) -> Self;
    // the real production constructor — see the correction note in §4/§5

    pub async fn snapshot(&self) -> Result<Arc<WorldSnapshot>, WorldError>;
    // replaces ui_snapshot() + wait_for_settle() — fuse(None)

    pub async fn resolve(&self, intent: &TargetIntent) -> Result<Arc<WorldSnapshot>, WorldError>;
    // replaces resolve() — fuse(Some(intent)); now real-vision-backed; returns the whole snapshot
    // (.resolved holds the ResolvedTarget), not a bare ResolvedTarget, so callers can also check currency

    pub async fn wait_for_settle(&self) -> Result<Arc<WorldSnapshot>, WorldError>;
    // preserves existing verify() call sites' shape — same call, new return type

    pub fn is_current(&self, snapshot: &WorldSnapshot) -> bool;
    // generalizes click_element::currency_lost and the voice controller's screen-identity re-check

    pub fn current_source_generation(&self) -> u64;
    // unchanged delegation to AppLiveShareRuntime::current_generation
}

pub enum WorldError {
    Superseded,                     // -> SkillError::Superseded
    StableTimeout,                  // -> SkillError::Timeout
    Precondition(String),           // -> SkillError::PreconditionFailed (e.g. capture chain not Observing)
    AxSnapshot(String),             // -> SkillError::PreconditionFailed
    SnapshotIdExhausted,            // -> SkillError::ExecutionFailed
    TargetResolution(TargetResolverError), // -> SkillError::from (existing conversion, reused)
}
```

### 6.1 Migration (all-at-once, per the user's explicit decision — replace, don't layer)

- `skills/context.rs`: field `observe: Arc<ObservationService>` → `world: Arc<WorldModel>`.
- `skills/capability.rs` / `skills/capabilities.rs`: `Capability::resolve(&self, params, obs: &
  ObservationService)` → `... world: &WorldModel` (both shipped implementations currently ignore the
  parameter as `_obs` — signature-only change, no body changes required).
- `skills/primitive/click_element.rs`: `ctx.observe.resolve(...)` / `wait_for_settle()` → `ctx.world...`;
  the hand-rolled `currency_lost` helper is deleted in favor of `ctx.world.is_current(&snapshot)`.
- `skills/composite/type_into_field.rs` and any other `ctx.observe.*` call site — enumerate exhaustively via
  `grep -rn '\.observe\.' src/skills/` at implementation time.
- `skills/planner.rs`'s test double signature (`_obs: &ObservationService` → `_world`).
- `skills/observation.rs` deleted; `skills/mod.rs` drops `pub mod observation;`.

---

## 7. Planner integration — implemented (11.5F)

**Before:** `planner::plan()` (`skills/planner.rs:102`) calls only `CapabilityRegistry::
describe_for_planner()` — zero live-world input, confirmed by direct reading of every line that constructs
the prompt.

**After:** `plan()` gains a `world: &WorldModel` parameter. Before prompting (once, not per retry attempt —
re-snapshotting per attempt would re-trigger a real vision call for no benefit, since the screen rarely
changes between two immediate retries), it calls `world.snapshot()` and injects a compact, bounded textual
digest (`world_digest`) into the existing prompt (`build_prompt`) — frontmost window identity, a bounded
list (`MAX_ELEMENTS = 40`) of salient AX element roles/text from `snapshot.ax_nodes` (elements with no
title/value are skipped as non-salient), and `snapshot.vision.summary` (now genuinely descriptive, not an
echo). A `world.snapshot()` failure degrades to planning with no world-state context (`build_prompt`'s
`context_clause` is simply omitted) rather than failing the whole call. The existing brace-depth-aware
`extract_json` + validate-then-retry-once shape (`docs/skill-engine.md` §10) is unchanged — this is additive
prompt context only.

**Call sites (both updated):** `commands/skills.rs::skill_plan` (via a new `SkillEngine::world()` getter,
mirroring the existing `registry()`/`capabilities()` getters) and `skills/engine.rs::replan` — the Phase 11H
replan path, which already re-invokes `planner::plan` with failure context appended, threads `&self.world`
through so a replan is also world-informed, not just the initial plan. (Correction vs. this section's
original text: the replan path lives in `skills/engine.rs::replan`, not `skills/runtime/orchestrator.rs` —
the orchestrator only decides *whether* to replan via the `Replan` recovery decision; the actual
re-planning call happens in `SkillEngine`, the composition root.)

5 new unit tests (`skills/planner.rs`): `world_digest`'s window/vision-summary/element-listing/bounding
behavior, and `build_prompt`'s context-clause inclusion/omission — all pure, synchronous, no network.

---

## 8. Skill runtime integration (failure detectors) — implemented (11.5G)

**Before:** `DetectionCtx.app_present`/`target_present`/`target_description` (`skills/runtime/failure.rs`)
are never populated by `LiveStepRunner::run` (`skills/runtime/step_runner.rs`); `AppPresenceDetector` is
excluded from `FailureDetectorSet::live_set()`; `TargetDisappearedDetector` is a permanent no-op — all
confirmed by direct reading.

**After — real implementation, more nuanced than this section's original plan:**

**`app_present`.** The original text ("populate from a `world.snapshot()` taken at the checkpoints")
would have meant a real vision inference call on *every step of every run*, which is expensive and
unnecessary for a presence check — `snapshot()`/`resolve()` fuse in vision deliberately, but this signal
never needed it. Fixed with a new, cheap `WorldModel::ax_present() -> bool` (AX-only, no stable-state wait,
no vision) instead. **Also:** blanket-enabling `AppPresenceDetector` — even with a cheap check — would
reintroduce the exact false-positive risk `live_set()`'s own original comment warned about (`launch_app` as
a plan's first step, nothing open yet). Fixed with a new `SkillMetadata::requires_frontmost_app: bool` field
(set per-skill — `true` only for `observe_ui`, `click_element`, `type_into_field`, and the composites whose
first step is one of those; `false` everywhere else, conservatively, for skills whose dependency is real but
less direct — see `HANDOFF.md` for the specific per-skill reasoning) that gates the detector itself
(`AppPresenceDetector::detect` now checks `ctx.requires_frontmost_app && !ctx.app_present`). `LiveStepRunner`
only pays the AX-read cost when a skill's own metadata says it's needed.

**`target_present`.** The original text ("`world.is_current(&resolve_snapshot)` for the step's
previously-resolved target") assumed the generic `LiveStepRunner` could get at a specific skill's
previously-resolved `WorldSnapshot` — it can't; resolution happens inside each skill's own `execute()`, and
`LiveStepRunner` is generic across every skill. Fixed with a new first-class `SkillOutcome.
resolved_target_currency: Option<ObservationCurrency>` field (not buried in skill-specific `data` JSON) that
`click_element`/`type_into_field` populate with the currency they resolved against; `LiveStepRunner`
computes `target_present` via the new `WorldModel::is_current_currency(currency) -> bool` (a currency-only
variant of `is_current`, needing no `Arc<WorldSnapshot>`) whenever `resolved_target_currency` is `Some`, and
leaves it `None` (harmless no-op) otherwise. `CompositeSkill::execute` (`skills/composite/mod.rs`) propagates
the last sub-step's `resolved_target_currency` up to its own outcome, so this also applies to composites
like `click_and_type`/`search_in_browser` (both start with `click_element`), not just `click_element` run
standalone.

`DetectionCtx` keeps its existing plain-bool shape (plus the new `requires_frontmost_app` field) — not
replaced with a snapshot reference — so this stays a pure, synthesized-data-testable structure. `failure.rs`
gained a `requires_frontmost_app` field and several new tests; the existing ones needed `requires_frontmost_
app: true` added to `base_ctx()`'s fixture (matching `click_element`'s real metadata) to keep passing under
the new gating.

---

## 9. Verification integration — implemented (11.5H)

**Before (as of 11.5G, verified by direct code reading, not assumed):** `click_element::verify` already
calls `ctx.world.wait_for_settle()` (migrated in 11.5E) but hand-compares raw currencies
(`after.currency != before`) instead of going through any shared primitive — `WorldSnapshot::changed_since`
(built in 11.5C, `self.currency != prev.currency`) existed but had zero non-test call sites. `before` itself
was redundant: sourced from a `before_currency` field re-derived inside `ClickElementData`'s own JSON
`data`, duplicating what `SkillOutcome.resolved_target_currency` (11.5G) already carries as a first-class
field.

**A correction against this section's original plan, found during implementation:** the plan assumed
Phase 11 had already built a `RunContext.observation_history: Vec<ObservationRef>` field (`docs/skill-
runtime-reliability.md` §6) as an "inert placeholder" ready to be re-typed to `Vec<Arc<WorldSnapshot>>`.
Verified directly: **`RunContext` does not exist anywhere in the shipped code** — it was designed in that
doc but never implemented in Phase 11 (`SkillContext`, `skills/context.rs`, has no `run` field of any kind).
Building the full cross-cutting `RunContext` Phase 11 itself never shipped is out of scope for a World
Model milestone — genuine, unrelated scope creep, not what 11.5H needs. The narrower, real fix below
delivers this section's actual goal (one shared diff primitive, not per-skill hand-rolled comparisons)
without inventing that unbuilt subsystem.

**Also found during implementation:** a full `WorldSnapshot` can't cross a `Skill::verify()` boundary in
general anyway — `CompositeSkill::execute` (`skills/composite/mod.rs`) round-trips every sub-step's
`SkillOutcome` through *real* `serde_json` serialization via `CompositeRecord` (so `CompositeSkill::verify`
can reconstruct it later), and `WorldSnapshot` holds `Instant`s and an `Arc<VisionAnalysis>`/AX-node tree —
not cheaply (or, for `Instant`, meaningfully) serializable. A `#[serde(skip)]` field would silently go
`None` for `click_element` running inside `click_and_type`/`search_in_browser`, a real regression from
today's JSON-safe `before_currency`.

**After:** `WorldSnapshot::changed_since_currency(&self, prev: ObservationCurrency) -> bool` (`world/
snapshot.rs`) is the shared primitive skills actually call — the same comparison `changed_since` already
did, just taking the small, `Copy`, JSON-safe `ObservationCurrency` instead of a full snapshot;
`changed_since(&self, prev: &WorldSnapshot)` now delegates to it (`self.changed_since_currency(prev.
currency)`) rather than duplicating the comparison, so both call shapes stay backed by one method.
`click_element::verify` reads `outcome.resolved_target_currency` directly (no more redundant
`before_currency` in `data`) and calls `after.changed_since_currency(before)` in place of the old inline
`!=`. Behaviorally identical to the pre-11.5H comparison — the value is centralizing it through a
centrally-tested primitive and removing the duplicate JSON field, not changing what "changed" means.

---

## 10. Recovery integration — partially implemented (11.5I, reduced scope — see correction below)

**Before (as of 11.5H, verified by direct code reading, not assumed):** `RecoveryDecision::
ReResolveTarget`'s orchestrator arm (`skills/runtime/orchestrator.rs`, the `if attempt == 0` branch) is
`attempt += 1; continue` — indistinguishable from a bare `Retry`. `click_element::execute` already has its
own inline pre-act currency check (`if !ctx.world.is_current(&snapshot) { Err(Superseded) }`,
`currency_lost` itself was deleted back in 11.5E) — but `type_into_field::execute` has **no such check at
all**, so it could click-and-type against bounds that had gone stale during its own overlay-highlight
presentation.

**A correction against this section's original plan, found during implementation — large enough that the
user was asked how to proceed rather than the agent silently reinterpreting scope:** the original plan (as
quoted in the old "After" text, preserved in git history if ever needed) assumed the orchestrator itself
could call `world.resolve(&intent)` and append to `RunContext.observation_history`. Verified directly, two
independent reasons this is impossible as written:

1. `RunContext` doesn't exist (11.5H already established this — designed in `docs/skill-runtime-
   reliability.md` §6, never built).
2. More fundamentally: `RunOrchestrator<J, E, S>` (`skills/runtime/orchestrator.rs`) is generic over
   `Journal`/`EventSink`/`StepRunner` ports *by design* (Phase 11B's testable-core extraction — it never
   touches a real `AppHandle`/concrete Tauri state, staying purely unit-testable with fakes). It holds no
   `WorldModel` field and talks to skills only through the opaque `StepRunner::run(&skill_name,
   &SkillInput)` port — it structurally cannot call `world.resolve(&intent)`, and has no generic way to
   extract a `TargetIntent` from an arbitrary skill's opaque `SkillInput` regardless (only `click_element`/
   `type_into_field` even have one). Giving the orchestrator a `WorldModel` handle to make this literally
   possible would mean breaking that Phase 11B boundary — a real architectural decision, not a
   correction the agent should make unilaterally.

Given the choice (rebuild the unbuilt `RunContext`, break Phase 11B's port-genericity, or narrow the
scope), the user chose the narrow, real fix below — not the literal original design.

**After (as actually built):** `WorldModel::assert_current(&self, snapshot: &WorldSnapshot) ->
Result<(), WorldError>` (`world/engine.rs`) is the one shared "still safe to act on this" gate, wrapping the
already-existing `is_current` check. Deliberately *not* folded into `resolve()` itself — the whole point is
to catch drift that happens *after* resolving (e.g. during an overlay-highlight presentation), so each
caller checks at its own right-before-act point, not at resolve time. `click_element::execute` now calls it
in place of its old hand-rolled `if !is_current(...)` check (identical behavior, `Superseded` still raised
the same way, now via one centrally-tested method instead of an inline copy); `type_into_field::execute`
gained the same call at its own equivalent point (right before its click), closing the real stale-bounds gap
noted above. `ReResolveTarget` itself is **not** made distinct from `Retry` in this pass — that remains
exactly the orchestrator-arm gap the "Before" text describes, now consciously deferred rather than silently
left stale, since fixing it for real requires the architectural decision above. If the user wants that
addressed later, the two live options are still (a) build a real `RunContext`-equivalent the orchestrator
can own, or (b) give the orchestrator a `WorldModel` handle — both explicit follow-ups, not part of 11.5I.

---

## 11. Production reliability — implemented (11.5J)

World-model-specific concerns — this section is not a repeat of Phase 11's own §7/§8/§10, it is what is
genuinely new for perception specifically:

1. **`WorldModelConfig { stable_wait_timeout, maximum_stable_state_age, max_snapshot_age }`** — the
   validation shape (rejects zero/negative durations at construction) already existed since 11.5B, but
   `max_snapshot_age` was declared and never consulted anywhere (an explicitly documented, deliberate gap
   at the time). Closed for real in 11.5J: `WorldModel::is_current` now also checks
   `snapshot.is_fresh(config.max_snapshot_age)` alongside the existing currency match — a `WorldSnapshot`
   whose screen-state identity still matches but which has simply aged past the budget now fails `is_current`
   (and therefore `assert_current`) too, forcing a fresh `fuse()` rather than acting on arbitrarily old
   AX/vision data just because the screen happens not to have visibly changed since.
2. **Vision-provider failure/timeout handling — found already satisfied, not new code.** Verified by direct
   code reading: both concrete providers (`OllamaVisionProvider`, `OpenAIVisionProvider`,
   `vision/{ollama,openai}_provider.rs`) already wrap their own HTTP call in
   `tokio::time::timeout(self.timeout, ...)` with a 45s `DEFAULT_TIMEOUT`, applied unconditionally at
   construction (not test-only) — so `vision.analyze(...)` was already bounded, one layer below where this
   section originally assumed the wrapper would live. `fuse()`'s existing `Err(err) => fallback` arm (built
   in 11.5B/D) already turns that bounded timeout into the same AX-only fallback path a hard provider error
   takes, logged via the `tracing::warn!` calls already there. No `fuse()`-level timeout wrapper was added —
   it would only duplicate a guarantee that already exists at the more appropriate (per-provider-tunable)
   layer.
3. **Fusion determinism under flaky vision output** — new test,
   `resolution_is_stable_regardless_of_garbage_empty_or_contradictory_vision_summaries`
   (`world/engine.rs`): a fake vision provider returns an empty summary, unrelated garbage text, and a
   summary actively contradicting the AX content, in turn: since `TargetResolver` treats vision as
   re-rank-only over authoritative AX geometry (unchanged, §2.2), all three resolve to the same
   AX-driven target.
4. **Tracing — plain `tracing::debug!`/`warn!` calls, not `#[tracing::instrument]` spans.** Verified by
   direct code reading that `#[tracing::instrument]` has zero existing call sites anywhere in this codebase
   — Phase 11's own tracing work (`skills/runtime/orchestrator.rs`) uses explicit field-style
   `tracing::info!(run_id, seq, skill_name, "...")` calls throughout, not the attribute-macro span style
   this section originally proposed. Matched that established convention instead of introducing a new,
   inconsistent one: `fuse()` now logs once on entry and once on successful completion, each carrying
   `snapshot_id`, `capture_generation`, `stable_state_id` (plus `has_intent`/`resolved` respectively) — since
   `resolve`/`snapshot`/`wait_for_settle` are all thin delegations straight to `fuse()` with no logic of
   their own, logging once inside `fuse()` covers all three public call sites without duplicating spans at
   each wrapper. **Not done, and not currently possible:** threading Phase 11's `execution_id` through this
   logging, as originally proposed. `world::fuse()` is called from deep inside a skill's own `execute()`,
   and nothing plumbs `execution_id`/`run_id` down that far — that's the exact same `RunContext`-shaped gap
   already established as out of scope in 11.5H/11.5I, not a new one. `snapshot_id`/currency alone are what
   `WorldModel`'s own logs can honestly carry today.

---

## 12. Testing strategy

**Unit-testable, no real screen needed (the large majority of this phase):** `world/engine.rs`'s currency/
drift-checkpoint suite is a direct port of `orchestrator.rs`'s existing ~700-line test module — a fake
`vision::provider::VisionProvider` wrapped in a real `VisionPipeline`, a fake `AxSnapshotProvider`, and a
directly-driveable `ScreenStateDetector` — adjusted only to remove the session-scoping half of every
assertion. Every existing "supersession," "capture generation changed," "screen state changed," and
"timeout" test case ports over with minimal changes. Vision-fallback determinism (§11 point 3), snapshot
staleness (§3.2), failure-detector population from a constructed `WorldSnapshot` (§8), and recovery's
re-resolve path via `ScriptedStepRunner` (§10) are all unit-testable the same way Phase 11's own runtime
tests already are — no `AppHandle` involved anywhere in `world::`.

**Needs a human real-device pass** (mirrors the accepted Phase 10/11 boundary — a real `AppHandle`/real
screen is required): an actual Ollama/OpenAI vision call against a live screen; a real AX read of the
frontmost window; one real "plan → world-model resolve with real vision → click" pass end to end, confirming
real vision is genuinely invoked (checked via logs, not a fabricated summary) and the click lands correctly.

**Regression:** all tests green before this phase (1116 passing, per Phase 11's final count) must remain
green after every sub-phase; `cargo check`/`cargo test --lib` run after each of 11.5B–11.5J before moving to
the next.

---

## 13. Out of scope for Phase 11.5

Per the user's explicit decisions (§1.1): `live_share::voice_session::controller::resolve_and_present_target`
and its turn-epoch/overlay machinery (unrelated to the skill engine, risks regressing working production
code); `live_share::LiveShareOrchestrator`/`AppLiveShareRuntime::VisualGuidanceCapability`/the orphaned
Phase 9 automatic-guidance chain (`observation_loop`, `reasoning_planner`, `guidance_decision_engine`,
`guidance_executor` — retained per `live_share/mod.rs`'s own deferral, not deleted to make room for
`world::`); `guidance::GuidanceRegistry` (untouched — the World Model has no session concept). Also out of
scope, matching Phase 11's own boundaries and not reopened here: skill-triggering from chat NLU; real
per-step/per-run timeout defaults (Phase 11E's mechanism, still not turned on); a generic cross-skill undo
mechanism; bringing `CompositeSkill`'s sub-steps into per-step engine journaling.

---

## 14. Milestone-to-section map

| Milestone | Scope | Primary sections | New/changed files |
|---|---|---|---|
| 11.5A | This design document. | All | `docs/world-model.md` |
| 11.5B | `WorldModel` skeleton, sourcing (reused `VisionPipeline`/`ScreenStateDetector`/`AxSnapshotProvider`), snapshot-id allocator. | §2, §4, §5 | `world/mod.rs`, `world/engine.rs` |
| 11.5C | `WorldSnapshot` type, `ObservationCurrency` (moved), staleness/`is_current`. | §3 | `world/snapshot.rs` |
| 11.5D | `fuse()`: real vision + checkpointed drift-checking + `TargetResolver` + fallback. | §4 | `world/engine.rs` |
| 11.5E | Public `WorldModel` API; all-at-once migration off `ObservationService`. | §6 | `world/mod.rs`; `skills/context.rs`, `skills/capability.rs`, `skills/capabilities.rs`, `skills/primitive/click_element.rs`, `skills/composite/type_into_field.rs`, `skills/planner.rs`; delete `skills/observation.rs` |
| 11.5F | Planner world-digest injection. | §7 | `skills/planner.rs`, `skills/engine.rs` |
| 11.5G | `DetectionCtx` populated via new `WorldModel::ax_present`/`is_current_currency`; `AppPresenceDetector` re-enabled and gated on new `SkillMetadata::requires_frontmost_app`; `TargetDisappearedDetector` made real via new `SkillOutcome::resolved_target_currency`. | §8 | `skills/runtime/{step_runner,failure}.rs`, `skills/metadata.rs`, `skills/result.rs`, `world/engine.rs`, every skill's metadata literal, `click_element.rs`/`type_into_field.rs`/`composite/mod.rs` |
| 11.5H | Verification via shared snapshot-diff. `RunContext.observation_history` turned out not to exist in shipped code (Phase 11 designed it, never built it) — not built here either; see §9's correction note. | §9 | `world/snapshot.rs`, `skills/primitive/click_element.rs` (verify) |
| 11.5I | Reduced scope, by explicit user decision (§10's correction note): the orchestrator can't own this centrally without either the unbuilt `RunContext` or breaking Phase 11B's port-genericity. Built instead: one shared `WorldModel::assert_current` gate, applied to both `click_element` (already had it inline) and `type_into_field` (previously had no currency check at all — a real gap, now closed). `ReResolveTarget` vs. bare `Retry` remains undifferentiated, consciously deferred. | §10 | `world/engine.rs`, `skills/primitive/click_element.rs`, `skills/composite/type_into_field.rs` |
| 11.5J | `max_snapshot_age` enforcement (real gap, now closed); vision-provider timeout found already satisfied at the provider layer (no new code); fusion-determinism test added; plain field-style `tracing::debug!` in `fuse()` (not `#[instrument]` — matches Phase 11's own established convention; `execution_id` correlation not possible, same `RunContext` gap as 11.5H/I). | §11 | `world/engine.rs` |
| 11.5K *(testing, cross-cutting)* | Ports the reference test suite; adds fallback/staleness/integration tests. | §12 | `world/engine.rs` tests, `skills/runtime/*` tests |

Each milestone gets explicit go-ahead before implementation, exactly as Phase 11 was staged;
`cargo check`/`cargo test --lib` stay green after every milestone.
