use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

/// Gmail's API typically omits base64url padding; tolerate it being present anyway rather
/// than failing to decode a body that has it.
fn decode_body_data(data: &str) -> String {
    let trimmed = data.trim_end_matches('=');
    URL_SAFE_NO_PAD.decode(trimmed).ok().and_then(|b| String::from_utf8(b).ok()).unwrap_or_default()
}

fn strip_html_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

/// Recursively walks a Gmail API message `payload`, preferring the first `text/plain` part
/// found; falls back to a tag-stripped `text/html` part if no plain-text part exists.
/// Attachment parts (no text body) are naturally skipped since only `text/plain`/`text/html`
/// mime types are ever read out of `body.data`.
pub fn extract_plain_text(payload: &serde_json::Value) -> Option<String> {
    fn walk(node: &serde_json::Value, plain: &mut Option<String>, html: &mut Option<String>) {
        let mime_type = node.get("mimeType").and_then(|m| m.as_str()).unwrap_or("");
        if let Some(data) = node.get("body").and_then(|b| b.get("data")).and_then(|d| d.as_str()) {
            if mime_type == "text/plain" && plain.is_none() {
                *plain = Some(decode_body_data(data));
            } else if mime_type == "text/html" && html.is_none() {
                *html = Some(decode_body_data(data));
            }
        }
        if let Some(parts) = node.get("parts").and_then(|p| p.as_array()) {
            for part in parts {
                walk(part, plain, html);
            }
        }
    }

    let mut plain = None;
    let mut html = None;
    walk(payload, &mut plain, &mut html);
    plain.or_else(|| html.map(|h| strip_html_tags(&h)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn encode(s: &str) -> String {
        URL_SAFE_NO_PAD.encode(s.as_bytes())
    }

    #[test]
    fn flat_plain_text_body() {
        let payload = json!({ "mimeType": "text/plain", "body": { "data": encode("hello world") } });
        assert_eq!(extract_plain_text(&payload), Some("hello world".to_string()));
    }

    #[test]
    fn multipart_alternative_prefers_plain_over_html() {
        let payload = json!({
            "mimeType": "multipart/alternative",
            "parts": [
                { "mimeType": "text/html", "body": { "data": encode("<b>hi</b>") } },
                { "mimeType": "text/plain", "body": { "data": encode("hi") } },
            ]
        });
        assert_eq!(extract_plain_text(&payload), Some("hi".to_string()));
    }

    #[test]
    fn multipart_mixed_skips_attachment_part() {
        let payload = json!({
            "mimeType": "multipart/mixed",
            "parts": [
                { "mimeType": "text/plain", "body": { "data": encode("the actual message") } },
                { "mimeType": "application/pdf", "filename": "invoice.pdf", "body": { "attachmentId": "abc123" } },
            ]
        });
        assert_eq!(extract_plain_text(&payload), Some("the actual message".to_string()));
    }

    #[test]
    fn nested_multipart_related_is_walked_recursively() {
        let payload = json!({
            "mimeType": "multipart/mixed",
            "parts": [{
                "mimeType": "multipart/related",
                "parts": [{
                    "mimeType": "multipart/alternative",
                    "parts": [{ "mimeType": "text/plain", "body": { "data": encode("deeply nested") } }]
                }]
            }]
        });
        assert_eq!(extract_plain_text(&payload), Some("deeply nested".to_string()));
    }

    #[test]
    fn base64url_with_missing_padding_decodes() {
        // "hi" -> "aGk" (no padding, len % 4 != 0) — exercises the no-pad path directly.
        let payload = json!({ "mimeType": "text/plain", "body": { "data": "aGk" } });
        assert_eq!(extract_plain_text(&payload), Some("hi".to_string()));
    }

    #[test]
    fn html_only_message_falls_back_to_stripped_text() {
        let payload = json!({ "mimeType": "text/html", "body": { "data": encode("<p>Hello <b>there</b></p>") } });
        assert_eq!(extract_plain_text(&payload), Some("Hello there".to_string()));
    }

    #[test]
    fn empty_payload_returns_none() {
        let payload = json!({});
        assert_eq!(extract_plain_text(&payload), None);
    }
}
