use super::plan::PlannedOp;
use super::validate::resolve_within_root;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::path::Path;

/// A `workmode_ops` row still pending execution.
pub struct JournaledOp {
    pub id: i64,
    pub op: PlannedOp,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkippedOp {
    pub kind: String,
    pub src: Option<String>,
    pub dst: String,
    pub reason: String,
}

#[derive(Debug, Serialize)]
pub struct ExecutionSummary {
    pub folders_created: usize,
    pub files_moved: usize,
    pub skipped: Vec<SkippedOp>,
}

fn run_one(root: &Path, op: &PlannedOp) -> Result<(), String> {
    match op.kind.as_str() {
        "mkdir" => {
            let dst = resolve_within_root(root, &op.dst)?;
            std::fs::create_dir_all(&dst).map_err(|e| e.to_string())
        }
        "move" => {
            let src_rel = op.src.as_deref().ok_or("Move op is missing a source path")?;
            let src = resolve_within_root(root, src_rel)?;
            if !src.exists() {
                return Err("Source file no longer exists".into());
            }
            let dst = resolve_within_root(root, &op.dst)?;
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let dst = unique_dest(&dst);
            std::fs::rename(&src, &dst).map_err(|e| e.to_string())
        }
        other => Err(format!("Unknown op kind: {other}")),
    }
}

/// Re-resolves name collisions against the real destination directory right before the
/// move — the plan may be stale (approved long after preview) or the folder may already
/// hold files that weren't part of the scanned inventory.
fn unique_dest(dst: &Path) -> std::path::PathBuf {
    if !dst.exists() {
        return dst.to_path_buf();
    }
    let parent = dst.parent().unwrap_or(dst);
    let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) => (s.to_string(), format!(".{e}")),
        None => (name.to_string(), String::new()),
    };
    let mut n = 2;
    loop {
        let candidate = parent.join(format!("{stem} ({n}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

/// Executes a previously-planned, already-journaled op list against the real filesystem —
/// sequential, one try per op, tolerant of individual failures (marks that op `skipped`
/// with a reason and moves on rather than aborting the whole run). Mkdir ops always run
/// before move ops so every destination folder exists first.
pub fn execute(conn: &Connection, root: &Path, ops: Vec<JournaledOp>) -> Result<ExecutionSummary, String> {
    let mut ordered = ops;
    ordered.sort_by_key(|o| if o.op.kind == "mkdir" { 0 } else { 1 });

    let mut folders_created = 0;
    let mut files_moved = 0;
    let mut skipped = Vec::new();

    for jop in &ordered {
        let result = run_one(root, &jop.op);
        match &result {
            Ok(()) => {
                update_status(conn, jop.id, "done", None)?;
                if jop.op.kind == "mkdir" {
                    folders_created += 1;
                } else {
                    files_moved += 1;
                }
            }
            Err(e) => {
                update_status(conn, jop.id, "skipped", Some(e))?;
                skipped.push(SkippedOp { kind: jop.op.kind.clone(), src: jop.op.src.clone(), dst: jop.op.dst.clone(), reason: e.clone() });
            }
        }
    }

    Ok(ExecutionSummary { folders_created, files_moved, skipped })
}

fn update_status(conn: &Connection, id: i64, status: &str, error: Option<&str>) -> Result<(), String> {
    conn.execute("UPDATE workmode_ops SET status = ?1, error = ?2 WHERE id = ?3", params![status, error, id]).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../migrations/0007_workmode.sql")).unwrap();
        conn
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("luna_workmode_execute_{name}_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn journal_op(conn: &Connection, session_id: i64, kind: &str, src: Option<&str>, dst: &str) -> JournaledOp {
        conn.execute(
            "INSERT INTO workmode_ops (session_id, kind, src, dst, status) VALUES (?1, ?2, ?3, ?4, 'planned')",
            params![session_id, kind, src, dst],
        )
        .unwrap();
        JournaledOp { id: conn.last_insert_rowid(), op: PlannedOp { kind: kind.into(), src: src.map(String::from), dst: dst.into() } }
    }

    #[test]
    fn creates_folder_and_moves_file() {
        let conn = test_conn();
        conn.execute("INSERT INTO workmode_sessions (root, mode) VALUES ('root', 'preview')", []).unwrap();
        let session_id = conn.last_insert_rowid();

        let root = temp_dir("basic");
        fs::write(root.join("a.jpg"), "x").unwrap();

        let ops = vec![
            journal_op(&conn, session_id, "mkdir", None, "Photos"),
            journal_op(&conn, session_id, "move", Some("a.jpg"), "Photos/a.jpg"),
        ];

        let summary = execute(&conn, &root, ops).unwrap();
        assert_eq!(summary.folders_created, 1);
        assert_eq!(summary.files_moved, 1);
        assert!(summary.skipped.is_empty());
        assert!(root.join("Photos").join("a.jpg").exists());
        assert!(!root.join("a.jpg").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn missing_source_file_is_skipped_not_fatal() {
        let conn = test_conn();
        conn.execute("INSERT INTO workmode_sessions (root, mode) VALUES ('root', 'preview')", []).unwrap();
        let session_id = conn.last_insert_rowid();

        let root = temp_dir("missing_src");
        let ops = vec![
            journal_op(&conn, session_id, "mkdir", None, "Photos"),
            journal_op(&conn, session_id, "move", Some("gone.jpg"), "Photos/gone.jpg"),
        ];

        let summary = execute(&conn, &root, ops).unwrap();
        assert_eq!(summary.folders_created, 1);
        assert_eq!(summary.files_moved, 0);
        assert_eq!(summary.skipped.len(), 1);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn journal_rows_reflect_final_status() {
        let conn = test_conn();
        conn.execute("INSERT INTO workmode_sessions (root, mode) VALUES ('root', 'preview')", []).unwrap();
        let session_id = conn.last_insert_rowid();

        let root = temp_dir("journal");
        fs::write(root.join("a.jpg"), "x").unwrap();
        let ops = vec![journal_op(&conn, session_id, "move", Some("a.jpg"), "a_renamed.jpg")];
        execute(&conn, &root, ops).unwrap();

        let status: String = conn.query_row("SELECT status FROM workmode_ops WHERE session_id = ?1", params![session_id], |r| r.get(0)).unwrap();
        assert_eq!(status, "done");

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn collision_at_execution_time_is_auto_suffixed() {
        let conn = test_conn();
        conn.execute("INSERT INTO workmode_sessions (root, mode) VALUES ('root', 'preview')", []).unwrap();
        let session_id = conn.last_insert_rowid();

        let root = temp_dir("collision");
        fs::create_dir_all(root.join("Photos")).unwrap();
        fs::write(root.join("Photos").join("a.jpg"), "existing").unwrap();
        fs::write(root.join("a.jpg"), "new").unwrap();

        let ops = vec![journal_op(&conn, session_id, "move", Some("a.jpg"), "Photos/a.jpg")];
        let summary = execute(&conn, &root, ops).unwrap();
        assert_eq!(summary.files_moved, 1);
        assert!(root.join("Photos").join("a (2).jpg").exists());

        fs::remove_dir_all(&root).unwrap();
    }
}
