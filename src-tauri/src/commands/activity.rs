use crate::db::DbState;
use rusqlite::{params, Connection};
use serde::Serialize;
use tauri::State;

#[derive(Serialize)]
pub struct ActivityRow {
    pub icon: String,
    pub text: String,
    pub created_at: String,
}

/// Reusable so other backend modules can log without going through the Tauri command layer.
pub fn record(conn: &Connection, icon: &str, text: &str) -> Result<(), String> {
    conn.execute("INSERT INTO activity_log (icon, text) VALUES (?1, ?2)", params![icon, text])
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn add_activity(db: State<DbState>, icon: String, text: String) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    record(&conn, &icon, &text)
}

#[tauri::command]
pub fn list_activity(db: State<DbState>, limit: i64) -> Result<Vec<ActivityRow>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT icon, text, created_at FROM activity_log ORDER BY id DESC LIMIT ?1")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![limit], |r| Ok(ActivityRow { icon: r.get(0)?, text: r.get(1)?, created_at: r.get(2)? }))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn clear_activity_log(db: State<DbState>) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM activity_log", []).map_err(|e| e.to_string())?;
    Ok(())
}
