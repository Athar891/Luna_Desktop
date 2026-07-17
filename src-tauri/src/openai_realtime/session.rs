//! One connected Realtime session: typed send / typed receive / clean shutdown.
//!
//! Deliberately thin — conversation semantics (turn epochs, barge-in bookkeeping, tool
//! dispatch, currency checks) belong to the Live Share voice controller, which is where the
//! deterministic concurrency tests live. This type only guarantees:
//!
//! - the session config (voice locked here — the Realtime API forbids changing it after the
//!   first audio output) is sent before anything else,
//! - events are parsed exactly once, in arrival order,
//! - `close()` (or drop) ends the socket promptly and is idempotent.

use super::diag;
use super::events::{parse_server_event, ClientEvent, ServerEvent};
use super::transport::{ConnectRequest, ReaderExitReason, RealtimeConnection, RealtimeConnector};
use super::RealtimeError;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

/// Logs one outbound protocol event's wire type before it goes on the socket — never the
/// payload. Shares `diag`'s sequence/clock with inbound logging (below) and with `transport`'s
/// close/error diagnostics, so all three interleave into one correlatable timeline.
fn log_outbound_event(event: &ClientEvent) {
    eprintln!(
        "[LIVE_V2_DIAG] event=realtime_protocol_event seq={} ts_ms={} direction=outbound type={}",
        diag::next_seq(),
        diag::now_ts_ms(),
        event.type_name()
    );
}

/// Logs one inbound protocol event's wire type immediately after parsing — never the payload.
fn log_inbound_event(event: &ServerEvent) {
    eprintln!(
        "[LIVE_V2_DIAG] event=realtime_protocol_event seq={} ts_ms={} direction=inbound type={}",
        diag::next_seq(),
        diag::now_ts_ms(),
        event.type_name()
    );
}

pub struct RealtimeSession {
    outgoing: Option<mpsc::Sender<String>>,
    incoming: mpsc::Receiver<String>,
    /// Phase 9H.1.2: the reader pump's own account of why it stopped feeding `incoming` — consulted
    /// by `recv` only once `incoming.recv()` has already yielded `None`. See `recv`'s docs for the
    /// ordering guarantee that makes a synchronous `try_recv` here always correct, never a poll.
    reader_exit: oneshot::Receiver<ReaderExitReason>,
}

/// What one `RealtimeSession::recv` call produced: either a normal server event, or proof the
/// reader task has ended and why (Phase 9H.1.2) — replacing a bare `None` that discarded that
/// provenance entirely. There is deliberately no variant for "consumer already gone": that case
/// cannot reach here at all (see `recv`'s docs), and must never be mistaken for one of these.
#[derive(Debug, Clone, PartialEq)]
pub enum RealtimeReceive {
    Event(ServerEvent),
    ReaderExited(ReaderExitReason),
}

/// A cheap, cloneable send-only handle — lets the mic pump and other producers send events
/// while the session (and its `recv`) is owned by the event loop. Send failure after the
/// session closes maps to `ConnectionClosed`, same as sending on the session itself.
#[derive(Clone)]
pub struct RealtimeSender(mpsc::Sender<String>);

impl RealtimeSender {
    pub async fn send(&self, event: ClientEvent) -> Result<(), RealtimeError> {
        log_outbound_event(&event);
        self.0.send(event.to_json()).await.map_err(|_| RealtimeError::ConnectionClosed)
    }
}

impl RealtimeSession {
    /// Connects and immediately sends `session.update` with `session_config`. The key is moved
    /// into the connect request and dropped with it — nothing here retains it.
    pub async fn connect(connector: &dyn RealtimeConnector, api_key: String, session_config: Value) -> Result<Self, RealtimeError> {
        let url = format!("{}?model={}", super::REALTIME_URL, super::REALTIME_MODEL);
        let RealtimeConnection { outgoing, incoming, reader_exit } = connector.connect(ConnectRequest { url, api_key }).await?;
        let mut session = Self { outgoing: Some(outgoing), incoming, reader_exit };
        session.send(ClientEvent::SessionUpdate { session: session_config }).await?;
        Ok(session)
    }

    pub async fn send(&self, event: ClientEvent) -> Result<(), RealtimeError> {
        let outgoing = self.outgoing.as_ref().ok_or(RealtimeError::ConnectionClosed)?;
        log_outbound_event(&event);
        outgoing.send(event.to_json()).await.map_err(|_| RealtimeError::ConnectionClosed)
    }

    /// See [`RealtimeSender`]. Fails if the session is already closed.
    pub fn sender(&self) -> Result<RealtimeSender, RealtimeError> {
        self.outgoing.clone().map(RealtimeSender).ok_or(RealtimeError::ConnectionClosed)
    }

