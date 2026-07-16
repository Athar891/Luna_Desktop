use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const SCOPE: &str = "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/gmail.compose";

/// A pending, not-yet-completed OAuth attempt — lives only in memory (matches the
/// `GuidanceState`/`VoiceState` precedent), never touches the DB. If the app quits or the
/// user abandons the flow, this is simply lost and they click Connect again — the same
/// recovery a browser-based OAuth flow would need if the tab were closed mid-flow.
pub struct PendingOAuth {
    pub code_verifier: String,
    pub state_param: String,
    pub client_id: String,
    pub client_secret: String,
    pub created_at: Instant,
}

const PENDING_TIMEOUT_SECS: u64 = 300;

impl PendingOAuth {
    pub fn is_expired(&self) -> bool {
        self.created_at.elapsed().as_secs() > PENDING_TIMEOUT_SECS
    }
}

/// Everything needed to call the Gmail API and to refresh, stored as one JSON blob in the OS
/// keychain (`keyring::Entry::new(KEYRING_SERVICE, "gmail")`) — never in the plaintext SQLite
/// DB, matching the Notion token precedent rather than the weaker Home-Assistant-token one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GmailTokens {
    pub client_id: String,
    pub client_secret: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: i64,
}

/// Two concatenated UUIDv4 hex strings = 64 chars, well within RFC 7636's 43-128 range, and
/// hex digits are already in the unreserved charset — no extra encoding needed.
pub fn pkce_verifier() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

pub fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

pub fn build_auth_url(client_id: &str, redirect_uri: &str, challenge: &str, state_param: &str) -> String {
    format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&code_challenge={}&code_challenge_method=S256&state={}&access_type=offline&prompt=consent",
        urlencoding::encode(client_id),
        urlencoding::encode(redirect_uri),
        urlencoding::encode(SCOPE),
        challenge,
        state_param,
    )
}

fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter_map(|pair| {
            let mut parts = pair.splitn(2, '=');
            let k = parts.next()?;
            let v = parts.next().unwrap_or("");
            Some((urlencoding::decode(k).ok()?.into_owned(), urlencoding::decode(v).ok()?.into_owned()))
        })
        .collect()
}

/// Binds the loopback listener and returns it with the port to embed in the redirect_uri.
/// Google's "Desktop app" OAuth client type accepts `http://127.0.0.1` on any port without
/// pre-registration, so binding to port 0 and letting the OS pick is safe here.
pub fn bind_loopback() -> Result<(tiny_http::Server, u16), String> {
    let server = tiny_http::Server::http("127.0.0.1:0").map_err(|e| e.to_string())?;
    let port = server.server_addr().to_ip().ok_or("loopback is always an IP addr")?.port();
    Ok((server, port))
}

/// Blocks (call via `spawn_blocking`) for the single OAuth redirect request. Rejects a
/// mismatched `state` (CSRF) before ever looking at the code.
pub fn wait_for_redirect(server: tiny_http::Server, expected_state: &str, timeout: Duration) -> Result<String, String> {
    let request = server
        .recv_timeout(timeout)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "Timed out waiting for the browser redirect.".to_string())?;
    let url = request.url().to_string();
    let query = url.splitn(2, '?').nth(1).unwrap_or("").to_string();
    let params = parse_query(&query);

    let response = tiny_http::Response::from_string("You can close this tab and return to Luna.");
    let _ = request.respond(response);

    let returned_state = params.get("state").cloned().unwrap_or_default();
    if returned_state != expected_state {
        return Err("Google's redirect didn't match the expected request — please try connecting again.".into());
    }
    params.get("code").cloned().ok_or_else(|| "Google didn't return an authorization code.".to_string())
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    expires_in: i64,
}

pub async fn exchange_code(
    client: &reqwest::Client,
    client_id: &str,
    client_secret: &str,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<GmailTokens, String> {
    let resp = client
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("code", code),
            ("code_verifier", verifier),
            ("grant_type", "authorization_code"),
            ("redirect_uri", redirect_uri),
        ])
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("Google rejected the token exchange (HTTP {status}): {body}"));
    }
    let tokens: TokenResponse = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let refresh_token = tokens
        .refresh_token
        .ok_or_else(|| "Google didn't return a refresh token — please try connecting again.".to_string())?;
    Ok(GmailTokens {
        client_id: client_id.to_string(),
        client_secret: client_secret.to_string(),
        access_token: tokens.access_token,
        refresh_token,
        expires_at: chrono::Utc::now().timestamp() + tokens.expires_in,
    })
}

/// On `invalid_grant` (refresh token itself expired/revoked — expected roughly every 7 days
/// for an unverified/Testing-mode OAuth app) the error message contains "invalid_grant",
/// which callers check for to prompt a clean "Reconnect Gmail" rather than a raw error.
pub async fn refresh_access_token(client: &reqwest::Client, tokens: &mut GmailTokens) -> Result<(), String> {
    let resp = client
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("client_id", tokens.client_id.as_str()),
            ("client_secret", tokens.client_secret.as_str()),
            ("refresh_token", tokens.refresh_token.as_str()),
            ("grant_type", "refresh_token"),
        ])
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("{body} (HTTP {status})"));
    }
    let refreshed: TokenResponse = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    tokens.access_token = refreshed.access_token;
    tokens.expires_at = chrono::Utc::now().timestamp() + refreshed.expires_in;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_rfc7636_appendix_b_test_vector() {
        // https://datatracker.ietf.org/doc/html/rfc7636#appendix-B
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(pkce_challenge(verifier), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn generated_verifier_is_within_rfc7636_length_bounds() {
        let v = pkce_verifier();
        assert!(v.len() >= 43 && v.len() <= 128);
        assert!(v.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn pending_oauth_expires_after_timeout() {
        let mut p = PendingOAuth {
            code_verifier: String::new(),
            state_param: String::new(),
            client_id: String::new(),
            client_secret: String::new(),
            created_at: Instant::now(),
        };
        assert!(!p.is_expired());
        p.created_at = Instant::now() - Duration::from_secs(400);
        assert!(p.is_expired());
    }
}
