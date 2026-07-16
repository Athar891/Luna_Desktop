use crate::memory;
use rusqlite::{params, Connection};

/// A synced Gmail message, shaped for both chat grounding (`commands::chat::gmail_context`)
/// and draft-reply target resolution — kept as one shared implementation so the two features
/// can't quietly diverge on what "the latest mail" or "the relevant email" means.
pub struct EmailRow {
    pub external_id: String,
    pub thread_id: String,
    pub title: String,
    pub content: String,
    pub url: String,
    pub item_date: Option<String>,
}

// external_id/thread_id/content/url are nullable columns (older or hand-built test rows may
// omit them) — read as `Option` and default rather than erroring the whole row out of the map.
fn row_from(r: &rusqlite::Row) -> rusqlite::Result<EmailRow> {
    Ok(EmailRow {
        external_id: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
        thread_id: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
        title: r.get(2)?,
        content: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        url: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
        item_date: r.get(5)?,
    })
}

/// "latest"/"newest"/"most recent"/"last email" style queries — pure embedding similarity
/// can't reliably answer these, since relevance and recency are different axes. `item_date`
/// (the message's real Gmail timestamp, not sync time) is a much stronger and cheaper signal
/// for this specific query shape.
pub fn is_recency_query(message: &str) -> bool {
    regex::Regex::new(r"(?i)latest|newest|most recent|last (email|mail)").map(|re| re.is_match(message)).unwrap_or(false)
}

pub fn most_recent(conn: &Connection, limit: i64) -> Vec<EmailRow> {
    let Ok(mut stmt) =
        conn.prepare("SELECT external_id, thread_id, title, content, url, item_date FROM connector_items WHERE connector_key = 'gmail' ORDER BY item_date DESC LIMIT ?1")
    else {
        return Vec::new();
    };
    stmt.query_map(params![limit], row_from).map(|rows| rows.filter_map(|r| r.ok()).collect()).unwrap_or_default()
}

/// Ranks synced Gmail items by relevance to `query_embedding`, most similar first. Falls back
/// to recency ordering if no query embedding is available or nothing has an embedding yet
/// (e.g. sync-time embed calls failed) — degraded, but never empty-handed.
pub fn by_relevance(conn: &Connection, query_embedding: Option<&[f32]>, limit: usize) -> Vec<EmailRow> {
    let Some(emb) = query_embedding else {
        return most_recent(conn, limit as i64);
    };
    let Ok(mut stmt) = conn
        .prepare("SELECT external_id, thread_id, title, content, url, item_date, embedding FROM connector_items WHERE connector_key = 'gmail' AND embedding IS NOT NULL")
    else {
        return most_recent(conn, limit as i64);
    };
    let rows: Vec<(EmailRow, Vec<u8>)> =
        stmt.query_map([], |r| Ok((row_from(r)?, r.get::<_, Vec<u8>>(6)?))).map(|rows| rows.filter_map(|r| r.ok()).collect()).unwrap_or_default();
    if rows.is_empty() {
        return most_recent(conn, limit as i64);
    }
    let mut scored: Vec<(f32, EmailRow)> =
        rows.into_iter().map(|(row, blob)| (memory::cosine_similarity(emb, &memory::blob_to_embedding(&blob)), row)).collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored.into_iter().take(limit).map(|(_, row)| row).collect()
}

/// Single-target resolution for actions that need exactly one email (e.g. "reply to the latest
/// mail" / "reply to Priya's email about the budget") — same recency-vs-relevance split as
/// `commands::chat::gmail_context`, just narrowed to the single best match.
pub fn resolve_one(conn: &Connection, message: &str, query_embedding: Option<&[f32]>) -> Option<EmailRow> {
    if is_recency_query(message) {
        return most_recent(conn, 1).into_iter().next();
    }
    by_relevance(conn, query_embedding, 1).into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../migrations/0006_connectors.sql")).unwrap();
        conn.execute_batch(include_str!("../../migrations/0008_connector_items_gmail_meta.sql")).unwrap();
        conn.execute_batch(include_str!("../../migrations/0009_connector_items_embedding.sql")).unwrap();
        conn
    }

    fn insert(conn: &Connection, external_id: &str, subject: &str, item_date: &str, embedding: Option<&[f32]>) {
        let blob = embedding.map(memory::embedding_to_blob);
        conn.execute(
            "INSERT INTO connector_items (connector_key, title, content, url, external_id, thread_id, item_date, embedding) \
             VALUES ('gmail', ?1, 'body', 'https://mail.google.com/x', ?2, 'thread', ?3, ?4)",
            params![subject, external_id, item_date, blob],
        )
        .unwrap();
    }

    #[test]
    fn resolve_one_recency_query_picks_newest_by_date() {
        let conn = test_conn();
        insert(&conn, "a", "old", "2026-07-01T09:00:00+00:00", Some(&[1.0, 0.0]));
        insert(&conn, "b", "new", "2026-07-08T09:00:00+00:00", Some(&[0.0, 1.0]));
        let row = resolve_one(&conn, "reply to the latest mail", Some(&[1.0, 0.0])).unwrap();
        assert_eq!(row.external_id, "b");
    }

    #[test]
    fn resolve_one_content_query_picks_most_similar() {
        let conn = test_conn();
        insert(&conn, "a", "budget numbers", "2026-07-01T09:00:00+00:00", Some(&[1.0, 0.0]));
        insert(&conn, "b", "unrelated", "2026-07-08T09:00:00+00:00", Some(&[0.0, 1.0]));
        let row = resolve_one(&conn, "reply to Priya's email about the budget", Some(&[1.0, 0.0])).unwrap();
        assert_eq!(row.external_id, "a");
    }

    #[test]
    fn resolve_one_returns_none_when_nothing_synced() {
        let conn = test_conn();
        assert!(resolve_one(&conn, "reply to the latest mail", None).is_none());
    }
}
