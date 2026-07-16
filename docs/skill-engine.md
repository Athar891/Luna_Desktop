# Skill Engine & Computer Control Foundation — Software Architecture Document

**Status:** Draft — governs Phase 10 (10A–10I) implementation, not yet built.
**Owner:** Phase 10 — Skill Engine & Computer Control Foundation
**Relates to:** `src-tauri/src/skills/` (new), `src-tauri/src/input/` (new), `src-tauri/src/workmode/`, `src-tauri/src/guidance/mod.rs`, `src-tauri/src/target_resolver/`, `src-tauri/src/coordinate_mapping/`, `src-tauri/src/overlay/`, `src-tauri/src/platform/`, `src-tauri/src/live_share/`, `src-tauri/src/commands/permissions.rs`, `src-tauri/src/commands/activity.rs`.

This document is the single source of truth for how the Skill Engine is built. It must be read (and disagreements resolved) before any 10B code lands. Milestones 10B–10I implement exactly what is specified here; if implementation needs to diverge, this document is updated first.

---

## 1. Problem statement

Luna today can **observe and guide** (Live Share, real-time voice guidance) and **mutate the world in exactly one narrow, hand-built place** (`workmode/` — LLM-assisted file organization). Every other "action" (`commands/actions.rs`: reminders, file search, note creation, smart-home toggles) is a bespoke `#[tauri::command]` with no shared lifecycle, no registry, no verification step, and no risk model. There is **no general execution runtime** and **no actuation layer** — nothing in the codebase clicks, types, launches an app, or synthesizes input. `platform/` reads the accessibility tree; `overlay/` draws highlights; neither one ever touches the mouse or keyboard, and both explicitly disclaim doing so in their module docs.

Phase 10 introduces the **Skill Engine**: the one execution runtime all future computer capabilities are built on. Every computer action becomes a **Skill** — one responsibility, a standard lifecycle, permission-aware, self-verifying, safely recoverable. Planning (deciding *what* to do) is architecturally separated from execution (deciding *how* to do it safely), so the reasoning layer can evolve independently of how actions actually get carried out.

---

## 2. Architecture overview

```
chat request ──► SkillPlanner (local Ollama, closed-vocab over CAPABILITIES)
                      │  emits Plan { steps: [CapabilityInvocation{ capability, params }] }
                      ▼
   ┌────────── Capability Layer (CapabilityRegistry) ──────────┐
   │  resolve(capability, params, &ObservationService)          │
   │    → Vec<SkillStep>   (may pick platform-specific/fallback)│
   └───────────────────────────────────────────────────────────┘
                      ▼
                 SkillEngine  ── single-active-run discipline (models GuidanceRegistry)
                      │  per step: permission-gate ► validate ► [preview/highlight] ►
                      │            execute ► verify ► recover? ► journal ► emit skill:step
                      ▼
   ┌──────────────── trait Skill ────────────────┐    packages:
   │ metadata() validate() execute() verify() recovery()  skills/primitive/*
   └──────────────────────────────────────────────┘       skills/composite/*
         reuses via SkillContext (Arc handles):
   ObservationService (unified perception) · InputSynthesizer (NEW) ·
   permissions::is_granted · coordinate_mapping::CoordinateMapper · overlay::OverlayManager ·
   activity::record · DbState · ollama::generate
              │ ObservationService wraps ▼
   target_resolver::TargetResolver · platform (AX) · capture · screen_state · vision
```

### 2.1 Three layering commitments

1. **The planner names *what*; the engine and skills decide *where/how*.** This mirrors the coordinate-free contract already enforced in `live_share/voice_session/tools.rs` ("Coordinates are never part of this protocol") and `workmode/plan.rs` ("the model never sees or produces individual file paths"). The planner never emits a coordinate, a file path, or a key sequence — only a capability name and schema-validated semantic parameters.

2. **The Capability Layer decouples the planner's vocabulary from concrete skills.** The planner reasons over **capabilities** — stable, semantic contracts like `activate_ui_element` or `organize_files` — never over skill implementations directly. A capability resolves, at execution time, into one or more concrete `SkillStep`s, and may consult live observation to pick a platform-specific skill or a fallback. This indirection is what lets Luna scale from a handful of skills to hundreds without the planner's contract — or anything upstream of it — ever changing shape.

