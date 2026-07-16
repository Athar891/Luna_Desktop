//! `DbJournal` — the real `Journal` implementation, reading/writing `skill_runs`/`skill_steps`
//! through `DbState`. Byte-for-byte the same queries `SkillEngine` issued directly before this
//! extraction (`skills/engine.rs`'s pre-11B `run`/`get_run`/`set_run_status`/`set_step_status`).
//!
//! Holds an `AppHandle` and re-derives `tauri::State<'_, DbState>` per call rather than a stored
//! handle — the same rationale `SkillContext::db_state` documents: `DbState` wraps a plain
//! `Mutex<Connection>`, and every existing command already re-derives its `State` per call the same
//! way, so this avoids introducing a second, parallel database handle type.

use rusqlite::{params, OptionalExtension};
use tauri::{AppHandle, Manager};

use crate::db::DbState;
use crate::skills::engine::{RunSummary, StepResult};
use crate::skills::result::SkillError;

use super::ports::Journal;

pub struct DbJournal {
    app: AppHandle,
}

impl DbJournal {
    pub fn new(app: AppHandle) -> Self {
        Self { app }
    }

    fn db(&self) -> tauri::State<'_, DbState> {
        self.app.state::<DbState>()
    }
}

impl Journal for DbJournal {
    fn planned_steps(&self, run_id: i64) -> Result<Vec<(i64, String, serde_json::Value)>, SkillError> {
        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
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
        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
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

    fn set_step_attempts(&self, run_id: i64, seq: i64, attempts: u32) -> Result<(), SkillError> {
        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute("UPDATE skill_steps SET attempts = ?1 WHERE run_id = ?2 AND seq = ?3", params![attempts, run_id, seq])
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(())
    }

    fn set_run_status(&self, run_id: i64, status: &str) -> Result<(), SkillError> {
        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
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
        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute(
            "UPDATE skill_runs SET execution_id = ?1, started_at = COALESCE(started_at, datetime('now')), updated_at = datetime('now') WHERE id = ?2",
            params![execution_id, run_id],
        )
        .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(())
    }

    fn get_run(&self, run_id: i64) -> Result<RunSummary, SkillError> {
        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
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
        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.query_row("SELECT seq FROM skill_steps WHERE run_id = ?1 AND status = 'awaiting_user'", params![run_id], |r| r.get(0))
            .optional()
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))
    }

    fn reset_step_to_planned(&self, run_id: i64, seq: i64) -> Result<(), SkillError> {
        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute(
            "UPDATE skill_steps SET status = 'planned', outcome_json = NULL, error = NULL, waiting_reason = NULL, attempts = 0 WHERE run_id = ?1 AND seq = ?2",
            params![run_id, seq],
        )
        .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(())
    }

    fn set_step_waiting_reason(&self, run_id: i64, seq: i64, reason: Option<&str>) -> Result<(), SkillError> {
        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute("UPDATE skill_steps SET waiting_reason = ?1 WHERE run_id = ?2 AND seq = ?3", params![reason, run_id, seq])
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(())
    }

    fn risk_at_or_after(&self, run_id: i64, seq: i64) -> Result<Vec<String>, SkillError> {
        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        let mut stmt = conn
            .prepare("SELECT risk FROM skill_steps WHERE run_id = ?1 AND seq >= ?2")
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        let rows = stmt.query_map(params![run_id, seq], |r| r.get::<_, String>(0)).map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| SkillError::ExecutionFailed(e.to_string()))
    }

    fn set_step_replan_eligible(&self, run_id: i64, seq: i64, eligible: bool) -> Result<(), SkillError> {
        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.execute("UPDATE skill_steps SET replan_eligible = ?1 WHERE run_id = ?2 AND seq = ?3", params![eligible, run_id, seq])
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        Ok(())
    }

    fn is_step_replan_eligible(&self, run_id: i64, seq: i64) -> Result<bool, SkillError> {
        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.query_row("SELECT replan_eligible FROM skill_steps WHERE run_id = ?1 AND seq = ?2", params![run_id, seq], |r| r.get::<_, bool>(0))
            .map_err(|e| SkillError::ExecutionFailed(e.to_string()))
    }

    fn run_request(&self, run_id: i64) -> Result<Option<String>, SkillError> {
        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
        conn.query_row("SELECT request FROM skill_runs WHERE id = ?1", params![run_id], |r| r.get(0)).map_err(|e| SkillError::ExecutionFailed(e.to_string()))
    }

    fn replace_remaining_with(&self, run_id: i64, from_seq: i64, new_steps: &[(String, serde_json::Value, String)]) -> Result<(), SkillError> {
        let db_state = self.db();
        let conn = db_state.0.lock().map_err(|e| SkillError::ExecutionFailed(e.to_string()))?;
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
