use super::api::{call, GmailEndpoint};
use super::mime_parse::extract_plain_text;
use super::oauth::GmailTokens;
use crate::commands::activity;
use crate::commands::connectors::{connector_row, upsert_connector, ConnectorRow};
use crate::db::DbState;
use crate::memory;
use futures_util::stream::{self, StreamExt};
use rusqlite::params;
use tauri::State;

const MAX_MESSAGES: usize = 200;
const CONCURRENCY: usize = 10;
/// Ollama's embedding endpoint is local, but still a network round trip per call — bounded
/// concurrency keeps a 200-message sync from serializing 200 sequential round trips.
const EMBED_CONCURRENCY: usize = 5;
/// Keeps embedding input (and therefore latency) bounded regardless of message body length —
/// enough context for a useful embedding without sending an entire multi-page email through it.
const EMBED_CHARS: usize = 4000;

fn epoch_ms_to_iso(ms_str: &str) -> Option<String> {
    let ms: i64 = ms_str.parse().ok()?;
    let dt = chrono::DateTime::from_timestamp_millis(ms)?;
    Some(dt.to_rfc3339())
}

async fn list_message_ids(client: &reqwest::Client, access_token: &str, max_results: usize) -> Result<Vec<String>, String> {
    let mut ids = Vec::new();
    let mut page_token: Option<String> = None;
    loop {
        let remaining = max_results - ids.len();
        let resp = call(
            client,
            access_token,
            &GmailEndpoint::ListMessages { page_token: page_token.as_deref(), max_results: remaining },
        )
        .await?;
        let page_ids: Vec<String> = resp
            .get("messages")
            .and_then(|m| m.as_array())
            .map(|arr| arr.iter().filter_map(|m| m.get("id").and_then(|i| i.as_str()).map(str::to_string)).collect())
            .unwrap_or_default();
        ids.extend(page_ids);

        let next_token = resp.get("nextPageToken").and_then(|t| t.as_str()).map(str::to_string);
        if ids.len() >= max_results || next_token.is_none() {
            break;
        }
        page_token = next_token;
    }
    ids.truncate(max_results);
    Ok(ids)
}

async fn fetch_all_messages(client: &reqwest::Client, access_token: &str, ids: Vec<String>) -> Vec<serde_json::Value> {
    stream::iter(ids)
        .map(|id| {
            let client = client.clone();
            let access_token = access_token.to_string();
            async move { call(&client, &access_token, &GmailEndpoint::GetMessage { id: &id }).await }
        })
        .buffer_unordered(CONCURRENCY)
        .filter_map(|result| async move { result.ok() }) // individual failures are skipped, not fatal to the whole sync
        .collect()
        .await
}

pub(crate) fn header_value<'a>(headers: &'a [serde_json::Value], name: &str) -> Option<&'a str> {
    headers.iter().find(|h| h.get("name").and_then(|n| n.as_str()) == Some(name)).and_then(|h| h.get("value")).and_then(|v| v.as_str())
}

/// Wipe+reinsert `connector_items` for `gmail` — same full-resync pattern already used for
/// Notion/Notes, cheap at 200 rows.
pub async fn initial_sync(db: &State<'_, DbState>, client: &reqwest::Client, tokens: &GmailTokens) -> Result<ConnectorRow, String> {
    let ids = list_message_ids(client, &tokens.access_token, MAX_MESSAGES).await?;
    let messages = fetch_all_messages(client, &tokens.access_token, ids).await;

    struct Row {
        subject: String,
        body: String,
        url: String,
        external_id: String,
        thread_id: String,
        item_date: Option<String>,
    }

    let mut rows = Vec::with_capacity(messages.len());
    for msg in &messages {
        let external_id = msg.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let thread_id = msg.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let item_date = msg.get("internalDate").and_then(|v| v.as_str()).and_then(epoch_ms_to_iso);
        let headers: Vec<serde_json::Value> = msg.get("payload").and_then(|p| p.get("headers")).and_then(|h| h.as_array()).cloned().unwrap_or_default();
        let subject = header_value(&headers, "Subject").unwrap_or("(no subject)").to_string();
        let body = msg.get("payload").and_then(extract_plain_text).unwrap_or_default();
        let url = format!("https://mail.google.com/mail/u/0/#all/{external_id}");
        rows.push(Row { subject, body, url, external_id, thread_id, item_date });
    }

    // Embed subject+body per message so chat grounding (Phase 3) can rank emails by relevance
    // to a question, not just recency — done at sync time (once) rather than per chat message
    // (200 network round trips on every question would be far too slow). A failed embed call
    // just leaves that row's embedding NULL; `gmail_context` falls back gracefully.
    // `buffered` (not `buffer_unordered`) — results are zipped back to `rows` by position below,
    // so the original order must be preserved even though up to EMBED_CONCURRENCY run at once.
    // Collected into owned `String`s first (rather than mapping over `rows.iter()` inline) so
    // the stream doesn't hold a borrow of `rows` across the async combinator chain.
    let embed_texts: Vec<String> =
        rows.iter().map(|r| format!("{}\n\n{}", r.subject, r.body.chars().take(EMBED_CHARS).collect::<String>())).collect();
    let embeddings: Vec<Option<Vec<f32>>> = stream::iter(embed_texts)
        .map(|text| {
            let client = client.clone();
            async move { memory::embed(&client, &text).await.ok() }
        })
        .buffered(EMBED_CONCURRENCY)
        .collect()
        .await;

    let conn = db.0.lock().map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM connector_items WHERE connector_key = 'gmail'", []).map_err(|e| e.to_string())?;
    for (row, embedding) in rows.iter().zip(embeddings.iter()) {
        let blob = embedding.as_deref().map(memory::embedding_to_blob);
        conn.execute(
            "INSERT INTO connector_items (connector_key, title, content, url, external_id, thread_id, item_date, embedding) VALUES ('gmail', ?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![row.subject, row.body, row.url, row.external_id, row.thread_id, row.item_date, blob],
        )
        .map_err(|e| e.to_string())?;
    }

    let summary = format!("{} messages synced", rows.len());
    upsert_connector(&conn, "gmail", "Read-only + draft-only · Primary inbox", &summary)?;
    activity::record(&conn, "mail", &format!("Gmail synced ({} messages indexed)", rows.len()))?;

    connector_row(&conn, "gmail")
}