3. **Skills read the world only through the Observation Service.** No skill wires `capture`, `screen_state`, `platform`, or `target_resolver` directly. One service owns snapshotting, resolution, and settle-detection, so every skill gets the same currency guarantees and the same failure vocabulary for free.

### 2.2 Reuse map

| Concern | Reused as-is | New in Phase 10 |
|---|---|---|
| Permission gating | `commands::permissions::is_granted(conn, category, scope)`, `(category, scope)` model, `PermissionModal`/`permissionStore` | `computer_control` category + scopes |
| Audit trail | `commands::activity::record(conn, icon, text)` | — |
| Persistence | `db::DbState`, `MIGRATIONS` runner idiom | `migrations/0010_skills.sql` |
| Local LLM | `ollama::generate`, `commands::chat::DEFAULT_MODEL` | — |
| Plan/execute/journal pattern | `workmode::{plan, execute, validate}` structure | `skill_runs`/`skill_steps` journal |
| Path safety | `workmode::validate::resolve_within_root`, `MAX_OPS` | `MAX_STEPS` (engine-level analog) |
| Cancellable single-run lifecycle | `guidance::GuidanceRegistry` (`replace`/`stop`/`stop_and_join`) | `SkillEngine` (same shape, different payload) |
| UI perception | `target_resolver::TargetResolver`, `platform::{read_*, ax_trusted}`, `capture`, `screen_state` | `ObservationService` (unifying wrapper) |
| Screen coordinate mapping | `coordinate_mapping::CoordinateMapper::map_target` | — |
| Visual confirmation | `overlay::OverlayManager` | — |
| Failure classification | `commands::live_share_session::LiveShareStepErrorKind` (taxonomy pattern) | `SkillError` (extends the pattern) |
| Actuation | *(none existed)* | `input::InputSynthesizer` (CGEvent via `objc2-core-graphics`) |

---

## 3. Core type vocabulary

All types below live in `src-tauri/src/skills/` unless noted. Every type is `Send + Sync` where it crosses an `async` boundary, matching the rest of the codebase's Tokio usage.

### 3.1 `Skill` trait (`skills/mod.rs` / per-skill files)

```rust
#[async_trait]
pub trait Skill: Send + Sync {
    fn metadata(&self) -> &SkillMetadata;

    /// Re-checked immediately before every execution attempt, never trusted from an earlier
    /// planning pass — mirrors workmode::validate's "approval can arrive arbitrarily later"
    /// discipline.
    async fn validate(&self, input: &SkillInput, ctx: &SkillContext) -> Result<(), SkillError>;

    async fn execute(&self, input: &SkillInput, ctx: &SkillContext) -> Result<SkillOutcome, SkillError>;

    /// The engine will not mark a step `verified` until this returns `Verified`.
    async fn verify(&self, input: &SkillInput, out: &SkillOutcome, ctx: &SkillContext) -> VerificationResult;

    /// Default: no recovery strategy (a failure is terminal for this skill).
    fn recovery(&self) -> Option<Arc<dyn RecoveryStrategy>> { None }
}
```

