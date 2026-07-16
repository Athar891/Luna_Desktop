use crate::commands::chat::OllamaClientState;
use crate::db::DbState;
use crate::gmail::api::{call, GmailEndpoint};
use crate::gmail::oauth::{self, GmailTokens, PendingOAuth};
use crate::gmail::sync::{self, header_value};
use crate::gmail::{compose, retrieval};
use crate::memory;
use crate::net;
use crate::ollama;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};

pub struct GmailOAuthState(pub Mutex<Option<PendingOAuth>>);

/// Kicks off the loopback OAuth flow and returns immediately — progress is reported via
/// `gmail:oauth-status` events (`opening_browser` / `exchanging_code` / `syncing` / `done` /
/// `error`), since the full flow (waiting for the user's browser interaction, then a
/// potentially slow initial sync) can't reasonably be a single blocking command call.
#[tauri::command]
pub async fn start_gmail_oauth(app: AppHandle, oauth_state: State<'_, GmailOAuthState>, client_id: String, client_secret: String) -> Result<(), String> {
    {
        let db = app.state::<DbState>();
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        net::require_internet(&conn)?;
    }

    let verifier = oauth::pkce_verifier();
    let challenge = oauth::pkce_challenge(&verifier);
    let state_param = uuid::Uuid::new_v4().simple().to_string();
    let (server, port) = oauth::bind_loopback()?;
    let redirect_uri = format!("http://127.0.0.1:{port}");
    let auth_url = oauth::build_auth_url(&client_id, &redirect_uri, &challenge, &state_param);

    *oauth_state.0.lock().map_err(|e| e.to_string())? = Some(PendingOAuth {
        code_verifier: verifier,
        state_param: state_param.clone(),
        client_id: client_id.clone(),
        client_secret: client_secret.clone(),
        created_at: Instant::now(),
    });

    let _ = app.emit("gmail:oauth-status", serde_json::json!({ "status": "opening_browser", "authUrl": auth_url }));

    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        run_oauth_flow(app2, server, redirect_uri).await;
    });

    Ok(())
}

async fn run_oauth_flow(app: AppHandle, server: tiny_http::Server, redirect_uri: String) {
    let emit_error = |app: &AppHandle, message: String| {
        let _ = app.emit("gmail:oauth-status", serde_json::json!({ "status": "error", "message": message }));
    };

    let oauth_state = app.state::<GmailOAuthState>();
    // Read the expected `state` back out of the stored PendingOAuth (the single source of
    // truth for this attempt) rather than threading a second, redundant copy of it through.
    let expected_state = {
        let guard = match oauth_state.0.lock() {
            Ok(g) => g,
            Err(e) => return emit_error(&app, e.to_string()),
        };
        match guard.as_ref() {
            Some(p) => p.state_param.clone(),
            None => return emit_error(&app, "The connection attempt was cancelled.".into()),
        }
    };

    let redirect_result = tokio::task::spawn_blocking(move || oauth::wait_for_redirect(server, &expected_state, Duration::from_secs(300))).await;
    let code = match redirect_result {
        Ok(Ok(code)) => code,
        Ok(Err(e)) => return emit_error(&app, e),
        Err(e) => return emit_error(&app, e.to_string()),
    };

    let pending = {
        let mut guard = match oauth_state.0.lock() {
            Ok(g) => g,
            Err(e) => return emit_error(&app, e.to_string()),
        };
        guard.take()
    };
    let Some(pending) = pending else {
        return emit_error(&app, "The connection attempt was cancelled.".into());
    };
    if pending.is_expired() {
        return emit_error(&app, "That took too long — please try connecting again.".into());
    }

    let _ = app.emit("gmail:oauth-status", serde_json::json!({ "status": "exchanging_code" }));
    let client = reqwest::Client::new();
    let tokens = match oauth::exchange_code(&client, &pending.client_id, &pending.client_secret, &code, &pending.code_verifier, &redirect_uri).await {
        Ok(t) => t,
        Err(e) => return emit_error(&app, e),
    };

    if let Err(e) = crate::gmail::store_tokens(&tokens) {
        return emit_error(&app, e);
    }

    let _ = app.emit("gmail:oauth-status", serde_json::json!({ "status": "syncing" }));
    let db = app.state::<DbState>();
    match sync::initial_sync(&db, &client, &tokens).await {
        Ok(row) => {
            let _ = app.emit("gmail:oauth-status", serde_json::json!({ "status": "done", "row": row }));
        }
        Err(e) => emit_error(&app, e),
    }
}

#[tauri::command]
pub fn cancel_gmail_oauth(oauth_state: State<GmailOAuthState>) -> Result<(), String> {
    *oauth_state.0.lock().map_err(|e| e.to_string())? = None;
    Ok(())
}

/// Manual re-sync — mirrors `sync_notes`, reuses the same stored tokens (refreshing the
/// access token first if it's near expiry) rather than re-running the OAuth dance.
#[tauri::command]
pub async fn sync_gmail_now(db: State<'_, DbState>) -> Result<crate::commands::connectors::ConnectorRow, String> {
    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        net::require_internet(&conn)?;
    }
    let mut tokens: GmailTokens = crate::gmail::load_tokens()?;
    let client = reqwest::Client::new();
    if let Err(e) = crate::gmail::ensure_fresh(&client, &mut tokens).await {
        if e.contains("invalid_grant") {
            return Err("Gmail's connection expired — please reconnect it from Connectors.".into());
        }
        return Err(e);
    }
    sync::initial_sync(&db, &client, &tokens).await
}