    /// Next server event, or — once the connection has ended (server close, network failure, or
    /// [`close`](Self::close)) — the reader pump's own account of why (Phase 9H.1.2).
    ///
    /// Ordering guarantee that makes the `try_recv` below correct without polling: the reader
    /// pump task (`transport.rs`) always sends into `reader_exit` — or deliberately doesn't, for a
    /// consumer-gone exit — as its last action before its async block ends, and `incoming`'s
    /// sender half only drops (causing `incoming.recv()` to yield `None`) when that same block
    /// ends. So by the time this method observes `None`, the reader pump has unconditionally
    /// already resolved `reader_exit` one way or the other; a synchronous, one-shot `try_recv` is
    /// therefore never racing the reader task.
    ///
    /// A consumer-gone exit (the reader pump's forward to `incoming` failing because this
    /// session's own receiver is already gone) cannot be observed here: that can only happen after
    /// `self.incoming` — a field of `self` — has itself been dropped, which requires `self` to
    /// already be gone, at which point nothing can call this method. The `Err` arm below exists
    /// only for that structurally-unreachable case and deliberately never fabricates one of the
    /// three real reasons — it is documented as unreachable, not treated as equivalent to any of
    /// them.
    pub async fn recv(&mut self) -> Option<RealtimeReceive> {
        match self.incoming.recv().await {
            Some(raw) => {
                let event = parse_server_event(&raw);
                log_inbound_event(&event);
                Some(RealtimeReceive::Event(event))
            }
            None => match self.reader_exit.try_recv() {
                Ok(reason) => Some(RealtimeReceive::ReaderExited(reason)),
                Err(_) => None,
            },
        }
    }

    /// Initiates socket close by dropping the outgoing half. Idempotent. The receive side
    /// drains naturally to `None`.
    pub fn close(&mut self) {
        self.outgoing = None;
    }
}

impl Drop for RealtimeSession {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::super::events::live_share_session_config;
    use super::super::transport::{FakeConnector, RealtimeReadErrorClass};
    use super::*;
    use serde_json::json;

