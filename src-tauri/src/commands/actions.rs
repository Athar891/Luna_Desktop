use crate::actions::{parse_reminder as parse_reminder_slots, ReminderSlots};
use crate::commands::activity;
use crate::commands::permissions;
use crate::db::DbState;
use chrono::TimeZone;
use rusqlite::params;
use serde::Serialize;
use std::path::PathBuf;
use tauri::{Manager, State};
use tauri_plugin_notification::NotificationExt;

#[derive(Serialize)]
pub struct ReminderSlotsPayload {
    pub text: String,
    pub when_label: String,
    pub remind_at: Option<String>,
}

impl From<ReminderSlots> for ReminderSlotsPayload {
    fn from(s: ReminderSlots) -> Self {
        Self { text: s.text, when_label: s.when_label, remind_at: s.remind_at }
    }
}

#[tauri::command]
pub fn parse_reminder(text: String) -> ReminderSlotsPayload {
    parse_reminder_slots(&text).into()
}

pub(crate) fn expand_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(p)
}

#[tauri::command]
pub async fn create_reminder(
    app: tauri::AppHandle,
    db: State<'_, DbState>,
    text: String,
    when_label: String,
    remind_at: Option<String>,
) -> Result<(), String> {
    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO reminders (text, when_label, remind_at) VALUES (?1, ?2, ?3)",
            params![text, when_label, remind_at],
        )
        .map_err(|e| e.to_string())?;
        activity::record(&conn, "bell", &format!("Created reminder \"{text}\""))?;
    }

    let _ = app
        .notification()
        .builder()
        .title("Reminder set")
        .body(format!("\"{text}\" — {when_label}"))
        .show();

    // Best-effort: if a concrete time within the next 72h was parsed, also fire at that time.
    if let Some(at) = remind_at {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(&at, "%Y-%m-%d %H:%M:%S") {
            if let chrono::LocalResult::Single(target) = chrono::Local.from_local_datetime(&naive) {
                let delta = target.signed_duration_since(chrono::Local::now());
                if delta.num_seconds() > 0 && delta.num_hours() <= 72 {
                    let app2 = app.clone();
                    let (text2, when2) = (text.clone(), when_label.clone());
                    tokio::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_secs(delta.num_seconds() as u64)).await;
                        let _ = app2.notification().builder().title("Reminder").body(format!("\"{text2}\" — {when2}")).show();
                    });
                }
            }
        }
    }

    Ok(())
}

#[tauri::command]
pub fn search_files(db: State<DbState>, scope: String, keyword: String) -> Result<Vec<String>, String> {
    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        if !permissions::is_granted(&conn, "files", &scope)? {
            return Err("Permission not granted for this folder".into());
        }
    }

    let root = expand_tilde(&scope);
    let kw = keyword.to_lowercase();
    let mut results = Vec::new();
    for entry in walkdir::WalkDir::new(&root).max_depth(4).into_iter().filter_map(|e| e.ok()) {
        if entry.file_type().is_file() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.to_lowercase().contains(&kw) {
                results.push(name);
                if results.len() >= 10 {
                    break;
                }
            }
        }
    }

    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        activity::record(&conn, "folder", &format!("Searched {scope} for \"{keyword}\""))?;
    }

    Ok(results)
}

#[tauri::command]
pub fn create_note(app: tauri::AppHandle, db: State<DbState>, content: String) -> Result<String, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?.join("notes");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let filename = format!("note_{}.md", chrono::Local::now().format("%Y%m%d_%H%M%S"));
    std::fs::write(dir.join(&filename), &content).map_err(|e| e.to_string())?;

    let conn = db.0.lock().map_err(|e| e.to_string())?;
    activity::record(&conn, "pencil", &format!("Created note \"{filename}\""))?;

    Ok(filename)
}

#[tauri::command]
pub async fn smart_home_toggle(db: State<'_, DbState>, device: String, action: String, ha_url: String, ha_token: String) -> Result<(), String> {
    if ha_url.trim().is_empty() || ha_token.trim().is_empty() {
        return Err("Home Assistant isn't configured yet — add a URL and token in Settings, or use the mock Home Assistant for testing.".into());
    }
    let domain = crate::homeassistant::domain_of(&device)?;
    let client = reqwest::Client::new();
    crate::homeassistant::call_service(&client, &ha_url, &ha_token, domain, &action, &device).await?;

    let conn = db.0.lock().map_err(|e| e.to_string())?;
    activity::record(&conn, "bulb", &format!("{device} → {action}"))?;
    Ok(())
}
