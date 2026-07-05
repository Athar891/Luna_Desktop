use crate::commands::activity;
use crate::db::DbState;
use crate::memory;
use crate::ollama::{self, ChatMessage};
use rusqlite::{params, Connection};
use serde::Serialize;
use std::sync::Mutex;
use tauri::{Emitter, State};

/// Hardcoded until Phase 8 wires a model picker into Settings.
pub const DEFAULT_MODEL: &str = "phi3:mini";

pub struct OllamaClientState(pub reqwest::Client);

#[derive(Serialize)]
pub struct Conversation {
    pub id: i64,
    pub title: String,
    pub created_at: String,
}

#[derive(Serialize)]
pub struct ChatMessageRow {
    pub id: i64,
    pub conversation_id: i64,
    pub role: String,
    pub content: String,
    pub created_at: String,
}

#[tauri::command]
pub fn list_conversations(db: State<DbState>) -> Result<Vec<Conversation>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT id, title, created_at FROM conversations ORDER BY id DESC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok(Conversation { id: r.get(0)?, title: r.get(1)?, created_at: r.get(2)? })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_conversation(db: State<DbState>) -> Result<Conversation, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    conn.execute("INSERT INTO conversations (title) VALUES ('New conversation')", [])
        .map_err(|e| e.to_string())?;
    let id = conn.last_insert_rowid();
    let created_at: String = conn
        .query_row("SELECT created_at FROM conversations WHERE id = ?1", params![id], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    Ok(Conversation { id, title: "New conversation".into(), created_at })
}

