use std::time::Duration;

/// The only place Gmail HTTP requests are built. Deliberately has no `Send`/`MessagesSend`
/// variant — "Luna never sends email" (only ever drafts) is a property of this enum, not just
/// a convention a future call site could accidentally violate. New capabilities get a new
/// variant added here, on purpose, one at a time.
pub enum GmailEndpoint<'a> {
    ListMessages { page_token: Option<&'a str>, max_results: usize },
    GetMessage { id: &'a str },
    /// Creates a draft — `drafts.create`, never `drafts.send`/`messages.send`. `raw_message` is
    /// already-base64url-encoded RFC822 (see `gmail::compose::build_reply_mime`).
    CreateDraft { raw_message: &'a str, thread_id: &'a str },
}

pub fn backoff_delay(attempt: u32) -> Duration {
    let base = 2u64.saturating_pow(attempt).saturating_mul(1000);
    // Deterministic pseudo-jitter (no `rand` dependency needed for this) so retries from a
    // burst of concurrent requests don't all wake up at exactly the same millisecond.
    let jitter = (attempt as u64 * 137) % 500;
    Duration::from_millis((base + jitter).min(64_000))
}

const MAX_ATTEMPTS: u32 = 5;

/// Calls `endpoint`, retrying with truncated exponential backoff on 429 (rate limited).
/// Returns a plain `"unauthorized"` error string on 401 so callers can distinguish "needs a
/// token refresh" from every other failure, without retrying a request that can't succeed
/// until the access token itself is refreshed.
pub async fn call(client: &reqwest::Client, access_token: &str, endpoint: &GmailEndpoint<'_>) -> Result<serde_json::Value, String> {
    for attempt in 0..MAX_ATTEMPTS {
        let request = match endpoint {
            GmailEndpoint::ListMessages { page_token, max_results } => {
                let mut url = format!(
                    "https://gmail.googleapis.com/gmail/v1/users/me/messages?labelIds=INBOX&maxResults={}",
                    (*max_results).min(100)
                );
                if let Some(token) = page_token {
                    url.push_str(&format!("&pageToken={}", urlencoding::encode(token)));
                }
                client.get(url)
            }
            GmailEndpoint::GetMessage { id } => client.get(format!("https://gmail.googleapis.com/gmail/v1/users/me/messages/{id}?format=full")),
            GmailEndpoint::CreateDraft { raw_message, thread_id } => client
                .post("https://gmail.googleapis.com/gmail/v1/users/me/drafts")
                .json(&serde_json::json!({ "message": { "raw": raw_message, "threadId": thread_id } })),
        };

        let resp = request.bearer_auth(access_token).send().await.map_err(|e| e.to_string())?;
        let status = resp.status();

        if status.as_u16() == 429 {
            if attempt + 1 == MAX_ATTEMPTS {
                return Err("Gmail rate-limited this request too many times.".into());
            }
            tokio::time::sleep(backoff_delay(attempt)).await;
            continue;
        }
        if status.as_u16() == 401 {
            return Err("unauthorized".into());
        }
        if !status.is_success() {
            return Err(format!("Gmail request failed (HTTP {status})"));
        }
        return resp.json().await.map_err(|e| e.to_string());
    }
    Err("Gmail rate-limited this request too many times.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_is_clamped() {
        assert!(backoff_delay(0).as_millis() >= 1000 && backoff_delay(0).as_millis() < 2000);
        assert!(backoff_delay(5).as_millis() >= 32_000 && backoff_delay(5).as_millis() < 33_000);
        // Large attempt counts must still clamp at 64s, not overflow or grow unbounded.
        assert_eq!(backoff_delay(40).as_millis(), 64_000);
    }
}
