use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tauri::Emitter;

pub const BASE_URL: &str = "http://localhost:11434";

#[derive(Debug, Clone, Serialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Serialize)]
pub struct OllamaStatus {
    pub running: bool,
    pub has_model: bool,
}

#[derive(Debug, Deserialize)]
struct TagsResponse {
    #[serde(default)]
    models: Vec<TagEntry>,
}

#[derive(Debug, Deserialize)]
struct TagEntry {
    name: String,
    /// Runtime-reported capability strings (e.g. `"completion"`, `"vision"`, `"embedding"`) —
    /// present directly on `/api/tags` entries in current Ollama versions (confirmed against a
    /// live local instance: Ollama 0.30.10 returns `"capabilities": ["completion", "vision"]`
    /// for an installed `moondream:latest`, and `["completion"]` only for `phi3:mini`/
    /// `gemma2:2b`). This is real runtime metadata, not a model-name guess — see
    /// `find_vision_capable_model`, which is the only thing in this codebase that decides
    /// whether a model may ever receive a screenshot.
    #[serde(default)]
    capabilities: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct PullChunk {
    status: String,
    #[serde(default)]
    completed: Option<u64>,
    #[serde(default)]
    total: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ChatChunk {
    #[serde(default)]
    message: Option<ChatChunkMessage>,
    #[serde(default)]
    done: bool,
}

#[derive(Debug, Deserialize)]
struct ChatChunkMessage {
    #[serde(default)]
    content: String,
}

pub async fn is_running(client: &reqwest::Client) -> bool {
    client
        .get(format!("{BASE_URL}/api/version"))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

pub async fn has_model(client: &reqwest::Client, model: &str) -> anyhow::Result<bool> {
    let resp: TagsResponse = client.get(format!("{BASE_URL}/api/tags")).send().await?.json().await?;
    Ok(resp.models.iter().any(|m| m.name == model || m.name.starts_with(&format!("{model}:"))))
}

/// Finds the first installed model whose runtime-reported `capabilities` include `"vision"` —
/// evidence-based, never a model-name substring guess (see `vision::ollama_provider`'s module
/// docs for why `TagEntry.capabilities` is trusted here and nowhere else). Returns `None` if
/// Ollama is unreachable, the response is malformed, or no installed model reports vision
/// capability — every one of those is the same "no local vision capability right now" outcome to
/// every caller, so they are deliberately not distinguished here (the caller only ever needs
/// `Option`, not a typed error — see `live_share::runtime::VisualGuidanceCapability::resolve`).
pub async fn find_vision_capable_model(client: &reqwest::Client) -> Option<String> {
    let resp: TagsResponse = client.get(format!("{BASE_URL}/api/tags")).send().await.ok()?.json().await.ok()?;
    resp.models.into_iter().find(|m| m.capabilities.iter().any(|c| c == "vision")).map(|m| m.name)
}

#[derive(Deserialize)]
struct GenerateResponse {
    response: String,
}

/// Non-streamed, one-shot completion — used for internal steps (e.g. map-reduce
/// summarization chunks) that shouldn't be shown token-by-token in the chat UI.
pub async fn generate(client: &reqwest::Client, model: &str, prompt: &str) -> anyhow::Result<String> {
    let resp: GenerateResponse = client
        .post(format!("{BASE_URL}/api/generate"))
        .json(&serde_json::json!({ "model": model, "prompt": prompt, "stream": false }))
        .send()
        .await?
        .json()
        .await?;
    Ok(resp.response)
}

/// Extracts and deserializes only the first balanced `{...}` object in `text`, tracking brace
/// depth (and skipping braces inside string literals) rather than naively spanning first-`{` to
/// last-`}` — guards against a small model hallucinating a second JSON blob after already
/// answering correctly, which a naive span would swallow along with the real answer. Shared by
/// every local-model planner in this codebase (`workmode::plan`, `skills::planner`,
/// `skills::intent`) — previously duplicated byte-for-byte in each, differing only in the target
/// deserialize type `T`.
pub fn extract_json_object<T: serde::de::DeserializeOwned>(text: &str) -> Option<T> {
    let bytes = text.as_bytes();
    let start = text.find('{')?;
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return serde_json::from_str(&text[start..=i]).ok();
                }
            }
            _ => {}
        }
    }
    None
}

