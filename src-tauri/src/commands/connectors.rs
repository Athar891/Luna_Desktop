use crate::commands::activity;
use crate::db::DbState;
use crate::net;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use tauri::State;

const KEYRING_SERVICE: &str = "com.athar.luna";

#[derive(Serialize, Clone)]
pub struct ConnectorRow {
    pub key: String,
    pub connected: bool,
    pub scope: Option<String>,
    pub last_sync: Option<String>,
    pub summary: Option<String>,
    pub item_count: i64,
}

pub(crate) fn connector_row(conn: &Connection, key: &str) -> Result<ConnectorRow, String> {
    let row: Option<(bool, Option<String>, Option<String>, Option<String>)> = conn
        .query_row("SELECT connected, scope, last_sync, summary FROM connectors WHERE key = ?1", params![key], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .ok();
    let item_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM connector_items WHERE connector_key = ?1", params![key], |r| r.get(0))
        .unwrap_or(0);
    let (connected, scope, last_sync, summary) = row.unwrap_or((false, None, None, None));
    Ok(ConnectorRow { key: key.to_string(), connected, scope, last_sync, summary, item_count })
}

#[tauri::command]
pub fn list_connectors(db: State<DbState>) -> Result<Vec<ConnectorRow>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    ["gmail", "calendar", "notion", "notes"].iter().map(|k| connector_row(&conn, k)).collect()
}

#[tauri::command]
pub fn disconnect_connector(db: State<DbState>, key: String) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM connector_items WHERE connector_key = ?1", params![key]).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO connectors (key, connected, scope, last_sync, summary) VALUES (?1, 0, NULL, NULL, NULL)
         ON CONFLICT(key) DO UPDATE SET connected = 0, scope = NULL, last_sync = NULL, summary = NULL",
        params![key],
    )
    .map_err(|e| e.to_string())?;
    if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, &key) {
        let _ = entry.delete_credential();
    }
    activity::record(&conn, "x", &format!("{key} disconnected — local index deleted"))?;
    Ok(())
}

pub(crate) fn upsert_connector(conn: &Connection, key: &str, scope: &str, summary: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO connectors (key, connected, scope, last_sync, summary) VALUES (?1, 1, ?2, datetime('now'), ?3)
         ON CONFLICT(key) DO UPDATE SET connected = 1, scope = ?2, last_sync = datetime('now'), summary = ?3",
        params![key, scope, summary],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

// ---- Notion: internal-integration token, no OAuth app registration needed ----

#[derive(Deserialize)]
struct NotionSearchResult {
    #[serde(default)]
    results: Vec<serde_json::Value>,
}

fn extract_notion_title(item: &serde_json::Value, obj_type: &str) -> String {
    let title_array = if obj_type == "database" {
        item.get("title").and_then(|t| t.as_array())
    } else {
        item.get("properties").and_then(|p| p.as_object()).and_then(|props| {
            props.values().find(|v| v.get("type").and_then(|t| t.as_str()) == Some("title")).and_then(|v| v.get("title")).and_then(|t| t.as_array())
        })
    };
    let text: String = title_array
        .map(|arr| arr.iter().filter_map(|t| t.get("plain_text").and_then(|p| p.as_str())).collect())
        .unwrap_or_default();
    if text.is_empty() {
        "Untitled".to_string()
    } else {
        text
    }
}

#[tauri::command]
pub async fn connect_notion(db: State<'_, DbState>, token: String) -> Result<ConnectorRow, String> {
    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        net::require_internet(&conn)?;
    }

    let client = reqwest::Client::new();
    let resp = client
        .post("https://api.notion.com/v1/search")
        .bearer_auth(&token)
        .header("Notion-Version", "2022-06-28")
        .json(&serde_json::json!({ "page_size": 50 }))
        .send()
        .await
        .map_err(|e| e.to_string())?;

    if !resp.status().is_success() {
        return Err(format!("Notion rejected this token (HTTP {})", resp.status().as_u16()));
    }
    let data: NotionSearchResult = resp.json().await.map_err(|e| e.to_string())?;

    let mut pages = 0;
    let mut databases = 0;
    let items: Vec<(String, String, Option<String>)> = data
        .results
        .iter()
        .filter_map(|item| {
            let obj_type = item.get("object")?.as_str()?;
            let url = item.get("url").and_then(|u| u.as_str()).map(|s| s.to_string());
            let title = extract_notion_title(item, obj_type);
            if obj_type == "database" {
                databases += 1;
            } else {
                pages += 1;
            }
            Some((title, obj_type.to_string(), url))
        })
        .collect();

    let summary = format!("{pages} pages · {databases} databases shared");
    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        conn.execute("DELETE FROM connector_items WHERE connector_key = 'notion'", []).map_err(|e| e.to_string())?;
        for (title, obj_type, url) in &items {
            conn.execute(
                "INSERT INTO connector_items (connector_key, title, content, url) VALUES ('notion', ?1, ?2, ?3)",
                params![title, obj_type, url],
            )
            .map_err(|e| e.to_string())?;
        }
        upsert_connector(&conn, "notion", "Read-only · pages you select", &summary)?;
        activity::record(&conn, "link", &format!("Notion connected ({} items indexed)", items.len()))?;
    }

    keyring::Entry::new(KEYRING_SERVICE, "notion").and_then(|e| e.set_password(&token)).map_err(|e| e.to_string())?;

    let conn = db.0.lock().map_err(|e| e.to_string())?;
    connector_row(&conn, "notion")
}

