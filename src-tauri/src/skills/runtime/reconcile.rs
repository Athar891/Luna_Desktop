//! Startup reconciliation — the **reconcile-only** crash-recovery story (per the user's explicit
//! decision, `docs/skill-runtime-reliability.md` §8.2): a run left non-terminal when the app last
//! exited (crash, force-quit, unexpected shutdown) is marked `interrupted` on the next boot and
//! **never** auto-resumed. Real-world side effects (a file half moved, a click already sent) make
//! blind resume unsafe; surfacing the truth and letting the user re-plan is the safe default.
//!
//! Implementation note vs. the design doc's more idealized state-machine description: today's
//! `skill_runs.status` column is only ever written as `'planned'` (the entire duration of a run,
//! Phase 10 through 11E — `set_run_status` runs exactly once, at the very end) or a terminal value
//! — there is no intermediate `'executing'`/`'recovering'` string ever persisted at the *run* level.
//! So "this run actually started, then got orphaned" can't be read off `skill_runs.status` alone;
//! it has to be inferred from its **steps**: a run is reconciled only if at least one of its steps
//! shows real in-flight evidence (`'running'` or `'awaiting_user'`) — never a run whose steps are
//! *all* still `'planned'` (an ordinary not-yet-approved Preview-mode plan, which must be left
//! alone).

use rusqlite::Connection;

/// Marks every non-terminal run that shows real execution evidence as `interrupted`, and every
/// non-terminal step under it as `skipped`. Returns the number of runs reconciled. Idempotent —
/// safe to call on every boot even if nothing needs reconciling.
pub fn reconcile_orphaned_runs(conn: &Connection) -> Result<usize, String> {
    let affected = conn
        .execute(
            "UPDATE skill_runs
             SET status = 'interrupted', finished_at = COALESCE(finished_at, datetime('now'))
             WHERE status NOT IN ('done', 'failed', 'cancelled', 'interrupted')
               AND id IN (SELECT DISTINCT run_id FROM skill_steps WHERE status IN ('running', 'awaiting_user'))",
            [],
        )
        .map_err(|e| e.to_string())?;

    conn.execute(
        "UPDATE skill_steps
         SET status = 'skipped'
         WHERE status IN ('running', 'awaiting_user', 'planned')
           AND run_id IN (SELECT id FROM skill_runs WHERE status = 'interrupted')",
        [],
    )
    .map_err(|e| e.to_string())?;

    Ok(affected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    fn schema() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE skill_runs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                kind TEXT NOT NULL, request TEXT, mode TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'planned',
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                finished_at TEXT
             );
             CREATE TABLE skill_steps (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                run_id INTEGER NOT NULL, seq INTEGER NOT NULL, skill_name TEXT NOT NULL,
                input_json TEXT NOT NULL, risk TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'planned',
                outcome_json TEXT, error TEXT,
                created_at TEXT NOT NULL DEFAULT (datetime('now'))
             );",
        )
        .unwrap();
        conn
    }

    fn seed_run(conn: &Connection, status: &str, step_statuses: &[&str]) -> i64 {
        conn.execute("INSERT INTO skill_runs (kind, mode, status) VALUES ('plan', 'auto', ?1)", params![status]).unwrap();
        let run_id = conn.last_insert_rowid();
        for (seq, s) in step_statuses.iter().enumerate() {
            conn.execute(
                "INSERT INTO skill_steps (run_id, seq, skill_name, input_json, risk, status) VALUES (?1, ?2, 'a', '{}', 'ReadOnly', ?3)",
                params![run_id, seq as i64, s],
            )
            .unwrap();
        }
        run_id
    }

    fn run_status(conn: &Connection, run_id: i64) -> String {
        conn.query_row("SELECT status FROM skill_runs WHERE id = ?1", params![run_id], |r| r.get(0)).unwrap()
    }

    fn step_status(conn: &Connection, run_id: i64, seq: i64) -> String {
        conn.query_row("SELECT status FROM skill_steps WHERE run_id = ?1 AND seq = ?2", params![run_id, seq], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_run_stuck_mid_execution_is_marked_interrupted() {
        let conn = schema();
        let run_id = seed_run(&conn, "planned", &["verified", "running", "planned"]);

        let affected = reconcile_orphaned_runs(&conn).unwrap();

        assert_eq!(affected, 1);
        assert_eq!(run_status(&conn, run_id), "interrupted");
        assert_eq!(step_status(&conn, run_id, 0), "verified"); // untouched — already terminal
        assert_eq!(step_status(&conn, run_id, 1), "skipped"); // the stuck step
        assert_eq!(step_status(&conn, run_id, 2), "skipped"); // never reached
    }

    #[test]
    fn a_run_paused_awaiting_user_is_marked_interrupted() {
        let conn = schema();
        let run_id = seed_run(&conn, "planned", &["awaiting_user"]);

        reconcile_orphaned_runs(&conn).unwrap();

        assert_eq!(run_status(&conn, run_id), "interrupted");
        assert_eq!(step_status(&conn, run_id, 0), "skipped");
    }

    #[test]
    fn an_unapproved_preview_plan_with_no_steps_started_is_left_alone() {
        let conn = schema();
        let run_id = seed_run(&conn, "planned", &["planned", "planned"]);

        let affected = reconcile_orphaned_runs(&conn).unwrap();

        assert_eq!(affected, 0);
        assert_eq!(run_status(&conn, run_id), "planned");
        assert_eq!(step_status(&conn, run_id, 0), "planned");
    }

    #[test]
    fn terminal_runs_are_never_touched() {
        let conn = schema();
        let done = seed_run(&conn, "done", &["verified"]);
        let failed = seed_run(&conn, "failed", &["failed"]);
        let cancelled = seed_run(&conn, "cancelled", &["cancelled"]);

        let affected = reconcile_orphaned_runs(&conn).unwrap();

        assert_eq!(affected, 0);
        assert_eq!(run_status(&conn, done), "done");
        assert_eq!(run_status(&conn, failed), "failed");
        assert_eq!(run_status(&conn, cancelled), "cancelled");
    }

    #[test]
    fn reconciling_twice_is_idempotent() {
        let conn = schema();
        let run_id = seed_run(&conn, "planned", &["running"]);

        assert_eq!(reconcile_orphaned_runs(&conn).unwrap(), 1);
        assert_eq!(reconcile_orphaned_runs(&conn).unwrap(), 0);
        assert_eq!(run_status(&conn, run_id), "interrupted");
    }
}
