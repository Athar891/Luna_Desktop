use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

/// Builds a raw RFC822 reply message, base64url-encoded (no padding — matches the encoding
/// Gmail's own API uses for the `message.raw` field), with proper `In-Reply-To`/chained
/// `References` threading headers so the draft lands in the same conversation as the original
/// email instead of Gmail treating it as unrelated.
pub fn build_reply_mime(to: &str, subject: &str, body: &str, message_id_header: &str, prior_references: Option<&str>) -> String {
    let references = match prior_references {
        Some(refs) if !refs.trim().is_empty() => format!("{} {}", refs.trim(), message_id_header),
        _ => message_id_header.to_string(),
    };
    let raw = format!(
        "To: {to}\r\nSubject: {subject}\r\nIn-Reply-To: {message_id_header}\r\nReferences: {references}\r\nContent-Type: text/plain; charset=UTF-8\r\n\r\n{body}"
    );
    URL_SAFE_NO_PAD.encode(raw.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(s: &str) -> String {
        String::from_utf8(URL_SAFE_NO_PAD.decode(s).unwrap()).unwrap()
    }

    #[test]
    fn headers_include_in_reply_to_and_references() {
        let raw = build_reply_mime("alice@example.com", "Re: Budget", "Sounds good.", "<msg123@mail.gmail.com>", None);
        let decoded = decode(&raw);
        assert!(decoded.contains("In-Reply-To: <msg123@mail.gmail.com>"));
        assert!(decoded.contains("References: <msg123@mail.gmail.com>"));
        assert!(decoded.contains("To: alice@example.com"));
        assert!(decoded.contains("Subject: Re: Budget"));
        assert!(decoded.contains("Sounds good."));
    }

    #[test]
    fn references_chain_appends_to_prior_thread_not_replaces_it() {
        let raw = build_reply_mime("alice@example.com", "Re: Budget", "Body", "<msg2@mail.gmail.com>", Some("<msg1@mail.gmail.com>"));
        let decoded = decode(&raw);
        assert!(decoded.contains("References: <msg1@mail.gmail.com> <msg2@mail.gmail.com>"));
    }

    #[test]
    fn output_is_valid_base64url_with_no_padding_or_unsafe_chars() {
        let raw = build_reply_mime("a@b.com", "s", "body", "<m@x>", None);
        assert!(!raw.contains('+'));
        assert!(!raw.contains('/'));
        assert!(!raw.contains('='));
    }
}
