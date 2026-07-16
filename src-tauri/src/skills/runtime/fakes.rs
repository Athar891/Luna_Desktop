//! Test doubles for `RunOrchestrator` — no `AppHandle`, no real Tauri runtime. `InMemoryJournal`
//! runs real SQL against `rusqlite`'s `:memory:` mode (proving journaling logic without mocking SQL
//! semantics away); `RecordingEventSink` and `ScriptedStepRunner` are hand-written fakes, matching
//! this codebase's established `FakeInputSynthesizer` convention (`input/mod.rs`) rather than a mock
//! framework. See `docs/skill-runtime-reliability.md` §11.1.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use rusqlite::{params, Connection, OptionalExtension};

use crate::skills::engine::{RunSummary, SkillProgressPayload, SkillStepPayload, StepResult};
use crate::skills::recovery::RecoveryStrategy;
use crate::skills::result::{SkillError, SkillInput, SkillOutcome, VerificationResult};

use super::clock::Clock;
use super::ports::{EventSink, Journal, StepRunner};

// Mirrors `migrations/0010_skills.sql` + `migrations/0011_skill_runtime.sql` post-migration, in one
// shot (an in-memory test DB has no migration history to replay incrementally).
const SCHEMA: &str = "
CREATE TABLE skill_runs (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  kind       TEXT NOT NULL,
  request    TEXT,
  mode       TEXT NOT NULL,
  status     TEXT NOT NULL DEFAULT 'planned',
  created_at TEXT NOT NULL DEFAULT (datetime('now')),
  execution_id TEXT,
  started_at TEXT,
  finished_at TEXT,
  updated_at TEXT
);
CREATE TABLE skill_steps (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  run_id      INTEGER NOT NULL REFERENCES skill_runs(id) ON DELETE CASCADE,
  seq         INTEGER NOT NULL,
  skill_name  TEXT NOT NULL,
  input_json  TEXT NOT NULL,
  risk        TEXT NOT NULL,
  status      TEXT NOT NULL DEFAULT 'planned',
  outcome_json TEXT,
  error       TEXT,
  created_at  TEXT NOT NULL DEFAULT (datetime('now')),
  started_at  TEXT,
  finished_at TEXT,
  attempts    INTEGER NOT NULL DEFAULT 0,
  waiting_reason TEXT,
  replan_eligible INTEGER NOT NULL DEFAULT 0,
  replanned_from INTEGER
);
";

/// Real SQL over an in-memory `rusqlite` connection — same schema and same queries as
/// `DbJournal`/`migrations/0010_skills.sql`, just never touching disk or a real `AppHandle`.
#[derive(Clone)]
pub struct InMemoryJournal(Arc<Mutex<Connection>>);

impl InMemoryJournal {
    pub fn new() -> Self {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch(SCHEMA).expect("apply test schema");
        Self(Arc::new(Mutex::new(conn)))
    }

    /// Journals a run with the given steps already `planned`, in the order given (`seq` 0..N).
    /// Returns the new `run_id`.
    pub fn seed_run(&self, steps: &[(&str, serde_json::Value)]) -> i64 {
        let conn = self.0.lock().unwrap();
        conn.execute("INSERT INTO skill_runs (kind, request, mode, status) VALUES ('plan', NULL, 'auto', 'planned')", []).unwrap();
        let run_id = conn.last_insert_rowid();
        for (seq, (skill_name, input)) in steps.iter().enumerate() {
            let input_json = serde_json::to_string(input).unwrap();
            conn.execute(
                "INSERT INTO skill_steps (run_id, seq, skill_name, input_json, risk, status) VALUES (?1, ?2, ?3, ?4, 'ReadOnly', 'planned')",
                params![run_id, seq as i64, skill_name, input_json],
            )
            .unwrap();
        }
        run_id
    }

    pub fn run_status(&self, run_id: i64) -> String {
        self.0.lock().unwrap().query_row("SELECT status FROM skill_runs WHERE id = ?1", params![run_id], |r| r.get(0)).unwrap()
    }

    pub fn step_status(&self, run_id: i64, seq: i64) -> String {
        self.0
            .lock()
            .unwrap()
            .query_row("SELECT status FROM skill_steps WHERE run_id = ?1 AND seq = ?2", params![run_id, seq], |r| r.get(0))
            .unwrap()
    }

