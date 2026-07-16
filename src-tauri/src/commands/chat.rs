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

/// `messages.conversation_id` has `ON DELETE CASCADE` (and `foreign_keys` is enabled on this
/// connection — see `db::init`), so deleting the conversation row also deletes its messages.
#[tauri::command]
pub fn delete_conversation(db: State<DbState>, conversation_id: i64) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM conversations WHERE id = ?1", params![conversation_id]).map_err(|e| e.to_string())?;
    Ok(())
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

/// Grounds note-related questions in the synced Notes connector data — otherwise the model
/// has no way to know what's in the user's notes and will guess. Only titles are synced (no
/// content, no per-note timestamps), so the prompt is explicit about that limitation rather
/// than letting the model imply it knows more than it does.
fn notes_context(conn: &Connection) -> Option<String> {
    let (connected, last_sync): (bool, Option<String>) =
        conn.query_row("SELECT connected, last_sync FROM connectors WHERE key = 'notes'", [], |r| Ok((r.get(0)?, r.get(1)?))).ok()?;
    if !connected {
        return None;
    }

    let mut stmt = conn.prepare("SELECT title FROM connector_items WHERE connector_key = 'notes' ORDER BY id").ok()?;
    let titles: Vec<String> = stmt.query_map([], |r| r.get::<_, String>(0)).ok()?.filter_map(|r| r.ok()).collect();

    if titles.is_empty() {
        return Some("The user's notes app is connected, but no notes have been synced yet.".to_string());
    }

    let synced_at = last_sync.as_deref().unwrap_or("an unknown time");
    let listed: Vec<String> = titles.iter().take(50).map(|t| format!("- {t}")).collect();
    Some(format!(
        "The user's notes app is connected (last synced {synced_at}). Only note titles are available — not \
         their content or individual write/edit dates — so be upfront about that if asked for something more \
         specific than a title. Synced note titles:\n{}",
        listed.join("\n")
    ))
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max).collect();
        t.push('…');
        t
    }
}

fn format_email(item: &crate::gmail::retrieval::EmailRow) -> String {
    format!(
        "Subject: {}\nDate: {}\nLink: {}\nBody: {}",
        item.title,
        item.item_date.as_deref().unwrap_or("unknown date"),
        item.url,
        truncate_chars(&item.content, 1500)
    )
}

/// Grounds Gmail-related chat questions in the synced Gmail connector data — otherwise the
/// model has no way to answer "what's my latest mail" or content-specific questions and will
/// guess. Unlike `notes_context`, also checks Internet Access directly (a paused connector
/// should behave like paused, not silently stale). Retrieval itself (recency-vs-relevance) is
/// shared with `gmail::retrieval::resolve_one`, used by the draft-reply command, so both
/// features agree on what "the latest mail" means.
fn gmail_context(conn: &Connection, message: &str, query_embedding: Option<&[f32]>) -> Option<String> {
    use crate::gmail::retrieval;

    if !crate::net::internet_access_enabled(conn) {
        return None;
    }
    let connected: bool =
        conn.query_row("SELECT connected FROM connectors WHERE key = 'gmail'", [], |r| r.get(0)).unwrap_or(false);
    if !connected {
        return None;
    }

    let count: i64 = conn.query_row("SELECT COUNT(*) FROM connector_items WHERE connector_key = 'gmail'", [], |r| r.get(0)).unwrap_or(0);
    if count == 0 {
        return Some("The user's Gmail is connected, but no emails have been synced yet.".to_string());
    }

    if retrieval::is_recency_query(message) {
        let item = retrieval::most_recent(conn, 1).into_iter().next()?;
        return Some(format!("The user's most recent email (from their connected Gmail inbox):\n{}", format_email(&item)));
    }

    let items = retrieval::by_relevance(conn, query_embedding, 5);
    let blocks: Vec<String> = items.iter().map(format_email).collect();
    let label = if query_embedding.is_some() {
        "Relevant emails from the user's connected Gmail inbox (ranked by relevance to their question)"
    } else {
        "Recent emails from the user's connected Gmail inbox"
    };
    Some(format!("{label}:\n\n{}", blocks.join("\n\n")))
}

