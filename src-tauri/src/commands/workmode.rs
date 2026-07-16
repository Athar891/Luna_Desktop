use crate::commands::actions::expand_tilde;
use crate::commands::activity;
use crate::commands::chat::{OllamaClientState, DEFAULT_MODEL};
use crate::commands::permissions;
use crate::db::DbState;
use crate::workmode::{classify, execute, plan, scan};
use rusqlite::params;
use serde::Serialize;
use tauri::State;

#[derive(Serialize, Clone)]
pub struct CategoryCount {
    pub category: String,
    pub count: usize,
}

#[derive(Serialize, Clone)]
pub struct SkippedFile {
    pub name: String,
    pub reason: String,
}

#[derive(Serialize)]
pub struct WorkmodeScanSummary {
    pub root: String,
    pub total_files: usize,
    pub category_counts: Vec<CategoryCount>,
    pub skipped: Vec<SkippedFile>,
}

/// Scans the granted root and classifies every file — the read-only preview step
/// before any plan is generated. Requires the same `workmode`/root permission grant
/// the activation flow records, so this can never touch a folder the user didn't approve.
#[tauri::command]
pub async fn workmode_scan(db: State<'_, DbState>, ollama: State<'_, OllamaClientState>, root: String) -> Result<WorkmodeScanSummary, String> {
    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        if !permissions::is_granted(&conn, "workmode", &root)? {
            return Err("Permission not granted for this folder".into());
        }
    }

    let path = expand_tilde(&root);
    let files = scan::scan(&path)?;
    let classified = classify::classify(&ollama.0, DEFAULT_MODEL, &files).await;

    let mut category_counts: Vec<CategoryCount> = Vec::new();
    let mut skipped = Vec::new();
    for c in &classified {
        match (&c.category, &c.reason) {
            (Some(cat), _) => match category_counts.iter_mut().find(|cc| &cc.category == cat) {
                Some(cc) => cc.count += 1,
                None => category_counts.push(CategoryCount { category: cat.clone(), count: 1 }),
            },
            (None, Some(reason)) => skipped.push(SkippedFile { name: c.file.name.clone(), reason: reason.clone() }),
            (None, None) => {}
        }
    }
    category_counts.sort_by(|a, b| b.count.cmp(&a.count));

    Ok(WorkmodeScanSummary { root, total_files: files.len(), category_counts, skipped })
}

#[derive(Serialize)]
pub struct WorkmodePlanResponse {
    pub session_id: i64,
    pub root: String,
    pub ops: Vec<plan::PlannedOp>,
    pub skipped: Vec<plan::SkippedPlan>,
}

/// Two-stage plan: `plan::plan` asks the LLM only for folder names + a category→folder
/// mapping (never file paths), then deterministically expands that against the classified
/// inventory. The resulting op list is journaled immediately as `planned` rows so Preview
/// Mode can show it, then `workmode_execute` runs the same session later.
#[tauri::command]
pub async fn workmode_plan(
    db: State<'_, DbState>,
    ollama: State<'_, OllamaClientState>,
    root: String,
    request: String,
    mode: String,
) -> Result<WorkmodePlanResponse, String> {
    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        if !permissions::is_granted(&conn, "workmode", &root)? {
            return Err("Permission not granted for this folder".into());
        }
    }

    let path = expand_tilde(&root);
    let files = scan::scan(&path)?;
    let classified = classify::classify(&ollama.0, DEFAULT_MODEL, &files).await;
    let generated = plan::plan(&ollama.0, DEFAULT_MODEL, &path, &request, &classified).await;

    let conn = db.0.lock().map_err(|e| e.to_string())?;
    conn.execute("INSERT INTO workmode_sessions (root, mode, request) VALUES (?1, ?2, ?3)", params![root, mode, request])
        .map_err(|e| e.to_string())?;
    let session_id = conn.last_insert_rowid();

    for op in &generated.ops {
        conn.execute(
            "INSERT INTO workmode_ops (session_id, kind, src, dst, status) VALUES (?1, ?2, ?3, ?4, 'planned')",
            params![session_id, op.kind, op.src, op.dst],
        )
        .map_err(|e| e.to_string())?;
    }

    Ok(WorkmodePlanResponse { session_id, root, ops: generated.ops, skipped: generated.skipped })
}

/// Runs a previously planned (and, in Preview Mode, user-approved) session. Auto Mode calls
/// this immediately after `workmode_plan`; Preview Mode calls it only once the user approves.
#[tauri::command]
pub fn workmode_execute(db: State<'_, DbState>, session_id: i64) -> Result<execute::ExecutionSummary, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;

    let root: String =
        conn.query_row("SELECT root FROM workmode_sessions WHERE id = ?1", params![session_id], |r| r.get(0)).map_err(|e| e.to_string())?;

    let ops: Vec<execute::JournaledOp> = {
        let mut stmt = conn
            .prepare("SELECT id, kind, src, dst FROM workmode_ops WHERE session_id = ?1 AND status = 'planned' ORDER BY id")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![session_id], |r| {
                Ok(execute::JournaledOp { id: r.get(0)?, op: plan::PlannedOp { kind: r.get(1)?, src: r.get(2)?, dst: r.get(3)? } })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?
    };

    let path = expand_tilde(&root);
    let summary = execute::execute(&conn, &path, ops)?;

    let _ = activity::record(
        &conn,
        "folderOpen",
        &format!("Workmode: created {} folder(s), moved {} file(s) in {root}", summary.folders_created, summary.files_moved),
    );

    Ok(summary)
}