/// Best-effort: if Ollama is installed but not currently running, try launching it as a
/// background process before giving up. Silently no-ops if the binary isn't on PATH —
/// the caller falls back to its normal "Ollama isn't running" error in that case.
async fn try_spawn_and_recheck(client: &reqwest::Client) -> bool {
    let spawned = std::process::Command::new("ollama")
        .arg("serve")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if spawned.is_err() {
        return false;
    }
    for _ in 0..10 {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        if is_running(client).await {
            return true;
        }
    }
    false
}

pub async fn status(client: &reqwest::Client, model: &str) -> OllamaStatus {
    let mut running = is_running(client).await;
    if !running {
        running = try_spawn_and_recheck(client).await;
    }
    let has_model = if running { has_model(client, model).await.unwrap_or(false) } else { false };
    OllamaStatus { running, has_model }
}

/// Streams NDJSON pull progress, emitting `ollama:pull-progress` events until done.
pub async fn pull_model(client: &reqwest::Client, model: &str, window: &tauri::Window) -> anyhow::Result<()> {
    let resp = client
        .post(format!("{BASE_URL}/api/pull"))
        .json(&serde_json::json!({ "name": model, "stream": true }))
        .send()
        .await?;

    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    while let Some(chunk) = stream.next().await {
        buf.push_str(&String::from_utf8_lossy(&chunk?));
        while let Some(pos) = buf.find('\n') {
            let line = buf[..pos].to_string();
            buf.drain(..=pos);
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(chunk) = serde_json::from_str::<PullChunk>(&line) {
                let pct = match (chunk.completed, chunk.total) {
                    (Some(c), Some(t)) if t > 0 => Some((c as f64 / t as f64) * 100.0),
                    _ => None,
                };
                let _ = window.emit(
                    "ollama:pull-progress",
                    serde_json::json!({ "status": chunk.status, "pct": pct, "done": false }),
                );
            }
        }
    }
    let _ = window.emit("ollama:pull-progress", serde_json::json!({ "status": "done", "pct": 100.0, "done": true }));
    Ok(())
}

/// Streams a chat completion, emitting `chat:token` per token and `chat:done` at the end.
/// Returns the full accumulated response text.
pub async fn chat_stream(
    client: &reqwest::Client,
    model: &str,
    messages: Vec<ChatMessage>,
    window: &tauri::Window,
    sid: &str,
) -> anyhow::Result<String> {
    let resp = client
        .post(format!("{BASE_URL}/api/chat"))
        .json(&serde_json::json!({ "model": model, "messages": messages, "stream": true }))
        .send()
        .await?;

    if !resp.status().is_success() {
        anyhow::bail!("Ollama chat request failed: {}", resp.status());
    }

    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    let mut full = String::new();
    while let Some(chunk) = stream.next().await {
        buf.push_str(&String::from_utf8_lossy(&chunk?));
        while let Some(pos) = buf.find('\n') {
            let line = buf[..pos].to_string();
            buf.drain(..=pos);
            if line.trim().is_empty() {
                continue;
            }
            let chunk: ChatChunk = serde_json::from_str(&line)?;
            if let Some(m) = chunk.message {
                if !m.content.is_empty() {
                    full.push_str(&m.content);
                    let _ = window.emit("chat:token", serde_json::json!({ "sid": sid, "token": m.content }));
                }
            }
            if chunk.done {
                let _ = window.emit("chat:done", serde_json::json!({ "sid": sid }));
            }
        }
    }
    Ok(full)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Probe {
        #[serde(default)]
        value: String,
    }

    #[test]
    fn extract_json_object_ignores_a_hallucinated_second_block() {
        let text = r#"```json
{"value": "first"}
```
Here's a trickier example: {"value": "second"}"#;
        let parsed: Probe = extract_json_object(text).unwrap();
        assert_eq!(parsed.value, "first");
    }

    #[test]
    fn extract_json_object_ignores_braces_inside_string_values() {
        let text = r#"{"value": "click { here }"}"#;
        let parsed: Probe = extract_json_object(text).unwrap();
        assert_eq!(parsed.value, "click { here }");
    }

    #[test]
    fn extract_json_object_returns_none_for_non_json_text() {
        assert!(extract_json_object::<Probe>("I cannot help with that.").is_none());
    }

    #[test]
    fn extract_json_object_defaults_missing_fields_rather_than_rejecting_the_shape() {
        // A structurally different but still-deserializable object (missing fields default via
        // `#[serde(default)]`) is accepted — this is a JSON *extraction* boundary, not a
        // strict-shape validator; validation is each caller's own job (e.g. `validate_plan`).
        let parsed: Probe = extract_json_object(r#"{"unrelated": true}"#).unwrap();
        assert_eq!(parsed.value, "");
    }
}