    pub fn step_outcome_json(&self, run_id: i64, seq: i64) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .query_row("SELECT outcome_json FROM skill_steps WHERE run_id = ?1 AND seq = ?2", params![run_id, seq], |r| r.get(0))
            .unwrap()
    }

    pub fn run_execution_id(&self, run_id: i64) -> Option<String> {
        self.0.lock().unwrap().query_row("SELECT execution_id FROM skill_runs WHERE id = ?1", params![run_id], |r| r.get(0)).unwrap()
    }

    pub fn run_finished_at(&self, run_id: i64) -> Option<String> {
        self.0.lock().unwrap().query_row("SELECT finished_at FROM skill_runs WHERE id = ?1", params![run_id], |r| r.get(0)).unwrap()
    }

    pub fn step_started_at(&self, run_id: i64, seq: i64) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .query_row("SELECT started_at FROM skill_steps WHERE run_id = ?1 AND seq = ?2", params![run_id, seq], |r| r.get(0))
            .unwrap()
    }

    /// Like `seed_run`, but lets a test set each step's `risk` explicitly (`seed_run` hardcodes
    /// `ReadOnly`) — needed for 11H's guard tests, which must exercise `Destructive` steps.
    pub fn seed_run_with_risk(&self, steps: &[(&str, serde_json::Value, &str)]) -> i64 {
        let conn = self.0.lock().unwrap();
        conn.execute("INSERT INTO skill_runs (kind, request, mode, status) VALUES ('plan', NULL, 'auto', 'planned')", []).unwrap();
        let run_id = conn.last_insert_rowid();
        for (seq, (skill_name, input, risk)) in steps.iter().enumerate() {
            let input_json = serde_json::to_string(input).unwrap();
            conn.execute(
                "INSERT INTO skill_steps (run_id, seq, skill_name, input_json, risk, status) VALUES (?1, ?2, ?3, ?4, ?5, 'planned')",
                params![run_id, seq as i64, skill_name, input_json, risk],
            )
            .unwrap();
        }
        run_id
    }

    pub fn set_request(&self, run_id: i64, request: &str) {
        self.0.lock().unwrap().execute("UPDATE skill_runs SET request = ?1 WHERE id = ?2", params![request, run_id]).unwrap();
    }

    pub fn step_replan_eligible(&self, run_id: i64, seq: i64) -> bool {
        self.0
            .lock()
            .unwrap()
            .query_row("SELECT replan_eligible FROM skill_steps WHERE run_id = ?1 AND seq = ?2", params![run_id, seq], |r| r.get(0))
            .unwrap()
    }

    pub fn step_skill_name(&self, run_id: i64, seq: i64) -> String {
        self.0
            .lock()
            .unwrap()
            .query_row("SELECT skill_name FROM skill_steps WHERE run_id = ?1 AND seq = ?2", params![run_id, seq], |r| r.get(0))
            .unwrap()
    }

    pub fn max_seq(&self, run_id: i64) -> i64 {
        self.0.lock().unwrap().query_row("SELECT MAX(seq) FROM skill_steps WHERE run_id = ?1", params![run_id], |r| r.get(0)).unwrap()
    }
}

