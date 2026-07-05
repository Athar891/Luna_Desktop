use crate::db::DbState;
use rusqlite::{params, Connection};
use serde::Serialize;
use tauri::State;

#[derive(Serialize)]
pub struct PermissionRow {
    pub category: String,
    pub scope: String,
    pub granted: bool,
    pub granted_at: Option<String>,
}

/// Reusable guard for other backend modules (file search, reminders, smart home, ...).
/// Frontend-only "Just once" grants never reach here — they're tracked in-memory on the frontend.
pub fn is_granted(conn: &Connection, category: &str, scope: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT granted FROM permissions WHERE category = ?1 AND scope = ?2",
        params![category, scope],
        |r| r.get::<_, bool>(0),
    )
    .or_else(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => Ok(false),
        e => Err(e.to_string()),
    })
}

#[tauri::command]
pub fn check_permission(db: State<DbState>, category: String, scope: String) -> Result<bool, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    is_granted(&conn, &category, &scope)
}

#[tauri::command]
pub fn grant_permission(db: State<DbState>, category: String, scope: String) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO permissions (category, scope, granted, granted_at) VALUES (?1, ?2, 1, datetime('now'))
         ON CONFLICT(category, scope) DO UPDATE SET granted = 1, granted_at = datetime('now')",
        params![category, scope],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn revoke_permission(db: State<DbState>, category: String, scope: String) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO permissions (category, scope, granted, granted_at) VALUES (?1, ?2, 0, NULL)
         ON CONFLICT(category, scope) DO UPDATE SET granted = 0, granted_at = NULL",
        params![category, scope],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn revoke_all_permissions(db: State<DbState>) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM permissions", []).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn list_permissions(db: State<DbState>) -> Result<Vec<PermissionRow>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT category, scope, granted, granted_at FROM permissions ORDER BY id")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok(PermissionRow { category: r.get(0)?, scope: r.get(1)?, granted: r.get(2)?, granted_at: r.get(3)? })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../migrations/0003_permissions.sql")).unwrap();
        conn
    }

    #[test]
    fn not_granted_by_default() {
        let conn = test_conn();
        assert!(!is_granted(&conn, "files", "~/Documents").unwrap());
    }

    #[test]
    fn grant_persists_and_revoke_clears() {
        let conn = test_conn();
        conn.execute(
            "INSERT INTO permissions (category, scope, granted, granted_at) VALUES (?1, ?2, 1, datetime('now'))",
            params!["files", "~/Documents"],
        )
        .unwrap();
        assert!(is_granted(&conn, "files", "~/Documents").unwrap());

        conn.execute(
            "UPDATE permissions SET granted = 0, granted_at = NULL WHERE category = ?1 AND scope = ?2",
            params!["files", "~/Documents"],
        )
        .unwrap();
        assert!(!is_granted(&conn, "files", "~/Documents").unwrap());
    }

    #[test]
    fn scopes_are_independent() {
        let conn = test_conn();
        conn.execute(
            "INSERT INTO permissions (category, scope, granted, granted_at) VALUES (?1, ?2, 1, datetime('now'))",
            params!["files", "~/Documents"],
        )
        .unwrap();
        assert!(!is_granted(&conn, "files", "~/Downloads").unwrap());
    }
}