/// A fully-resolved draft ready for the frontend's confirm/cancel action card — everything
/// `create_gmail_draft` needs to build the actual MIME message is already decided here, so
/// confirming doesn't have to re-resolve "which email" a second time.
#[derive(Serialize, Deserialize, Clone)]
pub struct GmailDraftProposal {
    pub thread_id: String,
    pub message_id_header: String,
    pub references_header: Option<String>,
    pub to: String,
    pub subject: String,
    pub body: String,
}

fn reply_subject(original: &str) -> String {
    if original.trim_start().to_lowercase().starts_with("re:") {
        original.trim().to_string()
    } else {
        format!("Re: {}", original.trim())
    }
}

/// Resolves which email a "reply to ..." request refers to (same recency-vs-relevance logic
/// used for chat grounding), fetches that message live to get reliable threading headers
/// (`From`/`Message-ID`/`References` aren't stored at sync time — one fresh fetch here is far
/// cheaper than adding sync-time columns for headers only draft-replies need), then asks the
/// local model to draft a reply body. Returns a proposal for the frontend's confirm card —
/// nothing is sent to Gmail yet.
#[tauri::command]
pub async fn propose_gmail_reply(
    db: State<'_, DbState>,
    ollama_client: State<'_, OllamaClientState>,
    message: String,
    model: String,
) -> Result<GmailDraftProposal, String> {
    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        net::require_internet(&conn)?;
    }

    let query_embedding = memory::embed(&ollama_client.0, &message).await.ok();
    let target = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        retrieval::resolve_one(&conn, &message, query_embedding.as_deref())
    };
    let Some(target) = target else {
        return Err("There's no synced email to reply to yet — connect Gmail and sync at least once first.".into());
    };

    let mut tokens: GmailTokens = crate::gmail::load_tokens()?;
    let client = reqwest::Client::new();
    if let Err(e) = crate::gmail::ensure_fresh(&client, &mut tokens).await {
        if e.contains("invalid_grant") {
            return Err("Gmail's connection expired — please reconnect it from Connectors.".into());
        }
        return Err(e);
    }

    let full_message = call(&client, &tokens.access_token, &GmailEndpoint::GetMessage { id: &target.external_id }).await?;
    let headers: Vec<serde_json::Value> =
        full_message.get("payload").and_then(|p| p.get("headers")).and_then(|h| h.as_array()).cloned().unwrap_or_default();
    let to = header_value(&headers, "Reply-To").or_else(|| header_value(&headers, "From")).unwrap_or_default().to_string();
    let message_id_header = header_value(&headers, "Message-ID").unwrap_or_default().to_string();
    let references_header = header_value(&headers, "References").map(str::to_string);
    if to.is_empty() || message_id_header.is_empty() {
        return Err("Couldn't read that email's headers well enough to build a reply.".into());
    }

    let draft_prompt = format!(
        "Draft a concise, polite email reply. Only output the reply body text — no subject line, no headers, no \"Dear ...\" \
         placeholders you can't fill in, just the message.\n\n\
         Original email:\nSubject: {}\n{}\n\n\
         What the user wants the reply to say: {}",
        target.title, target.content, message
    );
    let model = if model.is_empty() { crate::commands::chat::DEFAULT_MODEL.to_string() } else { model };
    let body = ollama::generate(&ollama_client.0, &model, &draft_prompt).await.map_err(|e| e.to_string())?;

    Ok(GmailDraftProposal {
        thread_id: target.thread_id,
        message_id_header,
        references_header,
        to,
        subject: reply_subject(&target.title),
        body: body.trim().to_string(),
    })
}

/// Creates the draft in the user's real Gmail Drafts folder — the only place a
/// `GmailDraftProposal` can end up doing anything, and only after the user clicks Confirm on
/// the action card. Goes through the closed `GmailEndpoint` enum, which has no send-capable
/// variant to reach for even by mistake.
#[tauri::command]
pub async fn create_gmail_draft(db: State<'_, DbState>, proposal: GmailDraftProposal) -> Result<(), String> {
    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        net::require_internet(&conn)?;
    }
    let mut tokens: GmailTokens = crate::gmail::load_tokens()?;
    let client = reqwest::Client::new();
    if let Err(e) = crate::gmail::ensure_fresh(&client, &mut tokens).await {
        if e.contains("invalid_grant") {
            return Err("Gmail's connection expired — please reconnect it from Connectors.".into());
        }
        return Err(e);
    }

    let raw = compose::build_reply_mime(&proposal.to, &proposal.subject, &proposal.body, &proposal.message_id_header, proposal.references_header.as_deref());
    call(&client, &tokens.access_token, &GmailEndpoint::CreateDraft { raw_message: &raw, thread_id: &proposal.thread_id }).await?;
    Ok(())
}