impl Journal for InMemoryJournal {
    fn planned_steps(&self, run_id: i64) -> Result<Vec<(i64, String, serde_json::Value)>, SkillError> {
        let conn = self.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        let mut stmt = conn
            .prepare("SELECT seq, skill_name, input_json FROM skill_steps WHERE run_id = ?1 AND status = 'planned' ORDER BY seq")
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        let rows = stmt
            .query_map(params![run_id], |r| {
                let input_json: String = r.get(2)?;
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, input_json))
            })
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?
            .into_iter()
            .map(|(seq, name, json)| (seq, name, serde_json::from_str(&json).unwrap_or(serde_json::Value::Null)))
            .collect())
    }

    fn set_step_status(&self, run_id: i64, seq: i64, status: &str, outcome_json: Option<&str>, error: Option<&str>) -> Result<(), SkillError> {
        let conn = self.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute(
            "UPDATE skill_steps SET status = ?1, outcome_json = ?2, error = ?3,
                started_at = COALESCE(started_at, datetime('now')),
                finished_at = CASE WHEN ?1 != 'running' THEN datetime('now') ELSE finished_at END
             WHERE run_id = ?4 AND seq = ?5",
            params![status, outcome_json, error, run_id, seq],
        )
        .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(())
    }

    fn set_run_status(&self, run_id: i64, status: &str) -> Result<(), SkillError> {
        let conn = self.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute(
            "UPDATE skill_runs SET status = ?1, updated_at = datetime('now'),
                finished_at = CASE WHEN ?1 IN ('done', 'failed', 'cancelled', 'interrupted') THEN datetime('now') ELSE finished_at END
             WHERE id = ?2",
            params![status, run_id],
        )
        .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(())
    }

    fn mark_run_started(&self, run_id: i64, execution_id: &str) -> Result<(), SkillError> {
        let conn = self.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute(
            "UPDATE skill_runs SET execution_id = ?1, started_at = COALESCE(started_at, datetime('now')), updated_at = datetime('now') WHERE id = ?2",
            params![execution_id, run_id],
        )
        .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(())
    }

    fn get_run(&self, run_id: i64) -> Result<RunSummary, SkillError> {
        let conn = self.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        let status: String =
            conn.query_row("SELECT status FROM skill_runs WHERE id = ?1", params![run_id], |r| r.get(0)).map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        let mut stmt = conn
            .prepare("SELECT seq, skill_name, status, outcome_json, error, attempts, replan_eligible, risk FROM skill_steps WHERE run_id = ?1 ORDER BY seq")
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        let steps = stmt
            .query_map(params![run_id], |r| {
                let outcome_json: Option<String> = r.get(3)?;
                let error: Option<String> = r.get(4)?;
                let attempts: i64 = r.get(5)?;
                let replan_eligible: bool = r.get(6)?;
                let risk: Option<String> = r.get(7)?;
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, outcome_json, error, attempts, replan_eligible, risk))
            })
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?
            .into_iter()
            .map(|(seq, skill_name, status, outcome_json, error, attempts, replan_eligible, risk)| StepResult {
                seq,
                skill_name,
                status,
                outcome: outcome_json.and_then(|j| serde_json::from_str(&j).ok()),
                error: error.map(|e| SkillError::from_journaled(&e)),
                attempts: attempts.max(0) as u32,
                replan_eligible,
                risk,
            })
            .collect();
        Ok(RunSummary { run_id, status, steps, goal_verification: None })
    }

    fn awaiting_user_step(&self, run_id: i64) -> Result<Option<i64>, SkillError> {
        let conn = self.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.query_row("SELECT seq FROM skill_steps WHERE run_id = ?1 AND status = 'awaiting_user'", params![run_id], |r| r.get(0))
            .optional()
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))
    }

    fn set_step_attempts(&self, run_id: i64, seq: i64, attempts: u32) -> Result<(), SkillError> {
        let conn = self.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute("UPDATE skill_steps SET attempts = ?1 WHERE run_id = ?2 AND seq = ?3", params![attempts, run_id, seq])
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(())
    }

    fn reset_step_to_planned(&self, run_id: i64, seq: i64) -> Result<(), SkillError> {
        let conn = self.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute(
            "UPDATE skill_steps SET status = 'planned', outcome_json = NULL, error = NULL, waiting_reason = NULL, attempts = 0 WHERE run_id = ?1 AND seq = ?2",
            params![run_id, seq],
        )
        .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(())
    }

    fn set_step_waiting_reason(&self, run_id: i64, seq: i64, reason: Option<&str>) -> Result<(), SkillError> {
        let conn = self.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute("UPDATE skill_steps SET waiting_reason = ?1 WHERE run_id = ?2 AND seq = ?3", params![reason, run_id, seq])
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(())
    }

    fn risk_at_or_after(&self, run_id: i64, seq: i64) -> Result<Vec<String>, SkillError> {
        let conn = self.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        let mut stmt = conn
            .prepare("SELECT risk FROM skill_steps WHERE run_id = ?1 AND seq >= ?2")
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        let rows = stmt.query_map(params![run_id, seq], |r| r.get::<_, String>(0)).map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| SkillError::ExecutionFailed(e.to_string()))
    }

    fn set_step_replan_eligible(&self, run_id: i64, seq: i64, eligible: bool) -> Result<(), SkillError> {
        let conn = self.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute("UPDATE skill_steps SET replan_eligible = ?1 WHERE run_id = ?2 AND seq = ?3", params![eligible, run_id, seq])
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(())
    }

    fn is_step_replan_eligible(&self, run_id: i64, seq: i64) -> Result<bool, SkillError> {
        let conn = self.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.query_row("SELECT replan_eligible FROM skill_steps WHERE run_id = ?1 AND seq = ?2", params![run_id, seq], |r| r.get::<_, bool>(0))
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))
    }

    fn run_request(&self, run_id: i64) -> Result<Option<String>, SkillError> {
        let conn = self.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.query_row("SELECT request FROM skill_runs WHERE id = ?1", params![run_id], |r| r.get(0)).map_err(|e| SkillError::ExecutionFailed(e.to_string()))
    }

    fn replace_remaining_with(&self, run_id: i64, from_seq: i64, new_steps: &[(String, serde_json::Value, String)]) -> Result<(), SkillError> {
        let conn = self.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute(
            "UPDATE skill_steps SET status = 'skipped' WHERE run_id = ?1 AND seq > ?2 AND status = 'planned'",
            params![run_id, from_seq],
        )
        .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        let mut next_seq: i64 = conn
            .query_row("SELECT COALESCE(MAX(seq), -1) FROM skill_steps WHERE run_id = ?1", params![run_id], |r| r.get(0))
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        next_seq += 1;
        for (skill_name, input, risk) in new_steps {
            let input_json = serde_json::to_string(input).map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
            conn.execute(
                "INSERT INTO skill_steps (run_id, seq, skill_name, input_json, risk, status, replanned_from) VALUES (?1, ?2, ?3, ?4, ?5, 'planned', ?6)",
                params![run_id, next_seq, skill_name, input_json, risk, from_seq],
            )
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
            next_seq += 1;
        }
        Ok(())
    }
}

