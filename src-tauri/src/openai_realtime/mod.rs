//! OpenAI Realtime API client (GA interface) for the Live Share 2.0 voice session.
//!
//! Layering, mirroring the `vision::` provider split:
//!
//! - [`events`]: the typed client/server event vocabulary Luna actually uses — nothing more.
//!   Unknown server events parse to [`events::ServerEvent::Unknown`] instead of erroring, so
//!   OpenAI adding event types can never break an in-flight session.
//! - [`transport`]: the [`transport::RealtimeConnector`] seam — a real tokio-tungstenite
//!   websocket connector for production and a channel-backed fake for deterministic tests
//!   (the same injectable-transport pattern as `vision::openai_provider`'s transport).
//! - [`session`]: [`session::RealtimeSession`] — one connected session: typed send/receive,
//!   clean shutdown. Conversation *semantics* (turns, barge-in, tools) live in the Live Share
//!   voice controller, not here.
//! - [`speech`]: the one-shot `POST /v1/audio/speech` helper for the Settings voice preview.
//! - `diag` (crate-private): the shared `[LIVE_V2_DIAG]` sequence counter and clock that
//!   `events`/`session` (protocol-level event-type logging) and `transport` (transport-level
//!   close/error logging) both stamp their lines with, so the two layers correlate on one
//!   timeline.
//!
//! Privacy: this module never logs event payloads — they carry user speech and screen content.
//! The API key exists only inside the connect request; it is never stored on any struct here.

pub(crate) mod diag;
pub mod events;
pub mod session;
pub mod speech;
pub mod transport;

/// The GA realtime model Luna pins for Live Share (verified current, 2026-07).
pub const REALTIME_MODEL: &str = "gpt-realtime-2";

/// Realtime websocket endpoint; the model is passed as a query parameter.
pub const REALTIME_URL: &str = "wss://api.openai.com/v1/realtime";

/// Voices the Realtime API currently supports (verified against the live docs, 2026-07). The
/// single source of truth for the Settings voice selector — the frontend list is fetched from
/// here, never duplicated.
pub const SUPPORTED_VOICES: [&str; 10] = ["alloy", "ash", "ballad", "coral", "echo", "sage", "shimmer", "verse", "marin", "cedar"];

/// Default assistant voice ("marin" is one of the two voices OpenAI recommends for quality).
pub const DEFAULT_VOICE: &str = "marin";

pub fn is_supported_voice(voice: &str) -> bool {
    SUPPORTED_VOICES.contains(&voice)
}

#[derive(Debug, thiserror::Error)]
pub enum RealtimeError {
    #[error("no OpenAI API key is configured")]
    MissingApiKey,
    #[error("couldn't connect to OpenAI: {0}")]
    Connect(String),
    #[error("the OpenAI session closed unexpectedly")]
    ConnectionClosed,
    #[error("couldn't send to OpenAI: {0}")]
    Send(String),
    #[error("OpenAI protocol error: {0}")]
    Protocol(String),
}

impl RealtimeError {
    /// The fixed, privacy-safe `error_class=` label for `[LIVE_V2_DIAG]
    /// event=session_failure_source` diagnostics (Phase 9H.1.2) — the outer variant name only,
    /// never the contained `String` (which may echo connect-request detail).
    pub fn diag_class(&self) -> &'static str {
        match self {
            RealtimeError::MissingApiKey => "missing_api_key",
            RealtimeError::Connect(_) => "connect",
            RealtimeError::ConnectionClosed => "connection_closed",
            RealtimeError::Send(_) => "send",
            RealtimeError::Protocol(_) => "protocol",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_voice_is_supported() {
        assert!(is_supported_voice(DEFAULT_VOICE));
    }

    #[test]
    fn unknown_voice_is_rejected() {
        assert!(!is_supported_voice("hal9000"));
        assert!(!is_supported_voice(""));
    }

    // ---- Phase 9H.1.2: connect-failure diagnostic classification ----

    #[test]
    fn diag_class_uses_only_the_outer_variant() {
        // Every arm ignores its contained `String` entirely — proven by constructing each variant
        // with an arbitrary message and asserting the class never varies with it.
        assert_eq!(RealtimeError::MissingApiKey.diag_class(), "missing_api_key");
        assert_eq!(RealtimeError::Connect("detail a".into()).diag_class(), "connect");
        assert_eq!(RealtimeError::Connect("wildly different detail b".into()).diag_class(), "connect");
        assert_eq!(RealtimeError::ConnectionClosed.diag_class(), "connection_closed");
        assert_eq!(RealtimeError::Send("detail".into()).diag_class(), "send");
        assert_eq!(RealtimeError::Protocol("detail".into()).diag_class(), "protocol");
    }
}
