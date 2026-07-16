pub mod api;
pub mod compose;
pub mod mime_parse;
pub mod oauth;
pub mod retrieval;
pub mod sync;

use oauth::GmailTokens;

/// Matches the `KEYRING_SERVICE` constant in `commands/connectors.rs` — same OS keychain
/// namespace, just a different entry key ("gmail" vs "notion").
const KEYRING_SERVICE: &str = "com.athar.luna";
const KEYRING_KEY: &str = "gmail";

pub fn store_tokens(tokens: &GmailTokens) -> Result<(), String> {
    let json = serde_json::to_string(tokens).map_err(|e| e.to_string())?;
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_KEY).and_then(|e| e.set_password(&json)).map_err(|e| e.to_string())
}

pub fn load_tokens() -> Result<GmailTokens, String> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_KEY).map_err(|e| e.to_string())?;
    let json = entry.get_password().map_err(|_| "Gmail isn't connected.".to_string())?;
    serde_json::from_str(&json).map_err(|e| e.to_string())
}

/// Refreshes the access token in place (and re-persists it) if it's within 2 minutes of
/// expiring or already expired. On `invalid_grant` (the refresh token itself is dead —
/// expected roughly every 7 days for an unverified/Testing-mode Google app) the error string
/// contains "invalid_grant", which callers check for to show a clean "Reconnect Gmail"
/// prompt instead of a raw error.
pub async fn ensure_fresh(client: &reqwest::Client, tokens: &mut GmailTokens) -> Result<(), String> {
    let now = chrono::Utc::now().timestamp();
    if tokens.expires_at - now > 120 {
        return Ok(());
    }
    oauth::refresh_access_token(client, tokens).await?;
    store_tokens(tokens)
}
