use crate::db::DbState;
use std::collections::HashMap;
use tauri::State;

/// Matches the `KEYRING_SERVICE` constant in `commands/connectors.rs` and `gmail/mod.rs` — same
/// OS keychain namespace, distinct entry key ("openai_api_key" vs "gmail"/"notion").
const KEYRING_SERVICE: &str = "com.athar.luna";
/// Live Share 2.0 renamed the entry from "openai_vision_api_key": the same key now also powers
/// the Realtime voice session and TTS voice preview, so a vision-specific name misdescribes it.
const OPENAI_KEYRING_KEY: &str = "openai_api_key";
/// Pre-Live-Share-2.0 entry name. Read once by `load_openai_api_key`'s read-through migration
/// (move, never copy — the credential must not exist under two names) and then deleted.
const LEGACY_OPENAI_KEYRING_KEY: &str = "openai_vision_api_key";

#[tauri::command]
pub fn get_setting(db: State<DbState>, key: String) -> Result<Option<String>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    conn.query_row("SELECT value FROM settings WHERE key = ?1", [&key], |r| r.get(0))
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e.to_string()),
        })
}

#[tauri::command]
pub fn set_setting(db: State<DbState>, key: String, value: String) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![key, value],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn get_all_settings(db: State<DbState>) -> Result<HashMap<String, String>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn.prepare("SELECT key, value FROM settings").map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| e.to_string())?;
    let mut map = HashMap::new();
    for row in rows {
        let (k, v) = row.map_err(|e| e.to_string())?;
        map.insert(k, v);
    }
    Ok(map)
}

// ---- Phase 8C.3: OpenAI vision API key — macOS Keychain, never the plaintext settings table ----
//
// The key is a secret, unlike every other setting in this file (theme, model, reply length,
// etc.) which are plain preferences stored in the `settings` SQLite table — it follows the exact
// same Keychain pattern already established by `commands::connectors`/`gmail` (same
// `KEYRING_SERVICE` namespace, own entry key), not the plaintext table.

/// Validates `api_key` against the real OpenAI API (a cheap, no-inference `GET /v1/models` call)
/// before ever persisting it — mirrors `commands::connectors::connect_notion`'s "test then
/// store" pattern, so a typo'd key is caught immediately instead of surfacing later as an opaque
/// vision failure. Requires Internet Access to be enabled, same gate every other external-service
/// connector already requires.
#[tauri::command]
pub async fn save_openai_api_key(db: State<'_, DbState>, api_key: String) -> Result<(), String> {
    let trimmed = api_key.trim();
    if trimmed.is_empty() {
        return Err("API key must not be empty.".into());
    }
    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        crate::net::require_internet(&conn)?;
    }

    let client = reqwest::Client::new();
    let resp = client.get("https://api.openai.com/v1/models").bearer_auth(trimmed).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("OpenAI rejected this key (HTTP {}).", resp.status().as_u16()));
    }

    keyring::Entry::new(KEYRING_SERVICE, OPENAI_KEYRING_KEY).and_then(|e| e.set_password(trimmed)).map_err(|e| e.to_string())
}

/// Presence only — the raw key itself is never returned to the frontend by any command.
#[tauri::command]
pub fn has_openai_api_key() -> bool {
    load_openai_api_key().is_some()
}

#[tauri::command]
pub fn clear_openai_api_key() -> Result<(), String> {
    // Clear both names so a legacy entry can't silently resurrect via read-through migration.
    for key in [OPENAI_KEYRING_KEY, LEGACY_OPENAI_KEYRING_KEY] {
        if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, key) {
            let _ = entry.delete_credential();
        }
    }
    Ok(())
}

/// Non-Tauri helper reused by `commands::live_share::request_visual_guidance` and the Live Share
/// voice session to resolve OpenAI credentials — deliberately `pub(crate)`, never exposed as a
/// command that could return the raw key to the frontend.
///
/// Read-through migration from the pre-Live-Share-2.0 entry name: if the current entry is absent
/// but the legacy "openai_vision_api_key" entry exists, the credential is moved (written under
/// the new name, then deleted from the old) so exactly one copy ever exists. If the new write
/// fails, the legacy entry is left untouched and its value is still returned — never delete a
/// credential that hasn't landed under the new name.
pub(crate) fn load_openai_api_key() -> Option<String> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, OPENAI_KEYRING_KEY).ok()?;
    if let Ok(password) = entry.get_password() {
        return Some(password);
    }

    let legacy = keyring::Entry::new(KEYRING_SERVICE, LEGACY_OPENAI_KEYRING_KEY).ok()?;
    let password = legacy.get_password().ok()?;
    if entry.set_password(&password).is_ok() {
        let _ = legacy.delete_credential();
    }
    Some(password)
}