#[tauri::command]
pub fn get_messages(db: State<DbState>, conversation_id: i64) -> Result<Vec<ChatMessageRow>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT id, conversation_id, role, content, created_at FROM messages WHERE conversation_id = ?1 ORDER BY id ASC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![conversation_id], |r| {
            Ok(ChatMessageRow {
                id: r.get(0)?,
                conversation_id: r.get(1)?,
                role: r.get(2)?,
                content: r.get(3)?,
                created_at: r.get(4)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

fn insert_message(conn: &Connection, conversation_id: i64, role: &str, content: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO messages (conversation_id, role, content) VALUES (?1, ?2, ?3)",
        params![conversation_id, role, content],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn maybe_title_conversation(conn: &Connection, conversation_id: i64, first_message: &str) -> Result<(), String> {
    let title: String = conn
        .query_row("SELECT title FROM conversations WHERE id = ?1", params![conversation_id], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if title == "New conversation" {
        let short: String = first_message.chars().take(48).collect();
        conn.execute("UPDATE conversations SET title = ?1 WHERE id = ?2", params![short, conversation_id])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn ollama_status(
    ollama_client: State<'_, OllamaClientState>,
    model: String,
) -> Result<ollama::OllamaStatus, String> {
    Ok(ollama::status(&ollama_client.0, &model).await)
}

#[tauri::command]
pub async fn ollama_pull_model(
    window: tauri::Window,
    ollama_client: State<'_, OllamaClientState>,
    model: String,
) -> Result<(), String> {
    ollama::pull_model(&ollama_client.0, &model, &window).await.map_err(|e| e.to_string())
}

fn extract_remembered_fact(content: &str) -> String {
    let re = regex::Regex::new(r"(?i)^remember\s+(that\s+)?").unwrap();
    let stripped = re.replace(content, "").to_string();
    if let Some(rest) = stripped.strip_prefix("i ").or_else(|| stripped.strip_prefix("I ")) {
        format!("I {rest}")
    } else {
        stripped
    }
}

fn style_instruction(reply_len: &str, tone: &str) -> String {
    let length = match reply_len {
        "Long" => "Give thorough, detailed replies.",
        "Medium" => "Keep replies a few sentences long.",
        _ => "Keep replies short — a sentence or two.",
    };
    let tone_desc = match tone {
        "Formal" => "Use a formal, professional tone.",
        "Playful" => "Use a playful, upbeat tone.",
        _ => "Use a casual, friendly tone.",
    };
    format!("{length} {tone_desc}")
}

#[tauri::command]
pub async fn send_message(
    window: tauri::Window,
    db: State<'_, DbState>,
    ollama_client: State<'_, OllamaClientState>,
    conversation_id: i64,
    content: String,
    asst_name: String,
    model: String,
    reply_len: String,
    tone: String,
) -> Result<String, String> {
    let model = if model.is_empty() { DEFAULT_MODEL.to_string() } else { model };

    if content.trim().to_lowercase().starts_with("remember") {
        return remember_and_reply(&window, &db, &ollama_client, conversation_id, &content).await;
    }

    let query_embedding = memory::embed(&ollama_client.0, &content).await.ok();

    let (history, sid) = {
        let conn = lock(&db.0)?;
        insert_message(&conn, conversation_id, "user", &content)?;
        maybe_title_conversation(&conn, conversation_id, &content)?;

        let mut stmt = conn
            .prepare("SELECT role, content FROM messages WHERE conversation_id = ?1 ORDER BY id ASC")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![conversation_id], |r| {
                Ok(ChatMessage { role: r.get(0)?, content: r.get(1)? })
            })
            .map_err(|e| e.to_string())?;
        let mut history: Vec<ChatMessage> = rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;

        let mut system_prompt = format!(
            "You are {asst_name}, a local, privacy-first AI assistant running entirely on the user's device. {}",
            style_instruction(&reply_len, &tone)
        );
        if let Some(emb) = &query_embedding {
            let recalled = memory::recall(&conn, emb, 3)?;
            if !recalled.is_empty() {
                let facts: Vec<String> = recalled.iter().map(|m| format!("- {}", m.content)).collect();
                system_prompt.push_str(&format!("\n\nKnown about the user:\n{}", facts.join("\n")));
            }
        }
        history.insert(0, ChatMessage { role: "system".into(), content: system_prompt });
        (history, uuid::Uuid::new_v4().to_string())
    };

    let full = ollama::chat_stream(&ollama_client.0, &model, history, &window, &sid)
        .await
        .map_err(|e| e.to_string())?;

    {
        let conn = lock(&db.0)?;
        insert_message(&conn, conversation_id, "assistant", &full)?;
    }
    Ok(full)
}

/// Bypasses the model entirely for explicit "remember ..." messages — mirrors the prototype's
/// lightweight keyword intercept rather than routing through the full LLM for a deterministic action.
async fn remember_and_reply(
    window: &tauri::Window,
    db: &State<'_, DbState>,
    ollama_client: &State<'_, OllamaClientState>,
    conversation_id: i64,
    content: &str,
) -> Result<String, String> {
    let fact = extract_remembered_fact(content);
    let embedding = memory::embed(&ollama_client.0, &fact).await.ok();

    let mem_row = {
        let conn = lock(&db.0)?;
        insert_message(&conn, conversation_id, "user", content)?;
        maybe_title_conversation(&conn, conversation_id, content)?;
        let row = memory::save_memory(&conn, "preference", &fact, Some(conversation_id), embedding.as_deref())?;
        activity::record(&conn, "memory", "Saved memory (preference)")?;
        row
    };

    let reply = "Got it — I'll remember that. It's saved locally and you can see or delete it anytime under Memory.".to_string();
    let sid = uuid::Uuid::new_v4().to_string();
    let _ = window.emit("chat:token", serde_json::json!({ "sid": sid, "token": reply }));
    let _ = window.emit("chat:done", serde_json::json!({ "sid": sid }));
    let _ = window.emit(
        "memory:saved",
        serde_json::json!({ "id": mem_row.id, "content": mem_row.content, "created_at": mem_row.created_at }),
    );

    {
        let conn = lock(&db.0)?;
        insert_message(&conn, conversation_id, "assistant", &reply)?;
    }
    Ok(reply)
}

fn lock(m: &Mutex<Connection>) -> Result<std::sync::MutexGuard<'_, Connection>, String> {
    m.lock().map_err(|e| e.to_string())
}
