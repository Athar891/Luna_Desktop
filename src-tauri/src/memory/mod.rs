use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

/// Embeddings are stored as raw little-endian f32 BLOBs and ranked with brute-force cosine
/// similarity in Rust. At the memory-list scale this app operates at (dozens to low hundreds
/// of entries), that's simpler and lighter than embedding a full vector-DB crate — the PRD's
/// own documented fallback if a heavier vector store proves unnecessary.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MemoryRow {
    pub id: i64,
    pub category: String,
    pub content: String,
    pub source_conversation_id: Option<i64>,
    pub created_at: String,
}

/// Public so other connector-item embedding consumers (e.g. `gmail::sync`, `gmail_context` in
/// `commands/chat.rs`) can reuse the same blob encoding rather than duplicating it.
pub fn embedding_to_blob(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

pub fn blob_to_embedding(b: &[u8]) -> Vec<f32> {
    b.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na * nb)
    }
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    embedding: Vec<f32>,
}

pub async fn embed(client: &reqwest::Client, text: &str) -> anyhow::Result<Vec<f32>> {
    let resp: EmbeddingResponse = client
        .post(format!("{}/api/embeddings", crate::ollama::BASE_URL))
        .json(&serde_json::json!({ "model": "nomic-embed-text", "prompt": text }))
        .send()
        .await?
        .json()
        .await?;
    Ok(resp.embedding)
}

pub fn save_memory(
    conn: &Connection,
    category: &str,
    content: &str,
    source_conversation_id: Option<i64>,
    embedding: Option<&[f32]>,
) -> Result<MemoryRow, String> {
    let blob = embedding.map(embedding_to_blob);
    conn.execute(
        "INSERT INTO memories (category, content, source_conversation_id, embedding) VALUES (?1, ?2, ?3, ?4)",
        params![category, content, source_conversation_id, blob],
    )
    .map_err(|e| e.to_string())?;
    let id = conn.last_insert_rowid();
    let created_at: String = conn
        .query_row("SELECT created_at FROM memories WHERE id = ?1", params![id], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    Ok(MemoryRow {
        id,
        category: category.to_string(),
        content: content.to_string(),
        source_conversation_id,
        created_at,
    })
}

pub fn list_memories(conn: &Connection) -> Result<Vec<MemoryRow>, String> {
    let mut stmt = conn
        .prepare("SELECT id, category, content, source_conversation_id, created_at FROM memories ORDER BY id DESC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok(MemoryRow {
                id: r.get(0)?,
                category: r.get(1)?,
                content: r.get(2)?,
                source_conversation_id: r.get(3)?,
                created_at: r.get(4)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// Returns the top-k most similar memories to `query_embedding`, above a minimum relevance floor.
pub fn recall(conn: &Connection, query_embedding: &[f32], top_k: usize) -> Result<Vec<MemoryRow>, String> {
    let mut stmt = conn
        .prepare("SELECT id, category, content, source_conversation_id, created_at, embedding FROM memories WHERE embedding IS NOT NULL")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            let embedding: Vec<u8> = r.get(5)?;
            Ok((
                MemoryRow {
                    id: r.get(0)?,
                    category: r.get(1)?,
                    content: r.get(2)?,
                    source_conversation_id: r.get(3)?,
                    created_at: r.get(4)?,
                },
                blob_to_embedding(&embedding),
            ))
        })
        .map_err(|e| e.to_string())?;

    let mut scored: Vec<(f32, MemoryRow)> = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|(row, emb)| (cosine_similarity(query_embedding, &emb), row))
        .filter(|(score, _)| *score > 0.5)
        .collect();

    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    Ok(scored.into_iter().take(top_k).map(|(_, row)| row).collect())
}

pub fn delete_memory(conn: &Connection, id: i64) -> Result<(), String> {
    conn.execute("DELETE FROM memories WHERE id = ?1", params![id]).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn delete_all_memories(conn: &Connection) -> Result<(), String> {
    conn.execute("DELETE FROM memories", []).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_identical_vectors_is_one() {
        let v = vec![1.0, 2.0, 3.0];
        assert!((cosine_similarity(&v, &v) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn cosine_orthogonal_is_zero() {
        assert!((cosine_similarity(&[1.0, 0.0], &[0.0, 1.0])).abs() < 1e-6);
    }

    #[test]
    fn blob_roundtrip_preserves_values() {
        let v = vec![0.5f32, -1.25, 3.0, -0.0001];
        let blob = embedding_to_blob(&v);
        let back = blob_to_embedding(&blob);
        assert_eq!(v, back);
    }

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../migrations/0004_memory.sql")).unwrap();
        conn
    }

    #[test]
    fn recall_ranks_by_similarity() {
        let conn = test_conn();
        save_memory(&conn, "fact", "close match", None, Some(&[1.0, 0.0, 0.0])).unwrap();
        save_memory(&conn, "fact", "far match", None, Some(&[0.0, 1.0, 0.0])).unwrap();
        let results = recall(&conn, &[1.0, 0.0, 0.0], 5).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].content, "close match");
    }

    #[test]
    fn delete_all_clears_table() {
        let conn = test_conn();
        save_memory(&conn, "fact", "a", None, None).unwrap();
        save_memory(&conn, "fact", "b", None, None).unwrap();
        delete_all_memories(&conn).unwrap();
        assert_eq!(list_memories(&conn).unwrap().len(), 0);
    }
}