/// Records every emitted `skill:step`/`skill:progress` payload for assertion — no Tauri event
/// system involved.
#[derive(Clone, Default)]
pub struct RecordingEventSink(Arc<Mutex<Vec<SkillStepPayload>>>, Arc<Mutex<Vec<SkillProgressPayload>>>);

impl RecordingEventSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn payloads(&self) -> Vec<SkillStepPayload> {
        self.0.lock().unwrap().clone()
    }

    pub fn progress_payloads(&self) -> Vec<SkillProgressPayload> {
        self.1.lock().unwrap().clone()
    }
}

impl EventSink for RecordingEventSink {
    fn emit_step(&self, payload: SkillStepPayload) {
        self.0.lock().unwrap().push(payload);
    }

    fn emit_progress(&self, payload: SkillProgressPayload) {
        self.1.lock().unwrap().push(payload);
    }
}

/// One scripted result for a single `ScriptedStepRunner::run` call.
#[derive(Clone)]
pub enum StepScript {
    Verified,
    Unverified(String),
    Outcome(SkillOutcome),
    Fail(SkillError),
    /// Never resolves — the mechanism for testing `RunOrchestrator`'s per-step deadline (11E):
    /// paired with `tokio::time::pause()`/`timeout`, this proves a step-level `tokio::time::timeout`
    /// genuinely interrupts a stuck step rather than blocking the run forever.
    Hang,
}

/// A `StepRunner` that returns a pre-programmed sequence of results per skill name, with no
/// registry, no `SkillContext`, and no real skill invoked at all — the mechanism that makes failure
/// injection tractable in a unit test (`docs/skill-runtime-reliability.md` §11.1).
#[derive(Default)]
pub struct ScriptedStepRunner {
    scripts: Mutex<HashMap<String, VecDeque<StepScript>>>,
    recoveries: HashMap<String, Arc<dyn RecoveryStrategy>>,
}

impl ScriptedStepRunner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a scripted result sequence for `name`. A name with no script registered at all is
    /// treated as "not a registered skill" by `exists()` — the mechanism for testing the unknown-
    /// skill immediate-fail path.
    pub fn script(mut self, name: &str, steps: Vec<StepScript>) -> Self {
        self.scripts.get_mut().unwrap().insert(name.to_string(), steps.into());
        self
    }

    pub fn recovery(mut self, name: &str, strategy: Arc<dyn RecoveryStrategy>) -> Self {
        self.recoveries.insert(name.to_string(), strategy);
        self
    }
}

#[async_trait]
impl StepRunner for ScriptedStepRunner {
    fn exists(&self, skill_name: &str) -> bool {
        self.scripts.lock().unwrap().contains_key(skill_name)
    }

    fn recovery_for(&self, skill_name: &str) -> Option<Arc<dyn RecoveryStrategy>> {
        self.recoveries.get(skill_name).cloned()
    }

    async fn run(&self, skill_name: &str, _input: &SkillInput) -> Result<(SkillOutcome, VerificationResult), SkillError> {
        let next = {
            let mut guard = self.scripts.lock().unwrap();
            guard.get_mut(skill_name).and_then(|q| q.pop_front())
        };
        match next {
            Some(StepScript::Verified) => Ok((SkillOutcome::success("ok"), VerificationResult::Verified)),
            Some(StepScript::Unverified(reason)) => Ok((SkillOutcome::success("ok"), VerificationResult::Unverified { reason })),
            Some(StepScript::Outcome(outcome)) => Ok((outcome, VerificationResult::Verified)),
            Some(StepScript::Fail(err)) => Err(err),
            Some(StepScript::Hang) => std::future::pending().await,
            None => Err(SkillError::ExecutionFailed(format!("ScriptedStepRunner: no script left for {skill_name}"))),
        }
    }
}

/// A deterministic, manually-advanceable clock — no real sleeping in timeout/backoff tests (used
/// starting in 11E; introduced now alongside the other fakes).
#[derive(Clone)]
pub struct FakeClock(Arc<Mutex<Instant>>);

impl FakeClock {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    pub fn advance(&self, d: std::time::Duration) {
        let mut guard = self.0.lock().unwrap();
        *guard += d;
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }
}
