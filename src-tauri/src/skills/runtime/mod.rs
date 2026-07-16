//! The testable execution core — `SkillEngine`'s orchestration logic, extracted behind trait
//! object "ports" so it never touches a real `tauri::AppHandle`. See
//! `docs/skill-runtime-reliability.md` §2.
//!
//! `SkillEngine` (`skills/engine.rs`) remains the composition root: it still holds the real
//! `AppHandle`, still owns the single-active-run `Mutex<Option<ActiveRun>>`, and still exposes the
//! exact same public API. What used to be `SkillEngine::run`/`execute_step`/`try_step`'s inline
//! logic now lives in `RunOrchestrator`, generic over `Journal`/`EventSink`/`StepRunner` — three
//! narrow traits capturing exactly what the orchestration loop needs from the outside world. A
//! production run wires `DbJournal`/`TauriEventSink`/`LiveStepRunner` (all real, `AppHandle`-backed);
//! a unit test wires `InMemoryJournal`/`RecordingEventSink`/`ScriptedStepRunner` instead — no Tauri
//! runtime required. This is what resolves the Phase 10 testability gap documented in
//! `HANDOFF.md` §3.3 without retrofitting `R: Runtime` generics through `SkillContext` itself
//! (rejected there as disproportionate; reaffirmed in `docs/skill-runtime-reliability.md` §2.1).

pub mod cancel;
pub mod clock;
pub mod failure;
pub mod journal;
pub mod orchestrator;
pub mod ports;
pub mod reconcile;
pub mod step_runner;

pub use cancel::CancelToken;
pub use clock::{Clock, SystemClock};
pub use failure::{Checkpoint, DetectionCtx, FailureDetector, FailureDetectorSet};
pub use journal::DbJournal;
pub use orchestrator::RunOrchestrator;
pub use ports::{EventSink, Journal, StepRunner};
pub use reconcile::reconcile_orphaned_runs;
pub use step_runner::{LiveStepRunner, TauriEventSink};

#[cfg(test)]
pub mod fakes;
