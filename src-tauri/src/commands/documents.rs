use crate::commands::activity;
use crate::commands::chat::{style_instruction, OllamaClientState, DEFAULT_MODEL};
use crate::db::DbState;
use crate::documents;
use rusqlite::{params, Connection};
use std::path::Path;
use tauri::State;

// Note: `"[[file]] "` (matching FILE_MARKER in src/lib/ipc.ts) was the legacy single-file
// prefix. Nothing in Rust writes it anymore, but the frontend still parses it for old rows.

/// Prefix for a user turn that attached one or more documents. Format:
/// `{FILES_MARKER}{label1}||{label2}...\n{prompt text}`.
pub const FILES_MARKER: &str = "[[files]] ";

fn insert_message(conn: &Connection, conversation_id: i64, role: &str, content: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO messages (conversation_id, role, content) VALUES (?1, ?2, ?3)",
        params![conversation_id, role, content],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn doc_label(filename: &str, doc: &documents::DocumentText) -> String {
    match doc.page_count {
        Some(p) => format!("{filename} · {p} page{}", if p == 1 { "" } else { "s" }),
        None => format!("{filename} · {} words", doc.word_count),
    }
}

/// Answers an arbitrary prompt about one or more attached documents — not just a fixed
/// summary. An empty prompt falls back to "Summarize this document(s)." so attaching and
/// sending with no extra text still does something useful.
#[tauri::command]
pub async fn discuss_documents(
    window: tauri::Window,
    db: State<'_, DbState>,
    ollama_client: State<'_, OllamaClientState>,
    conversation_id: i64,
    paths: Vec<String>,
    prompt: String,
    model: String,
    reply_len: String,
    tone: String,
) -> Result<String, String> {
    if paths.is_empty() {
        return Err("No documents attached.".into());
    }
    let model = if model.is_empty() { DEFAULT_MODEL.to_string() } else { model };
    let prompt = {
        let trimmed = prompt.trim();
        if !trimmed.is_empty() {
            trimmed.to_string()
        } else if paths.len() > 1 {
            "Summarize these documents.".to_string()
        } else {
            "Summarize this document.".to_string()
        }
    };

    let mut labels = Vec::with_capacity(paths.len());
    let mut combined_text = String::new();
    for path in &paths {
        let doc = documents::extract(Path::new(path)).map_err(|e| format!("{path}: {e}"))?;
        let filename = Path::new(path).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| path.clone());
        labels.push(doc_label(&filename, &doc));
        combined_text.push_str(&format!("\n\n=== {filename} ===\n{}", doc.text));
    }

    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        insert_message(&conn, conversation_id, "user", &format!("{FILES_MARKER}{}\n{prompt}", labels.join("||")))?;
        activity::record(&conn, "file", &format!("Read {} document{}", paths.len(), if paths.len() == 1 { "" } else { "s" }))?;
    }

    let sid = uuid::Uuid::new_v4().to_string();
    let style = style_instruction(&reply_len, &tone);
    let answer = documents::discuss(&ollama_client.0, &window, &sid, &combined_text, &prompt, &style, &model)
        .await
        .map_err(|e| e.to_string())?;

    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        insert_message(&conn, conversation_id, "assistant", &answer)?;
    }

    Ok(answer)
}
