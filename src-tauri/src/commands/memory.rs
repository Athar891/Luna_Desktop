use crate::commands::chat::OllamaClientState;
use crate::db::DbState;
use crate::memory::{self, MemoryRow};
use tauri::State;

#[tauri::command]
pub async fn save_memory(
    db: State<'_, DbState>,
    ollama_client: State<'_, OllamaClientState>,
    category: String,
    content: String,
    source_conversation_id: Option<i64>,
) -> Result<MemoryRow, String> {
    let embedding = memory::embed(&ollama_client.0, &content).await.ok();
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    memory::save_memory(&conn, &category, &content, source_conversation_id, embedding.as_deref())
}

#[tauri::command]
pub fn list_memories(db: State<DbState>) -> Result<Vec<MemoryRow>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    memory::list_memories(&conn)
}

#[tauri::command]
pub fn delete_memory(db: State<DbState>, id: i64) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    memory::delete_memory(&conn, id)
}

#[tauri::command]
pub fn delete_all_memories(db: State<DbState>) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    memory::delete_all_memories(&conn)
}
