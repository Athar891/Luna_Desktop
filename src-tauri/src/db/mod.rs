use rusqlite::Connection;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::{AppHandle, Manager};

/// Each migration is (name, sql). Applied in order, tracked in `_migrations`.
/// Add new entries here as later phases introduce more tables.
const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_init", include_str!("../../migrations/0001_init.sql")),
    ("0002_chat", include_str!("../../migrations/0002_chat.sql")),
    ("0003_permissions", include_str!("../../migrations/0003_permissions.sql")),
    ("0004_memory", include_str!("../../migrations/0004_memory.sql")),
    ("0005_reminders", include_str!("../../migrations/0005_reminders.sql")),
    ("0006_connectors", include_str!("../../migrations/0006_connectors.sql")),
    ("0007_workmode", include_str!("../../migrations/0007_workmode.sql")),
    ("0008_connector_items_gmail_meta", include_str!("../../migrations/0008_connector_items_gmail_meta.sql")),
    ("0009_connector_items_embedding", include_str!("../../migrations/0009_connector_items_embedding.sql")),
    ("0010_skills", include_str!("../../migrations/0010_skills.sql")),
    ("0011_skill_runtime", include_str!("../../migrations/0011_skill_runtime.sql")),
    ("0012_skill_replan", include_str!("../../migrations/0012_skill_replan.sql")),
];

pub struct DbState(pub Mutex<Connection>);

fn db_path(app: &AppHandle) -> anyhow::Result<PathBuf> {
    let dir = app.path().app_data_dir()?;
    fs::create_dir_all(&dir)?;
    Ok(dir.join("luna.db"))
}

pub fn init(app: &AppHandle) -> anyhow::Result<Connection> {
    let path = db_path(app)?;
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS _migrations (name TEXT PRIMARY KEY, applied_at TEXT NOT NULL DEFAULT (datetime('now')));",
    )?;
    for (name, sql) in MIGRATIONS {
        let already: bool = conn
            .query_row("SELECT COUNT(*) FROM _migrations WHERE name = ?1", [name], |r| {
                r.get::<_, i64>(0)
            })
            .map(|c| c > 0)?;
        if already {
            continue;
        }
        conn.execute_batch(sql)?;
        conn.execute("INSERT INTO _migrations (name) VALUES (?1)", [name])?;
    }
    Ok(conn)
}