pub(crate) fn style_instruction(reply_len: &str, tone: &str) -> String {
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
        if content.to_lowercase().contains("note") {
            if let Some(ctx) = notes_context(&conn) {
                system_prompt.push_str(&format!("\n\n{ctx}"));
            }
        }
        let lc = content.to_lowercase();
        if lc.contains("email") || lc.contains("mail") || lc.contains("inbox") || lc.contains("gmail") {
            if let Some(ctx) = gmail_context(&conn, &content, query_embedding.as_deref()) {
                system_prompt.push_str(&format!("\n\n{ctx}"));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../migrations/0001_init.sql")).unwrap();
        conn.execute_batch(include_str!("../../migrations/0006_connectors.sql")).unwrap();
        conn.execute_batch(include_str!("../../migrations/0008_connector_items_gmail_meta.sql")).unwrap();
        conn.execute_batch(include_str!("../../migrations/0009_connector_items_embedding.sql")).unwrap();
        conn
    }

    fn internet_on(conn: &Connection) {
        conn.execute("INSERT INTO settings (key, value) VALUES ('internet_access', 'true')", []).unwrap();
    }

    fn connect_gmail(conn: &Connection) {
        conn.execute(
            "INSERT INTO connectors (key, connected, scope, last_sync, summary) VALUES ('gmail', 1, 'Read-only + draft-only', '2026-07-08 10:00:00', '2 messages synced')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn no_context_when_notes_connector_not_connected() {
        let conn = test_conn();
        conn.execute(
            "INSERT INTO connectors (key, connected, scope, last_sync, summary) VALUES ('notes', 0, NULL, NULL, NULL)",
            [],
        )
        .unwrap();
        assert!(notes_context(&conn).is_none());
    }

    #[test]
    fn no_context_when_notes_connector_row_missing() {
        let conn = test_conn();
        assert!(notes_context(&conn).is_none());
    }

    #[test]
    fn lists_synced_titles_and_last_sync_when_connected() {
        let conn = test_conn();
        conn.execute(
            "INSERT INTO connectors (key, connected, scope, last_sync, summary) VALUES ('notes', 1, 'Read-only', '2026-07-06 10:00:00', '2 notes synced')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO connector_items (connector_key, title) VALUES ('notes', 'Grocery list')", []).unwrap();
        conn.execute("INSERT INTO connector_items (connector_key, title) VALUES ('notes', 'Trip planning')", []).unwrap();

        let ctx = notes_context(&conn).unwrap();
        assert!(ctx.contains("2026-07-06 10:00:00"));
        assert!(ctx.contains("Grocery list"));
        assert!(ctx.contains("Trip planning"));
        assert!(ctx.contains("Only note titles are available"));
    }

    #[test]
    fn connected_with_no_synced_items_says_so() {
        let conn = test_conn();
        conn.execute(
            "INSERT INTO connectors (key, connected, scope, last_sync, summary) VALUES ('notes', 1, 'Read-only', NULL, NULL)",
            [],
        )
        .unwrap();
        let ctx = notes_context(&conn).unwrap();
        assert!(ctx.contains("no notes have been synced yet"));
    }

    fn insert_email(conn: &Connection, subject: &str, body: &str, item_date: &str, embedding: Option<&[f32]>) {
        let blob = embedding.map(memory::embedding_to_blob);
        conn.execute(
            "INSERT INTO connector_items (connector_key, title, content, url, external_id, thread_id, item_date, embedding) \
             VALUES ('gmail', ?1, ?2, 'https://mail.google.com/x', 'id', 'thread', ?3, ?4)",
            params![subject, body, item_date, blob],
        )
        .unwrap();
    }

    #[test]
    fn gmail_context_none_when_not_connected() {
        let conn = test_conn();
        internet_on(&conn);
        assert!(gmail_context(&conn, "what's my latest mail", None).is_none());
    }

    #[test]
    fn gmail_context_none_when_connector_row_missing() {
        let conn = test_conn();
        internet_on(&conn);
        assert!(gmail_context(&conn, "what's my latest mail", None).is_none());
    }

    #[test]
    fn gmail_context_none_when_internet_off() {
        let conn = test_conn();
        connect_gmail(&conn);
        assert!(gmail_context(&conn, "what's my latest mail", None).is_none());
    }

    #[test]
    fn gmail_context_says_so_when_zero_items_synced() {
        let conn = test_conn();
        internet_on(&conn);
        connect_gmail(&conn);
        let ctx = gmail_context(&conn, "what's my latest mail", None).unwrap();
        assert!(ctx.contains("no emails have been synced yet"));
    }

    #[test]
    fn gmail_context_recency_query_ignores_embedding_similarity() {
        let conn = test_conn();
        internet_on(&conn);
        connect_gmail(&conn);
        // "close match" is the most similar to the query embedding, but "newest" is the most
        // recent by item_date — a recency query must return the latter regardless of similarity.
        insert_email(&conn, "close match", "body a", "2026-07-01T09:00:00+00:00", Some(&[1.0, 0.0, 0.0]));
        insert_email(&conn, "newest", "body b", "2026-07-08T09:00:00+00:00", Some(&[0.0, 1.0, 0.0]));

        let ctx = gmail_context(&conn, "what's my latest mail?", Some(&[1.0, 0.0, 0.0])).unwrap();
        assert!(ctx.contains("Subject: newest"));
        assert!(!ctx.contains("Subject: close match"));
    }

    #[test]
    fn gmail_context_content_query_ranks_by_embedding_similarity() {
        let conn = test_conn();
        internet_on(&conn);
        connect_gmail(&conn);
        insert_email(&conn, "budget numbers", "the numbers are here", "2026-07-01T09:00:00+00:00", Some(&[1.0, 0.0, 0.0]));
        insert_email(&conn, "unrelated", "totally different topic", "2026-07-08T09:00:00+00:00", Some(&[0.0, 1.0, 0.0]));

        let ctx = gmail_context(&conn, "did Priya send the budget numbers?", Some(&[1.0, 0.0, 0.0])).unwrap();
        let budget_pos = ctx.find("Subject: budget numbers").unwrap();
        let unrelated_pos = ctx.find("Subject: unrelated").unwrap();
        assert!(budget_pos < unrelated_pos);
    }
}
