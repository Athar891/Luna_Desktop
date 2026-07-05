use crate::commands::activity;
use crate::commands::chat::{OllamaClientState, DEFAULT_MODEL};
use crate::db::DbState;
use crate::documents;
use rusqlite::{params, Connection};
use std::path::Path;
use tauri::State;

/// Persisted chat content is prefixed with this marker so the frontend can render
/// a file chip instead of plain text, without needing a separate message-kind column.
pub const FILE_MARKER: &str = "[[file]] ";

fn insert_message(conn: &Connection, conversation_id: i64, role: &str, content: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO messages (conversation_id, role, content) VALUES (?1, ?2, ?3)",
        params![conversation_id, role, content],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn summarize_document(
    window: tauri::Window,
    db: State<'_, DbState>,
    ollama_client: State<'_, OllamaClientState>,
    conversation_id: i64,
    path: String,
    model: String,
) -> Result<String, String> {
    let model = if model.is_empty() { DEFAULT_MODEL.to_string() } else { model };
    let filename = Path::new(&path).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| path.clone());
    let doc = documents::extract(Path::new(&path))?;

    let file_label = match doc.page_count {
        Some(p) => format!("{filename} · {p} page{}", if p == 1 { "" } else { "s" }),
        None => format!("{filename} · {} words", doc.word_count),
    };

    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        insert_message(&conn, conversation_id, "user", &format!("{FILE_MARKER}{file_label}"))?;
        activity::record(&conn, "file", &format!("Read {filename}"))?;
    }

    let sid = uuid::Uuid::new_v4().to_string();
    let summary = documents::summarize(&ollama_client.0, &window, &sid, &doc.text, &model).await.map_err(|e| e.to_string())?;

    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        insert_message(&conn, conversation_id, "assistant", &summary)?;
    }

    Ok(summary)
}
