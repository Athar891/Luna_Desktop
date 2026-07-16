//! `SkillContext` — the bundle of shared handles every `Skill` gets, assembled once at startup
//! and cloned per run. See `docs/skill-engine.md` §3.4.
//!
//! Implementation note vs. the architecture doc's illustrative sketch: `db` is exposed as
//! `ctx.db_state()` (a fresh `tauri::State<'_, DbState>` lookup via the held `AppHandle`) rather
//! than a stored `Arc<DbState>` — `DbState` wraps a plain `Mutex<Connection>` (not already
//! `Arc`-backed) and every existing command in this codebase already re-derives its `State`
//! per-call the same way; this avoids introducing a second, parallel database handle type.

use std::sync::Arc;

use tauri::{AppHandle, Manager};

use crate::coordinate_mapping::CoordinateMapper;
use crate::db::DbState;
use crate::input::InputSynthesizer;
use crate::overlay::OverlayManager;

use super::runtime::CancelToken;
use crate::world::WorldModel;

/// Cloned into every skill invocation. Reuses the exact `coordinate_mapper`/`overlay` instances
/// already constructed in `lib.rs`'s `.setup()` — the Skill Engine never builds a second copy of
/// either.
pub struct SkillContext {
    pub app: AppHandle,
    pub ollama: reqwest::Client,
    pub world: Arc<WorldModel>,
    pub coordinate_mapper: Arc<CoordinateMapper>,
    pub overlay: Arc<OverlayManager>,
    pub input: Arc<dyn InputSynthesizer>,
    /// Cooperative cancellation, checked at every lifecycle boundary (before `validate`, before
    /// `execute`, before advancing to the next step) — the same discipline as
    /// `guidance::GuidanceSession::stop_flag`, now carrying a reason (§7 of `docs/skill-runtime-
    /// reliability.md`) instead of a bare `Arc<AtomicBool>`.
    pub cancel: CancelToken,
}

impl SkillContext {
    pub fn db_state(&self) -> tauri::State<'_, DbState> {
        self.app.state::<DbState>()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}