A skill is exactly one responsibility (per the phase brief's guiding principle). Multi-step behavior belongs to `CompositeSkill` (§6), never to a single `Skill` impl doing several unrelated things internally.

### 3.2 `SkillMetadata` (`skills/metadata.rs`)

```rust
pub struct SkillMetadata {
    pub name: &'static str,
    pub description: &'static str,
    pub category: &'static str,          // groups skills for UI/permission display
    pub risk: RiskLevel,
    pub permission: PermissionSpec,       // (category, scope-template) for permissions::is_granted
    pub input_schema: serde_json::Value,  // JSON Schema, validated in `validate()`
    pub reversible: bool,
    pub platforms: PlatformSupport,       // { macos: bool, windows: bool }
}

pub enum RiskLevel { ReadOnly, Reversible, Destructive }
```

`RiskLevel` is a **net-new concept**: today the codebase encodes risk only implicitly by permission category. It exists explicitly here because the engine's safety flow (§7) branches on it directly — `ReadOnly` skips consent beyond AX trust; `Destructive` requires preview + highlight + explicit approval.

### 3.3 Input / outcome / error (`skills/result.rs`)

```rust
pub struct SkillInput(pub serde_json::Value);          // validated against SkillMetadata::input_schema

pub struct SkillOutcome {
    pub status: OutcomeStatus,                          // Success | Partial
    pub human_summary: String,                          // for activity::record + chat surfacing
    pub data: serde_json::Value,                        // structured result, skill-specific
    pub effects: Vec<Effect>,                            // what changed (for verify()/undo bookkeeping)
}

pub enum VerificationResult {
    Verified,
    Unverified { reason: String },   // could not confirm either way — not a failure
    Failed { reason: String },
}

#[derive(Debug, thiserror::Error)]
pub enum SkillError {
    #[error("permission not granted: {0}")]
    PermissionDenied(String),
    #[error("input validation failed: {0}")]
    ValidationFailed(String),
    #[error("precondition not met: {0}")]
    PreconditionFailed(String),
    #[error("no confident match found (best confidence: {best_confidence:?})")]
    TargetNotFound { best_confidence: Option<f64> },
    #[error("ambiguous match: best={best_confidence:.3} second={second_confidence:.3}")]
    TargetAmbiguous { best_confidence: f64, second_confidence: f64 },
    #[error("execution failed: {0}")]
    ExecutionFailed(String),
    #[error("verification failed: {0}")]
    VerificationFailed(String),
    #[error("cancelled")]
    Cancelled,
    #[error("unsupported on this platform")]
    PlatformUnsupported,
    #[error("timed out: {0}")]
    Timeout(String),
    /// Expected, transient currency loss (screen/state changed under the step) — never treated
    /// as a failure by the engine. Mirrors `LiveShareError::CaptureGenerationChanged` /
    /// `VisualContextFailure::Superseded`.
    #[error("superseded: {0}")]
    Superseded(String),
}
```

`TargetNotFound`/`TargetAmbiguous` deliberately mirror `TargetResolverError::{NoMatch, Ambiguous}` field-for-field — they carry the confidence evidence a recovery strategy or a human needs, exactly as `target_resolver`'s own docs anticipate ("a future orchestrator [can] apply its own policy — e.g. medium confidence → ask the user").

### 3.4 `SkillContext` (`skills/context.rs`)

A bundle of `Arc` handles assembled once at startup and cloned per run — never rebuilt per skill:

```rust
pub struct SkillContext {
    pub app: tauri::AppHandle,
    pub db: Arc<DbState>,
    pub ollama: reqwest::Client,
    pub observe: Arc<ObservationService>,           // the ONLY perception entrypoint
    pub coordinate_mapper: Arc<CoordinateMapper>,    // the same instance built in lib.rs
    pub overlay: Arc<OverlayManager>,                // the same instance built in lib.rs
    pub input: Arc<dyn InputSynthesizer>,
    pub cancel: Arc<AtomicBool>,                     // cooperative cancellation, checked every step
}
```

`coordinate_mapper` and `overlay` are the **exact instances** already constructed in `lib.rs`'s `.setup()` (today feeding `LiveShareState`) — the Skill Engine does not build a second copy of either.

---

## 4. The Observation Service (`skills/observation.rs`) — retired, see Phase 11.5

**Retirement note:** `ObservationService` (this section's original design, kept below verbatim for
history) was replaced in Phase 11.5 by `world::WorldModel` (`docs/world-model.md`), which fixes the
"vision wired in a later phase" gap this section already flagged as a known limitation — `WorldModel`
calls real `vision::VisionPipeline` evidence instead of echoing the target description back as fake
`VisionAnalysis`, and adds proper currency/staleness tracking this service never had. `skills/
observation.rs` no longer exists; `SkillContext.observe: Arc<ObservationService>` is now
`SkillContext.world: Arc<WorldModel>`. Read `docs/world-model.md` for the current design — this
section is retained only as the historical record of Phase 10's original, simpler design.

The unified perception read-API. No skill or capability touches `capture`, `screen_state`, `platform`, or `target_resolver` directly.

```rust
pub struct ObservationService {
    resolver: Arc<TargetResolver>,
    platform_ax: /* platform module's free functions, wrapped */,
    capture: Arc<CaptureManager>,
    screen_state: Arc<ScreenStateDetector>,
    // vision: Arc<dyn VisionPipeline> — wired in a later phase; None-safe fallback until then
}

impl ObservationService {
    /// Frontmost window's AX tree, via `platform::read_focused_window_tree_of_frontmost_app`.
    pub async fn ui_snapshot(&self) -> Result<UiSnapshot, ObserveError>;

    /// Wraps `TargetResolver::resolve` — NL intent + current AX nodes → a confident `ResolvedTarget`
    /// or a classified `TargetResolverError` (mapped straight into `SkillError::{TargetNotFound,
    /// TargetAmbiguous}`).
    pub async fn resolve(&self, intent: &TargetIntent) -> Result<ResolvedTarget, TargetResolverError>;

    /// Wraps `screen_state::ScreenStateDetector` — blocks until the screen is visually stable.
    /// This is `screen_state`'s **first production consumer**; it is currently constructed only
    /// in its own tests.
    pub async fn wait_for_settle(&self) -> Result<StableScreenState, ObserveError>;

    /// Wraps `capture::CaptureManager::latest_frame`.
    pub async fn latest_frame(&self) -> Option<Arc<CapturedFrame>>;
}
```

**Currency model.** The service carries forward the same four-layer correlation identity documented in `live_share/mod.rs` (`session_id` / `observation_request_id` / `vision_request_id` / `stable_state_id`+`frame_sequence`), so a skill's `verify()` can prove its target still matches the live screen rather than a stale one. Each layer's monotonic ID uses the existing `allocate_id` compare-exchange idiom found throughout `live_share/`. A currency mismatch surfaces as `SkillError::Superseded`, not a generic failure — the engine's recovery framework (§8) treats it as expected and retries or re-resolves rather than aborting the run.

**Why this exists as its own layer** (rather than each skill importing `target_resolver`/`platform` directly): it is the single place that can add caching, batching, or a real vision backend later without touching every skill that currently reads AX/vision state — and it is what makes fake-backend unit testing of skills tractable (`FakeObservationService` for `skills/*` tests, mirroring `FakeInputSynthesizer`).

---

## 5. The Capability Layer (`skills/capability.rs`)

The semantic indirection between planner and engine.

```rust
pub struct CapabilityDescriptor {
    pub name: &'static str,
    pub description: &'static str,
    pub params_schema: serde_json::Value,
}

#[async_trait]
pub trait Capability: Send + Sync {
    fn descriptor(&self) -> &CapabilityDescriptor;

    /// Resolve one capability invocation into concrete skill steps. May consult live
    /// observation to choose a platform-specific skill, degrade to a fallback, or expand into
    /// a short deterministic sequence (e.g. `open_app_and_click` = launch_app + wait + click).
    async fn resolve(
        &self,
        params: &serde_json::Value,
        obs: &ObservationService,
    ) -> Result<Vec<SkillStep>, SkillError>;
}

pub struct CapabilityRegistry {
    capabilities: HashMap<String, Arc<dyn Capability>>,
}

impl CapabilityRegistry {
    pub fn register(&mut self, cap: Arc<dyn Capability>);
    pub fn get(&self, name: &str) -> Option<&Arc<dyn Capability>>;

    /// The CLOSED VOCABULARY the planner is shown — capability descriptors only, never skill
    /// names or implementation details. This is the contract that stays stable as the skill
    /// library grows from a handful of skills to hundreds.
    pub fn describe_for_planner(&self) -> serde_json::Value;
}
```

Example: capability `activate_ui_element` (params: `{ description: string }`) resolves today to a single `click_element` `SkillStep`; if a keyboard-navigation skill is added later, the same capability could resolve to `click_element` or a `keyboard_activate` skill depending on what `obs.ui_snapshot()` reports about the focused element — **without the planner ever knowing a new skill exists.**

The `SkillRegistry` (§6) below is *not* what the planner sees. It is an implementation detail one layer beneath capabilities.

---

## 6. Skill registry, packages, and composition

### 6.1 `SkillRegistry` (`skills/registry.rs`)

```rust
pub struct SkillRegistry {
    skills: HashMap<String, Arc<dyn Skill>>,
}

impl SkillRegistry {
    pub fn register(&mut self, skill: Arc<dyn Skill>);
    pub fn get(&self, name: &str) -> Option<&Arc<dyn Skill>>;
    pub fn list(&self) -> Vec<SkillMetadata>;   // discovery — used by UI, debugging, docs
}
```

Skills are registered at startup inside `.setup()`, alongside every other piece of managed state — no dynamic loading, no codegen, no plugin discovery. This matches the codebase's existing all-manual, compile-time `generate_handler!` convention; the Skill Engine does not attempt to make registration "smarter" than the rest of the app.

### 6.2 Package organization (established from day one, not retrofitted)

```
src-tauri/src/skills/
  mod.rs  metadata.rs  context.rs  result.rs  registry.rs  engine.rs
  observation.rs   capability.rs   planner.rs
  primitive/   mod.rs + one file per primitive skill   (10C)
  composite/   mod.rs + one file per composite skill   (10D)
```

A **primitive** skill has no sub-skill dependencies and touches exactly one system boundary (AX read, one fs move, one click, one app launch). A **composite** skill's `execute` drives an ordered list of other skills through the engine itself:

```rust
pub struct CompositeSkill {
    metadata: SkillMetadata,           // risk = max(sub-skill risks)
    steps: Vec<Arc<dyn Skill>>,
}
// execute(): runs each sub-skill's full validate→execute→verify in order via the same
// SkillContext; verify() is the conjunction of every sub-skill's VerificationResult.
```

This is the mechanism by which "higher-level features emerge from composing simple skills rather than implementing specialized one-off automation" (the phase brief's guiding principle) — and it is also the natural resolution target for a multi-step `Capability`.

---

## 7. The `SkillEngine` (`skills/engine.rs`)

Models `GuidanceRegistry`'s single-active-run discipline and `workmode`'s journaling, combined.

```rust
pub struct SkillEngine {
    active: tokio::sync::Mutex<Option<ActiveRun>>,   // tokio::sync::Mutex: held across .await
    registry: Arc<SkillRegistry>,
    capabilities: Arc<CapabilityRegistry>,
    stop_timeout: Duration,
}
```

- **At most one active run**, enforced via the same `replace`/`stop`/`stop_and_join` pattern as `GuidanceRegistry`: replacing a run atomically stops-and-joins the previous one under one lock acquisition (no window where two runs are both "active"); `stop_and_join` races the task's `JoinHandle` against `stop_timeout` and aborts on timeout as a fallback.
- **`run_single(skill_name, input, mode)`** and **`run_plan(plan: Vec<CapabilityInvocation>, mode)`** — the latter first resolves each `CapabilityInvocation` through `CapabilityRegistry::resolve` into concrete `SkillStep`s, then executes sequentially.
- **Per-step pipeline:** `permissions::is_granted` gate → `skill.validate()` (re-checked here, not trusted from planning time) → if `RiskLevel::Destructive` and `mode == Preview`: resolve target, `overlay.show(...)`, await explicit user approval before proceeding → `skill.execute()` → `skill.verify()` → on a classified `SkillError`, consult `skill.recovery()` (§8) → journal the step's terminal status → emit a `skill:step` Tauri event tagged with `run_id` (mirroring `guidance:step`'s `session_id` tagging, so the frontend can discard stale events from a run it has moved past).
- **`MAX_STEPS`** (mirrors `workmode::validate::MAX_OPS = 500`) caps blast radius per run.
- **Cancellation** is cooperative: `ctx.cancel` (`Arc<AtomicBool>`) is checked at every lifecycle boundary — before `validate`, before `execute`, before advancing to the next step — the same discipline as `GuidanceSession::stop_flag`.

### 7.1 Journaling (`migrations/0010_skills.sql`)

Mirrors `migrations/0007_workmode.sql` exactly in shape:

```sql
CREATE TABLE IF NOT EXISTS skill_runs (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  kind       TEXT NOT NULL,              -- 'single' | 'plan'
  request    TEXT,
  mode       TEXT NOT NULL,              -- 'auto' | 'preview'
  status     TEXT NOT NULL DEFAULT 'planned',
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS skill_steps (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  run_id      INTEGER NOT NULL REFERENCES skill_runs(id) ON DELETE CASCADE,
  seq         INTEGER NOT NULL,
  skill_name  TEXT NOT NULL,
  input_json  TEXT NOT NULL,
  risk        TEXT NOT NULL,
  status      TEXT NOT NULL DEFAULT 'planned',  -- planned|running|done|verified|failed|skipped|cancelled
  outcome_json TEXT,
  error       TEXT,
  created_at  TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_skill_steps_run ON skill_steps(run_id);
```

Registered as `("0010_skills", include_str!("../../migrations/0010_skills.sql"))`, appended to `db::MIGRATIONS`. Just as in `workmode`, journaling **is** the dry-run/preview mechanism: a `plan`'s steps exist as `planned` rows before anything executes, so Preview Mode can show them and Auto Mode can run them immediately — same split, same tables shape, new content.

### 7.2 Command surface (`commands/skills.rs`)

`skill_list`, `skill_describe(name)`, `skill_plan(request, mode)`, `skill_run(name, input_json, mode)`, `skill_run_plan(run_id, mode)`, `skill_cancel(run_id)`, `skill_get_run(run_id)`. Every command re-checks `permissions::is_granted` at entry (defense-in-depth — the backend never trusts that the frontend already asked) and calls `activity::record` on completion, exactly like every existing risky command.

---

## 8. Verification & Recovery Framework

**Verification** is not optional or advisory — the engine will not mark a step `verified` until `skill.verify()` returns `VerificationResult::Verified`. Verifiers read the world exclusively through `ctx.observe`:
- `click_element` → `observe.wait_for_settle()` shows the expected screen change, or the clicked target no longer resolves (consistent with having been activated).
- `launch_app` → the app appears frontmost in `observe.ui_snapshot()`.
- `move_files` → destination exists, source no longer does (reusing `workmode`'s own verification-by-inspection idiom).

**Recovery:**

```rust
pub trait RecoveryStrategy: Send + Sync {
    fn on_failure(&self, err: &SkillError, step_ctx: &StepContext) -> RecoveryAction;
}

pub enum RecoveryAction { RetryOnce, ReResolveTarget, AskUser, Abort }
```

Default policy, consulted by the engine whenever a step's `SkillError` is classified:
- `TargetAmbiguous` / `TargetNotFound` → `AskUser` — surfaces the confidence/evidence fields directly, exactly the hook `target_resolver`'s own docs anticipate for "a future orchestrator... e.g. medium confidence → ask the user."
- `Superseded` (currency loss — the screen changed mid-step) → `RetryOnce`, treated as **expected/transient, not failure** — mirrors `VisualContextFailure::Superseded` and `LiveShareStepMapping::Discard` in the existing Live Share code, which explicitly do not count currency loss against a run.
- Everything else without an explicit skill-provided `RecoveryStrategy` → `Abort` (the trait's `recovery() -> None` default).

---

## 9. Permission & Safety Framework

- **New permission category `computer_control`**, scoped per surface (e.g. per-app for click/type skills). Every actuating skill's `validate()` calls `permissions::is_granted(conn, "computer_control", scope)` — re-checked at the top of every run, never assumed from an earlier grant, matching `workmode`'s and `commands::actions::search_files`'s existing pattern.
- **Frontend:** add a `computer_control` entry to `CATEGORY_META` in `src/components/PermissionModal.tsx`; route consent through the existing `src/state/permissionStore.ts` `request(category, scope, description)` flow (Allow / Just once / Deny, with "revoke anytime in the Privacy dashboard" — unchanged UX, new category).
- **Risk-tiered safety flow:** `RiskLevel::Destructive` steps require, in Preview Mode: resolve target → `overlay.show(...)` (visually confirm what is about to be acted on) → explicit user approval → only then `execute()`. `ReadOnly` skills skip consent beyond AX trust. `RiskLevel::Reversible` sits in between (consent required, no highlight-and-hold gate).
- **`MAX_STEPS`** blast-radius cap per run (mirrors `workmode::validate::MAX_OPS`).
- **`validate()` immediately before `execute()`**, every step, every run — never only at plan time — because approval in Preview Mode can arrive arbitrarily long after the plan was generated (the exact lesson `workmode::validate::resolve_within_root`'s own doc comment states).
- **LLM authority containment:** the planner (§10) only ever emits a capability name plus params validated against that capability's closed `params_schema` — never a raw coordinate, file path, or key sequence. This is the same "the model can only get *which* wrong, never *where exactly*" containment `workmode::plan` already uses. (Historical note: this params-schema validation claim was accurate as *design intent* from Phase 10 onward but not actually implemented until Phase 12D — `skills::planner::validate_plan` only checked the capability *name* until then. Real enforcement landed via `skills::capability::validate_against_schema`, `docs/intelligent-planner.md` §6/§1.)

---

## 10. Planner integration (local Ollama)

`skills/planner.rs`, driven by `skill_plan`. Mirrors `workmode/plan.rs`'s shape precisely, with **capabilities** as the closed vocabulary instead of skills:

1. Prompt the local model (`ollama::generate`, `commands::chat::DEFAULT_MODEL`) with `capability_registry.describe_for_planner()` as the only vocabulary offered.
2. The model may only return `{ "steps": [{ "capability": "...", "params": { ... } } ] }` — parsed with `workmode`'s brace-depth-aware `extract_json`, then a **validate-then-retry-once** loop (reject any step naming an unknown capability or failing its `params_schema`; ask once more; fall back conservatively if the retry also fails).
3. The result is journaled immediately as a `kind='plan'` `skill_run` with `planned` steps (§7.1) — this **is** the dry-run. Preview Mode returns it for approval before `skill_run_plan`; Auto Mode calls `skill_run_plan` right away.

This keeps the local-first, privacy-first stance: computer-control reasoning never leaves the machine, and the model's authority is narrowed to picking from a closed, schema-validated vocabulary exactly as `workmode`'s planner already proves works safely.

---

## 11. Platform abstraction rules

Every OS-touching primitive introduced in Phase 10 follows the established `trait + macos-real + <os>-unsupported-stub` shape already used by `capture::CaptureBackend`, `overlay::NativeOverlayBackend`, and `coordinate_mapping::DisplayTopologyProvider`:

```
src-tauri/src/input/
  mod.rs       # trait InputSynthesizer + shared types (DisplayPoint, MouseButton, Key, Modifiers, InputError)
  macos.rs     # #[cfg(target_os = "macos")] — CGEventPost via objc2-core-graphics
  windows.rs   # #[cfg(not(target_os = "macos"))] — mirrors every signature, returns PlatformUnsupported
```

`macos.rs` uses the **existing** `objc2-core-graphics` dependency (already pinned in `Cargo.toml` for `coordinate_mapping::macos`) with its `CGEvent`/`CGEventTypes` feature added — not the separate, unmaintained `core-graphics` crate — keeping one consistent binding family for all Core Graphics access in the codebase. Synthetic input requires **AX trust** (`platform::ax_trusted()` already gates exactly this on macOS); `InputSynthesizer::click`/`type_text`/`key` return `SkillError::PlatformUnsupported` or a permission error if untrusted, never silently no-op. A `FakeInputSynthesizer` (records calls, produces zero real OS effects) is the test double for all skill/engine unit tests.

**Correction from this document's original draft, confirmed against Apple's `CGEvent` docs during 10C implementation:** `CGEvent`'s mouse APIs operate in the same **global** coordinate space `platform::BoundingBox`/AX already use (points, origin at the primary display's top-left) — *not* the per-display-**local** space `CoordinateMapper::map_target`'s `OverlayGeometry::target_local_bounds` produces (that space exists to position the highlight *window*, a different consumer). A click point is therefore built directly from the center of a `ResolvedTarget.bounds` (its `BoundingBox`, already in the correct global space) as a `DisplayPoint` — never from `target_local_bounds`, which would silently click the wrong location on any non-primary display. `CoordinateMapper::map_target` is still used, unchanged, for the overlay highlight itself.

---

## 12. Out of scope for Phase 10

Per the phase brief: hundreds of computer actions, autonomous planning beyond the closed-vocabulary capability planner, browser-specific or IDE-specific automation, long-term memory, cloud integrations, and autonomous agents. 10H ships a **curated, modest** production skill set to prove breadth is possible, not to achieve it — expanding the library is explicitly a job for phases after this one, made possible by (and not requiring redesign of) the architecture specified here.

---

## 13. Milestone-to-section map

| Milestone | Primary sections |
|---|---|
| 10B — Core Skill Runtime | §3 (types), §4 (Observation Service), §5 (Capability Layer), §6.1 (registry), §7 (engine + journaling) |
| 10C — Primitive Skills + Actuation | §6.2 (primitive package), §11 (platform abstraction) |
| 10D — Composite Skills | §6.2 (composite package) |
| 10E — Planner Integration | §10 |
| 10F — Verification & Recovery | §8 |
| 10G — Permission & Safety | §9 |
| 10H — Production Computer Skills | §6.2, §12 |
| 10I — End-to-End Task Execution | §7.2 (commands) + frontend wiring |