// ---- Notes: macOS reads Apple Notes directly; other platforms watch a chosen folder ----

#[cfg(target_os = "macos")]
async fn fetch_note_titles() -> Result<Vec<String>, String> {
    let script = r#"set AppleScript's text item delimiters to linefeed
tell application "Notes"
    set noteNames to name of every note
end tell
return noteNames as text"#;
    let output = tokio::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!("Couldn't read Apple Notes: {}", String::from_utf8_lossy(&output.stderr).trim()));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text.lines().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
}

#[cfg(not(target_os = "macos"))]
async fn fetch_note_titles_from_folder(folder: &str) -> Result<Vec<String>, String> {
    let dir = std::path::Path::new(folder);
    let mut titles = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())?.flatten() {
        let path = entry.path();
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext == "txt" || ext == "md" {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                titles.push(stem.to_string());
            }
        }
    }
    Ok(titles)
}

#[tauri::command]
pub async fn sync_notes(db: State<'_, DbState>, folder: Option<String>) -> Result<ConnectorRow, String> {
    #[cfg(target_os = "macos")]
    let titles = fetch_note_titles().await?;

    #[cfg(not(target_os = "macos"))]
    let titles = {
        let folder = folder.ok_or_else(|| "Choose a notes folder first.".to_string())?;
        fetch_note_titles_from_folder(&folder).await?
    };
    #[cfg(target_os = "macos")]
    let _ = folder; // unused on macOS — Apple Notes needs no folder selection

    let scope = if cfg!(target_os = "macos") { "Read-only · Apple Notes" } else { "Read-only · notes folder" };
    let summary = format!("{} notes synced", titles.len());

    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        conn.execute("DELETE FROM connector_items WHERE connector_key = 'notes'", []).map_err(|e| e.to_string())?;
        for title in &titles {
            conn.execute("INSERT INTO connector_items (connector_key, title) VALUES ('notes', ?1)", params![title])
                .map_err(|e| e.to_string())?;
        }
        upsert_connector(&conn, "notes", scope, &summary)?;
        activity::record(&conn, "pencil", &format!("Notes synced ({} items indexed)", titles.len()))?;
    }

    let conn = db.0.lock().map_err(|e| e.to_string())?;
    connector_row(&conn, "notes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_title_from_database_object() {
        let item = serde_json::json!({
            "object": "database",
            "title": [{ "plain_text": "Tasks" }]
        });
        assert_eq!(extract_notion_title(&item, "database"), "Tasks");
    }

    #[test]
    fn extract_title_from_page_properties() {
        let item = serde_json::json!({
            "object": "page",
            "properties": {
                "Name": { "type": "title", "title": [{ "plain_text": "Packing list" }] }
            }
        });
        assert_eq!(extract_notion_title(&item, "page"), "Packing list");
    }

    #[test]
    fn missing_title_falls_back_to_untitled() {
        let item = serde_json::json!({ "object": "page", "properties": {} });
        assert_eq!(extract_notion_title(&item, "page"), "Untitled");
    }
}