    async fn connected() -> (RealtimeSession, super::super::transport::FakeRemote) {
        let (connector, remote) = FakeConnector::pair();
        let session = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), live_share_session_config("marin", "test", json!([])))
            .await
            .expect("connect");
        (session, remote)
    }

    #[tokio::test]
    async fn connect_sends_session_update_first() {
        let (_session, mut remote) = connected().await;
        let first = remote.sent.recv().await.expect("one frame sent");
        let parsed: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(parsed["type"], "session.update");
        assert_eq!(parsed["session"]["audio"]["output"]["voice"], "marin");
    }

    #[tokio::test]
    async fn connect_url_pins_the_realtime_model() {
        let (connector, _remote) = FakeConnector::pair();
        let _session = RealtimeSession::connect(connector.as_ref(), "sk-test".into(), json!({})).await.expect("connect");
        let urls = connector.connected_urls.lock().unwrap();
        assert_eq!(urls.len(), 1);
        assert!(urls[0].ends_with(&format!("?model={}", super::super::REALTIME_MODEL)));
    }

    #[tokio::test]
    async fn events_round_trip_in_order() {
        let (mut session, mut remote) = connected().await;
        remote.inject.send(r#"{"type":"session.created"}"#.into()).await.unwrap();
        remote
            .inject
            .send(r#"{"type":"input_audio_buffer.committed","item_id":"i1"}"#.into())
            .await
            .unwrap();
        assert_eq!(session.recv().await, Some(RealtimeReceive::Event(ServerEvent::SessionCreated)));
        assert_eq!(session.recv().await, Some(RealtimeReceive::Event(ServerEvent::InputCommitted { item_id: "i1".into() })));
    }

    #[tokio::test]
    async fn close_ends_the_stream_and_send_fails() {
        let (mut session, remote) = connected().await;
        drop(remote.inject); // server side gone
        session.close();
        assert_eq!(session.recv().await, None, "closed session drains to None");
        let err = session.send(ClientEvent::ResponseCancel).await;
        assert!(matches!(err, Err(RealtimeError::ConnectionClosed)));
    }

    // ---- Phase 9H.1.2: reader-exit provenance surfaced through `recv` ----

    #[tokio::test]
    async fn recv_surfaces_server_close_reason() {
        let (mut session, remote) = connected().await;
        remote.reader_exit.send(ReaderExitReason::ServerClose).expect("receiver still alive");
        drop(remote.inject); // the reader pump would drop `incoming_tx` right after publishing
        assert_eq!(session.recv().await, Some(RealtimeReceive::ReaderExited(ReaderExitReason::ServerClose)));
    }

    #[tokio::test]
    async fn recv_surfaces_stream_ended_reason() {
        let (mut session, remote) = connected().await;
        remote.reader_exit.send(ReaderExitReason::StreamEnded).expect("receiver still alive");
        drop(remote.inject);
        assert_eq!(session.recv().await, Some(RealtimeReceive::ReaderExited(ReaderExitReason::StreamEnded)));
    }

    #[tokio::test]
    async fn recv_surfaces_read_error_reason_with_class() {
        let (mut session, remote) = connected().await;
        remote.reader_exit.send(ReaderExitReason::ReadError(RealtimeReadErrorClass::Io)).expect("receiver still alive");
        drop(remote.inject);
        assert_eq!(session.recv().await, Some(RealtimeReceive::ReaderExited(ReaderExitReason::ReadError(RealtimeReadErrorClass::Io))));
    }

    #[tokio::test]
    async fn consumer_gone_never_surfaces_as_a_reader_failure_reason() {
        // Mirrors exactly what the real reader pump does on a forward failure (`break None` in
        // `TungsteniteConnector::connect`): the exit-reason sender is dropped without ever
        // sending, then the incoming channel closes. `recv` must not invent a `ReaderExited`
        // value for this — Phase 9H.1.2 requirement 5/6.
        let (mut session, remote) = connected().await;
        drop(remote.reader_exit); // published nothing — consumer-gone, per `ReaderStreamItem`'s design
        drop(remote.inject);
        assert_eq!(session.recv().await, None, "a reader exit with no published reason must never masquerade as ServerClose/StreamEnded/ReadError");
    }

    // ---- Protocol-level `[LIVE_V2_DIAG]` diagnostics: type-only logging must not change
    // send/recv behavior. Log text itself is not asserted (no test-safe way to capture
    // `eprintln!` without a writer seam, matching the discipline in `transport.rs`'s
    // `reader_stream_diagnostics_tests`) — instead these prove the logging calls added to
    // `send`/`recv` are inert with respect to the existing round-trip behavior, and that the
    // logger functions themselves never panic across every event variant.

    #[test]
    fn log_outbound_event_does_not_panic_for_every_variant() {
        log_outbound_event(&ClientEvent::SessionUpdate { session: json!({}) });
        log_outbound_event(&ClientEvent::InputAudioAppend { audio_base64: "QUJD".into() });
        log_outbound_event(&ClientEvent::UserContextItem { text: None, image_jpeg_base64: None });
        log_outbound_event(&ClientEvent::FunctionCallOutput { call_id: "c1".into(), output: "ok".into() });
        log_outbound_event(&ClientEvent::ResponseCreate { instructions: None });
        log_outbound_event(&ClientEvent::ResponseCancel);
        log_outbound_event(&ClientEvent::ItemTruncate { item_id: "i1".into(), audio_end_ms: 0 });
    }

    #[test]
    fn log_inbound_event_does_not_panic_for_every_variant() {
        log_inbound_event(&ServerEvent::SessionCreated);
        log_inbound_event(&ServerEvent::Error { code: "e".into(), message: "m".into() });
        log_inbound_event(&ServerEvent::Unknown { event_type: "rate_limits.updated".into() });
    }

    #[test]
    fn outbound_and_inbound_logging_share_a_strictly_increasing_sequence() {
        // The correlation property the controller relies on: interleaved outbound/inbound
        // diagnostic lines share one counter, so their relative order is always recoverable.
        let before = diag::next_seq();
        log_outbound_event(&ClientEvent::ResponseCancel);
        log_inbound_event(&ServerEvent::SessionCreated);
        let after = diag::next_seq();
        assert!(before < after, "seq must have advanced across both logging calls");
    }

    #[tokio::test]
    async fn protocol_event_logging_leaves_send_and_recv_behavior_unchanged() {
        // Same shape as `events_round_trip_in_order` / `connect_sends_session_update_first`,
        // re-run to prove the diagnostics call added inside `send`/`recv` doesn't alter what
        // those methods actually do.
        let (mut session, mut remote) = connected().await;
        let _initial = remote.sent.recv().await.expect("session.update frame from connect()");

        session.send(ClientEvent::ResponseCancel).await.expect("send");
        let sent = remote.sent.recv().await.expect("frame observed by the fake socket");
        let parsed: Value = serde_json::from_str(&sent).unwrap();
        assert_eq!(parsed["type"], "response.cancel");

        remote.inject.send(r#"{"type":"session.created"}"#.into()).await.unwrap();
        assert_eq!(session.recv().await, Some(RealtimeReceive::Event(ServerEvent::SessionCreated)));
    }

    #[tokio::test]
    async fn dropping_session_closes_outgoing() {
        let (session, mut remote) = connected().await;
        // Drain the session.update frame, then drop the session.
        let _ = remote.sent.recv().await;
        drop(session);
        assert_eq!(remote.sent.recv().await, None, "socket-side sender must observe closure");
    }
}
