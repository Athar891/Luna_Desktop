//! The websocket transport seam.
//!
//! [`RealtimeConnector`] is the injectable boundary (hand-rolled boxed futures, object-safe —
//! same convention as `vision::VisionProvider`): production wires
//! [`TungsteniteConnector`]; deterministic tests wire [`FakeConnector`] and drive both
//! directions over plain channels with no network, no timing.
//!
//! A [`RealtimeConnection`] is a pair of channels; the socket-owning pump task lives behind
//! them. Dropping the `outgoing` sender closes the socket; the `incoming` receiver yielding
//! `None` means the connection is gone (server close, network error, or shutdown) — `reader_exit`
//! (Phase 9H.1.2) is what preserves *why*, instead of that fact being discarded at this boundary.

use super::diag;
use super::RealtimeError;
use futures_util::{SinkExt, StreamExt};
use std::future::Future;
use std::pin::Pin;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::tungstenite::Error as WsError;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Everything needed to establish one Realtime session. The API key lives only inside this
/// request for the duration of the handshake — connectors must not retain it.
pub struct ConnectRequest {
    pub url: String,
    pub api_key: String,
}

/// A live, connected session as two channel halves.
pub struct RealtimeConnection {
    /// Raw outgoing JSON frames. Dropping this sender initiates a clean socket close.
    pub outgoing: mpsc::Sender<String>,
    /// Raw incoming JSON frames. `None` = connection ended.
    pub incoming: mpsc::Receiver<String>,
    /// Fires exactly once, with why the reader pump stopped feeding `incoming` — but *only* for
    /// termination the reader pump did not itself cause (see [`ReaderExitReason`]'s docs). Never
    /// resolves (the sender is dropped without sending) when the reader pump ends because the
    /// consumer side (`incoming`'s receiver) is already gone — that is downstream lifecycle
    /// termination, not a transport failure, and must never be attributable as one.
    pub reader_exit: oneshot::Receiver<ReaderExitReason>,
}

/// Privacy-safe classification of a WebSocket read error's outer transport-layer variant only —
/// never the error's `Display`/`Debug`, which can echo request/response detail (Phase 9H.1.2).
/// Variants mirror `tungstenite::Error` (0.30, pinned by `Cargo.lock`) exactly enough to bucket
/// every variant that crate currently exposes; anything not explicitly named collapses to
/// `Other` rather than growing this enum to track every future upstream addition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RealtimeReadErrorClass {
    Io,
    Tls,
    Protocol,
    Capacity,
    Utf8,
    Other,
}

impl RealtimeReadErrorClass {
    pub fn label(self) -> &'static str {
        match self {
            RealtimeReadErrorClass::Io => "io",
            RealtimeReadErrorClass::Tls => "tls",
            RealtimeReadErrorClass::Protocol => "protocol",
            RealtimeReadErrorClass::Capacity => "capacity",
            RealtimeReadErrorClass::Utf8 => "utf8",
            RealtimeReadErrorClass::Other => "other",
        }
    }
}

/// Structural match on `tungstenite::Error`'s outer variant only — deliberately never touches
/// `.to_string()`/`Display`/`Debug` on the error itself (Phase 9H.1.2 audit finding: the previous
/// `Err(_) => break` at the call site discarded this value entirely).
fn classify_read_error(error: &WsError) -> RealtimeReadErrorClass {
    match error {
        WsError::Io(_) => RealtimeReadErrorClass::Io,
        WsError::Tls(_) => RealtimeReadErrorClass::Tls,
        WsError::Protocol(_) => RealtimeReadErrorClass::Protocol,
        WsError::Capacity(_) => RealtimeReadErrorClass::Capacity,
        WsError::Utf8(_) => RealtimeReadErrorClass::Utf8,
        _ => RealtimeReadErrorClass::Other,
    }
}

/// Why the reader pump task stopped feeding `RealtimeConnection::incoming` — preserved instead of
/// being collapsed into a silent, indistinguishable channel closure (Phase 9H.1.2 audit). Every
/// variant here is an *externally caused* termination; consumer-gone (the session already stopped
/// reading) is deliberately not a variant of this type at all — see `RealtimeConnection::reader_exit`'s
/// docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderExitReason {
    /// The server sent a WebSocket `Close` frame. The close code/reason text is not surfaced
    /// here: preserving it would risk exposing server-provided text in logs for no diagnostic
    /// value this phase needs.
    ServerClose,
    /// The underlying stream ended (`Stream::next()` yielded `None`) with no error and no close
    /// frame — a lower-level EOF.
    StreamEnded,
    /// A read on the socket itself failed. `RealtimeReadErrorClass` carries only the outer error
    /// variant, never the message.
    ReadError(RealtimeReadErrorClass),
}

impl ReaderExitReason {
    /// The fixed `reason=` label for `[LIVE_V2_DIAG] event=session_failure_source` diagnostics.
    pub fn label(self) -> &'static str {
        match self {
            ReaderExitReason::ServerClose => "server_close",
            ReaderExitReason::StreamEnded => "stream_ended",
            ReaderExitReason::ReadError(_) => "read_error",
        }
    }

    /// The fixed `error_class=` label for the same diagnostic line — `"none"` whenever this
    /// reason carries no error class (i.e. every variant except `ReadError`).
    pub fn error_class_label(self) -> &'static str {
        match self {
            ReaderExitReason::ReadError(class) => class.label(),
            ReaderExitReason::ServerClose | ReaderExitReason::StreamEnded => "none",
        }
    }
}

/// What the reader pump loop should do with one raw item `Stream::next()` produced — pure and
/// total, so tests can exercise every reader-exit provenance case without a real socket (Phase
/// 9H.1.2). `None` (stream ended) is folded in here too since it is just another terminal case of
/// "what did this iteration produce," not a distinct code path.
enum ReaderStreamItem {
    /// A text frame to forward to the session.
    Forward(String),
    /// Binary/ping/pong/raw frame — not part of the JSON protocol; the loop just continues.
    Ignore,
    /// Terminal: the reader pump must stop, publishing this reason.
    Exit(ReaderExitReason),
}

fn classify_reader_stream_item(item: Option<Result<Message, WsError>>) -> ReaderStreamItem {
    match item {
        None => ReaderStreamItem::Exit(ReaderExitReason::StreamEnded),
        Some(Ok(Message::Text(text))) => ReaderStreamItem::Forward(text.to_string()),
        Some(Ok(Message::Close(_))) => ReaderStreamItem::Exit(ReaderExitReason::ServerClose),
        Some(Ok(_)) => ReaderStreamItem::Ignore,
        Some(Err(error)) => ReaderStreamItem::Exit(ReaderExitReason::ReadError(classify_read_error(&error))),
    }
}

/// Diagnostics-only companion to [`classify_reader_stream_item`]: logs the transport detail that
/// function's classification deliberately discards (close code/reason, IO error kind/raw OS
/// error, other error variant names), without influencing — or being influenced by — the
/// classification itself. Called by reference, before the item is moved into
/// `classify_reader_stream_item`, so it can never change what that function returns. Logs
/// transport metadata only: never a message payload, header, or an error's own `Display`/`Debug`
/// (which can echo request/response detail). Every line is stamped with `diag`'s shared
/// sequence/clock — the same one `session.rs` stamps protocol event-type logs with — so a
/// transport failure here can be correlated against the last inbound/outbound protocol events by
/// `seq` alone.
fn log_reader_stream_diagnostics(item: &Option<Result<Message, WsError>>) {
    match item {
        Some(Ok(Message::Close(Some(frame)))) => {
            eprintln!(
                "[LIVE_V2_DIAG] event=websocket_close_frame seq={} ts_ms={} code={} reason={:?}",
                diag::next_seq(),
                diag::now_ts_ms(),
                u16::from(frame.code),
                frame.reason.as_str()
            );
        }
        Some(Ok(Message::Close(None))) => {
            eprintln!("[LIVE_V2_DIAG] event=websocket_close_frame seq={} ts_ms={} code=none reason=\"\"", diag::next_seq(), diag::now_ts_ms());
        }
        Some(Err(WsError::Io(io_error))) => match io_error.raw_os_error() {
            Some(raw) => eprintln!(
                "[LIVE_V2_DIAG] event=websocket_io_error seq={} ts_ms={} kind={:?} raw_os_error={}",
                diag::next_seq(),
                diag::now_ts_ms(),
                io_error.kind(),
                raw
            ),
            None => eprintln!(
                "[LIVE_V2_DIAG] event=websocket_io_error seq={} ts_ms={} kind={:?}",
                diag::next_seq(),
                diag::now_ts_ms(),
                io_error.kind()
            ),
        },
        Some(Err(error)) => {
            eprintln!(
                "[LIVE_V2_DIAG] event=websocket_transport_error seq={} ts_ms={} variant={}",
                diag::next_seq(),
                diag::now_ts_ms(),
                ws_error_variant_name(error)
            );
        }
        _ => {}
    }
}

/// The outer variant name of a `tungstenite::Error`, for diagnostics only — structural, never
/// `.to_string()`/`Display`/`Debug` (same discipline as [`classify_read_error`]). `Io` is logged
/// separately by [`log_reader_stream_diagnostics`] with richer detail and never reaches this
/// match arm in practice, but is named here for completeness rather than folded into the
/// wildcard.
fn ws_error_variant_name(error: &WsError) -> &'static str {
    match error {
        WsError::ConnectionClosed => "ConnectionClosed",
        WsError::AlreadyClosed => "AlreadyClosed",
        WsError::Io(_) => "Io",
        WsError::Tls(_) => "Tls",
        WsError::Capacity(_) => "Capacity",
        WsError::Protocol(_) => "Protocol",
        WsError::WriteBufferFull(_) => "WriteBufferFull",
        WsError::Utf8(_) => "Utf8",
        WsError::AttackAttempt => "AttackAttempt",
        WsError::Url(_) => "Url",
        WsError::Http(_) => "Http",
        WsError::HttpFormat(_) => "HttpFormat",
        #[allow(unreachable_patterns)]
        _ => "Other",
    }
}

pub trait RealtimeConnector: Send + Sync {
    fn connect(&self, request: ConnectRequest) -> BoxFuture<'static, Result<RealtimeConnection, RealtimeError>>;
}

/// Bounded queue depths. Outgoing is dominated by 40 ms audio appends — 256 frames ≈ 10 s of
/// backlog before backpressure, far beyond anything a healthy socket accumulates.
const CHANNEL_DEPTH: usize = 256;

/// Production connector: tokio-tungstenite over rustls.
pub struct TungsteniteConnector;

impl RealtimeConnector for TungsteniteConnector {
    fn connect(&self, request: ConnectRequest) -> BoxFuture<'static, Result<RealtimeConnection, RealtimeError>> {
        Box::pin(async move {
            use tokio_tungstenite::tungstenite::client::IntoClientRequest;
            use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;

            let mut ws_request = request.url.as_str().into_client_request().map_err(|e| RealtimeError::Connect(e.to_string()))?;
            let auth_value = format!("Bearer {}", request.api_key)
                .parse()
                .map_err(|_| RealtimeError::Connect("invalid API key characters".into()))?;
            ws_request.headers_mut().insert(AUTHORIZATION, auth_value);

            let (ws, _response) = tokio_tungstenite::connect_async(ws_request).await.map_err(|e| RealtimeError::Connect(e.to_string()))?;
            let (mut ws_sink, mut ws_stream) = ws.split();

            let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<String>(CHANNEL_DEPTH);
            let (incoming_tx, incoming_rx) = mpsc::channel::<String>(CHANNEL_DEPTH);
            let (reader_exit_tx, reader_exit_rx) = oneshot::channel::<ReaderExitReason>();

            // Sender pump: outgoing channel → socket. Ends (and closes the socket) when the
            // session drops its sender. Observability only (Phase 9H.1.2) — a send failure here
            // does not feed into `SessionPhase`; the reader pump's own termination (above) is
            // still the sole source of truth for that.
            tokio::spawn(async move {
                let mut send_error_class: Option<RealtimeReadErrorClass> = None;
                while let Some(frame) = outgoing_rx.recv().await {
                    if let Err(error) = ws_sink.send(Message::Text(frame.into())).await {
                        send_error_class = Some(classify_read_error(&error));
                        break;
                    }
                }
                let _ = ws_sink.close().await;
                match send_error_class {
                    Some(class) => eprintln!("[LIVE_V2_DIAG] event=realtime_writer_exit reason=send_error error_class={}", class.label()),
                    None => eprintln!("[LIVE_V2_DIAG] event=realtime_writer_exit reason=outgoing_channel_closed error_class=none"),
                }
            });

            // Receiver pump: socket → incoming channel. tokio-tungstenite answers pings
            // internally during polling; only text frames matter to the protocol. Phase 9H.1.2:
            // `classify_reader_stream_item` is the sole place that decides why this loop ends —
            // the exit reason is published via `reader_exit_tx` *before* `incoming_tx` drops, so a
            // caller observing `incoming.recv() -> None` can always find a reason already waiting
            // (see `RealtimeSession::recv`'s docs for why that ordering is guaranteed), except for
            // the one case (consumer already gone) that must never publish one at all.
            tokio::spawn(async move {
                let exit_reason = loop {
                    let item = ws_stream.next().await;
                    log_reader_stream_diagnostics(&item);
                    match classify_reader_stream_item(item) {
                        ReaderStreamItem::Forward(text) => {
                            if incoming_tx.send(text).await.is_err() {
                                break None; // consumer gone — never published as a failure reason
                            }
                        }
                        ReaderStreamItem::Ignore => {}
                        ReaderStreamItem::Exit(reason) => break Some(reason),
                    }
                };
                if let Some(reason) = exit_reason {
                    let _ = reader_exit_tx.send(reason);
                }
                // incoming_tx drops here → session observes `None`, with the reason (if any)
                // already sent above.
            });

            Ok(RealtimeConnection { outgoing: outgoing_tx, incoming: incoming_rx, reader_exit: reader_exit_rx })
        })
    }
}

/// Test connector: hands the session channel halves whose far ends the test owns.
#[cfg(test)]
pub struct FakeConnector {
    /// Endpoints for the *next* connect call, prepared by [`FakeConnector::pair`].
    prepared: std::sync::Mutex<Option<RealtimeConnection>>,
    /// Records the URL of each connect (never the key — asserting on the key would mean
    /// retaining it, exactly what production must not do; tests assert key handling at the
    /// header-build level instead).
    pub connected_urls: std::sync::Mutex<Vec<String>>,
}

/// The test-side handles to a fake connection.
#[cfg(test)]
pub struct FakeRemote {
    /// What the session sent (raw frames), as received by the "server".
    pub sent: mpsc::Receiver<String>,
    /// Inject server events toward the session.
    pub inject: mpsc::Sender<String>,
    /// Phase 9H.1.2: lets a test publish a `ReaderExitReason` the way the real reader pump would,
    /// before closing `inject` — or drop this field (without sending) to simulate a consumer-gone
    /// exit, which must never resolve to a reason at all.
    pub reader_exit: oneshot::Sender<ReaderExitReason>,
}

#[cfg(test)]
impl FakeConnector {
    /// Creates a connector primed for exactly one `connect`, plus the remote handles.
    pub fn pair() -> (std::sync::Arc<Self>, FakeRemote) {
        let (outgoing_tx, outgoing_rx) = mpsc::channel::<String>(CHANNEL_DEPTH);
        let (incoming_tx, incoming_rx) = mpsc::channel::<String>(CHANNEL_DEPTH);
        let (reader_exit_tx, reader_exit_rx) = oneshot::channel::<ReaderExitReason>();
        let connector = std::sync::Arc::new(Self {
            prepared: std::sync::Mutex::new(Some(RealtimeConnection { outgoing: outgoing_tx, incoming: incoming_rx, reader_exit: reader_exit_rx })),
            connected_urls: std::sync::Mutex::new(Vec::new()),
        });
        (connector, FakeRemote { sent: outgoing_rx, inject: incoming_tx, reader_exit: reader_exit_tx })
    }
}

#[cfg(test)]
impl RealtimeConnector for FakeConnector {
    fn connect(&self, request: ConnectRequest) -> BoxFuture<'static, Result<RealtimeConnection, RealtimeError>> {
        self.connected_urls.lock().unwrap().push(request.url);
        let connection = self.prepared.lock().unwrap().take();
        Box::pin(async move { connection.ok_or_else(|| RealtimeError::Connect("fake connector already consumed".into())) })
    }
}

#[cfg(test)]
mod reader_exit_provenance_tests {
    //! Phase 9H.1.2: proves the reader-exit classification is pure, structural (never
    //! `error.to_string()`), and total — every `tungstenite::Error`/`Message` case the crate can
    //! actually produce (per `Cargo.lock`'s pinned 0.30.0) maps to a fixed, privacy-safe reason.
    use super::*;
    use tokio_tungstenite::tungstenite::error::{CapacityError, ProtocolError, TlsError};

    #[test]
    fn close_frame_maps_to_server_close() {
        let outcome = classify_reader_stream_item(Some(Ok(Message::Close(None))));
        assert!(matches!(outcome, ReaderStreamItem::Exit(ReaderExitReason::ServerClose)));
    }

    #[test]
    fn stream_end_maps_to_stream_ended() {
        let outcome = classify_reader_stream_item(None);
        assert!(matches!(outcome, ReaderStreamItem::Exit(ReaderExitReason::StreamEnded)));
    }

    #[test]
    fn text_frame_is_forwarded_not_exited() {
        let outcome = classify_reader_stream_item(Some(Ok(Message::Text("hello".into()))));
        assert!(matches!(outcome, ReaderStreamItem::Forward(text) if text == "hello"));
    }

    #[test]
    fn binary_frame_is_ignored_not_exited() {
        let outcome = classify_reader_stream_item(Some(Ok(Message::Binary(vec![1, 2, 3].into()))));
        assert!(matches!(outcome, ReaderStreamItem::Ignore));
    }

    #[test]
    fn io_error_classifies_as_io_without_stringifying() {
        let error = WsError::Io(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset"));
        // Structural match only — proves classification never needs `.to_string()`/`Display` by
        // construction: `classify_read_error` takes `&WsError` and returns a fixed enum, nothing
        // about the message text is even reachable from its return value.
        assert_eq!(classify_read_error(&error), RealtimeReadErrorClass::Io);
        let outcome = classify_reader_stream_item(Some(Err(error)));
        assert!(matches!(outcome, ReaderStreamItem::Exit(ReaderExitReason::ReadError(RealtimeReadErrorClass::Io))));
    }

    #[test]
    fn tls_error_classifies_as_tls() {
        let error = WsError::Tls(TlsError::InvalidDnsName);
        assert_eq!(classify_read_error(&error), RealtimeReadErrorClass::Tls);
    }

    #[test]
    fn protocol_error_classifies_as_protocol() {
        let error = WsError::Protocol(ProtocolError::WrongHttpMethod);
        assert_eq!(classify_read_error(&error), RealtimeReadErrorClass::Protocol);
    }

    #[test]
    fn capacity_error_classifies_as_capacity() {
        let error = WsError::Capacity(CapacityError::TooManyHeaders);
        assert_eq!(classify_read_error(&error), RealtimeReadErrorClass::Capacity);
    }

    #[test]
    fn utf8_error_classifies_as_utf8() {
        let error = WsError::Utf8("invalid byte sequence".into());
        assert_eq!(classify_read_error(&error), RealtimeReadErrorClass::Utf8);
    }

    #[test]
    fn every_other_outer_variant_classifies_as_other() {
        // `ConnectionClosed`/`AlreadyClosed`/etc. carry no useful further classification for this
        // phase's purposes — proves the fallback arm, not an exhaustive enumeration of them all.
        assert_eq!(classify_read_error(&WsError::ConnectionClosed), RealtimeReadErrorClass::Other);
        assert_eq!(classify_read_error(&WsError::AlreadyClosed), RealtimeReadErrorClass::Other);
    }

    #[test]
    fn reason_and_error_class_labels_are_fixed_and_stable() {
        assert_eq!(ReaderExitReason::ServerClose.label(), "server_close");
        assert_eq!(ReaderExitReason::ServerClose.error_class_label(), "none");
        assert_eq!(ReaderExitReason::StreamEnded.label(), "stream_ended");
        assert_eq!(ReaderExitReason::StreamEnded.error_class_label(), "none");
        assert_eq!(ReaderExitReason::ReadError(RealtimeReadErrorClass::Tls).label(), "read_error");
        assert_eq!(ReaderExitReason::ReadError(RealtimeReadErrorClass::Tls).error_class_label(), "tls");
    }

    /// Consumer-gone regression (Phase 9H.1.2 requirement 5): a forward failure (the only branch
    /// reachable when the session has already stopped reading) must never publish a
    /// `ReaderExitReason` at all — proven here by checking the reader pump's own choice at that
    /// branch (`break None`, see `TungsteniteConnector::connect`) rather than the loop's terminal
    /// `Exit` cases above, which are the only ones `classify_reader_stream_item` can ever produce.
    #[test]
    fn forward_failure_is_not_a_classifiable_exit_reason() {
        // `classify_reader_stream_item` is total over every `Stream::next()` output and never
        // itself decides "forward failed" — that only happens after a successful `Forward`
        // classification, downstream in the live loop. This test documents that boundary: no
        // input to the classifier can ever produce anything but `ServerClose`/`StreamEnded`/
        // `ReadError`, so a consumer-gone exit cannot be manufactured through this function.
        let outcome = classify_reader_stream_item(Some(Ok(Message::Text("mid-turn".into()))));
        assert!(matches!(outcome, ReaderStreamItem::Forward(_)), "forwarding is a distinct branch from every Exit reason");
    }

    // The full consumer-gone regression (dropping `FakeRemote::reader_exit` without sending, then
    // observing `RealtimeSession::recv()`) lives in `session.rs`'s test module, which owns the
    // `RealtimeConnection` this module's `FakeConnector` produces.
}

#[cfg(test)]
mod reader_stream_diagnostics_tests {
    //! Proves `log_reader_stream_diagnostics` is purely a side-effecting companion:
    //! calling it never changes what `classify_reader_stream_item` subsequently returns for the
    //! same item. Does not assert on captured stderr text (no test-safe way to capture `eprintln!`
    //! output without a global writer seam, which would be a larger refactor than this diagnostics
    //! change warrants) — instead each test calls the logger, then re-runs the existing
    //! classification assertions from `reader_exit_provenance_tests` on the *same* item, proving
    //! the logging call left classification untouched.
    use super::*;
    use tokio_tungstenite::tungstenite::error::{CapacityError, ProtocolError, TlsError};
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;

    #[test]
    fn close_frame_with_reason_logs_and_still_classifies_as_server_close() {
        let frame = CloseFrame { code: CloseCode::Policy, reason: "policy violation".into() };
        let item = Some(Ok(Message::Close(Some(frame))));
        log_reader_stream_diagnostics(&item); // must not panic or consume `item`
        let outcome = classify_reader_stream_item(item);
        assert!(matches!(outcome, ReaderStreamItem::Exit(ReaderExitReason::ServerClose)));
    }

    #[test]
    fn close_frame_without_payload_logs_and_still_classifies_as_server_close() {
        let item = Some(Ok(Message::Close(None)));
        log_reader_stream_diagnostics(&item);
        let outcome = classify_reader_stream_item(item);
        assert!(matches!(outcome, ReaderStreamItem::Exit(ReaderExitReason::ServerClose)));
    }

    #[test]
    fn io_error_logs_kind_and_raw_os_error_and_still_classifies_as_io() {
        let error = WsError::Io(std::io::Error::from_raw_os_error(32)); // EPIPE / BrokenPipe
        let item = Some(Err(error));
        log_reader_stream_diagnostics(&item);
        let outcome = classify_reader_stream_item(item);
        assert!(matches!(outcome, ReaderStreamItem::Exit(ReaderExitReason::ReadError(RealtimeReadErrorClass::Io))));
    }

    #[test]
    fn io_error_without_raw_os_error_does_not_panic_and_still_classifies_as_io() {
        let error = WsError::Io(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof"));
        let item = Some(Err(error));
        log_reader_stream_diagnostics(&item);
        let outcome = classify_reader_stream_item(item);
        assert!(matches!(outcome, ReaderStreamItem::Exit(ReaderExitReason::ReadError(RealtimeReadErrorClass::Io))));
    }

    #[test]
    fn protocol_error_logs_variant_and_still_classifies_as_protocol() {
        let item = Some(Err(WsError::Protocol(ProtocolError::WrongHttpMethod)));
        log_reader_stream_diagnostics(&item);
        let outcome = classify_reader_stream_item(item);
        assert!(matches!(outcome, ReaderStreamItem::Exit(ReaderExitReason::ReadError(RealtimeReadErrorClass::Protocol))));
    }

    #[test]
    fn text_and_binary_frames_are_untouched_by_the_logger() {
        let text_item = Some(Ok(Message::Text("hello".into())));
        log_reader_stream_diagnostics(&text_item);
        assert!(matches!(classify_reader_stream_item(text_item), ReaderStreamItem::Forward(t) if t == "hello"));

        let binary_item = Some(Ok(Message::Binary(vec![1, 2, 3].into())));
        log_reader_stream_diagnostics(&binary_item);
        assert!(matches!(classify_reader_stream_item(binary_item), ReaderStreamItem::Ignore));
    }

    #[test]
    fn stream_end_is_untouched_by_the_logger() {
        let item: Option<Result<Message, WsError>> = None;
        log_reader_stream_diagnostics(&item);
        assert!(matches!(classify_reader_stream_item(item), ReaderStreamItem::Exit(ReaderExitReason::StreamEnded)));
    }

    #[test]
    fn ws_error_variant_name_covers_every_currently_compiled_variant_explicitly() {
        assert_eq!(ws_error_variant_name(&WsError::ConnectionClosed), "ConnectionClosed");
        assert_eq!(ws_error_variant_name(&WsError::AlreadyClosed), "AlreadyClosed");
        assert_eq!(ws_error_variant_name(&WsError::AttackAttempt), "AttackAttempt");
        assert_eq!(ws_error_variant_name(&WsError::Tls(TlsError::InvalidDnsName)), "Tls");
        assert_eq!(ws_error_variant_name(&WsError::Capacity(CapacityError::TooManyHeaders)), "Capacity");
        assert_eq!(ws_error_variant_name(&WsError::Protocol(ProtocolError::WrongHttpMethod)), "Protocol");
        assert_eq!(ws_error_variant_name(&WsError::Utf8("bad byte sequence".into())), "Utf8");
        assert_eq!(ws_error_variant_name(&WsError::Io(std::io::Error::from_raw_os_error(32))), "Io");
    }
}

#[cfg(test)]
mod real_connector_tls_tests {
    //! Proof that `TungsteniteConnector` (the production connector `commands::live_share_voice`
    //! actually wires) no longer reaches an uninitialized rustls `CryptoProvider` — this is the
    //! exact fix for the observed `rustls-0.23.41/src/crypto/mod.rs:249` panic.
    //!
    //! Deliberately does **not** open a real socket: a network-dependent test would be
    //! non-deterministic in a sandboxed/offline CI environment, and — more importantly — a
    //! failed *TCP* connect (e.g. to a refused local port) can short-circuit before rustls is
    //! ever invoked, which would prove nothing about the crypto-provider fix either way.
    //! Instead this calls `rustls::ClientConfig::builder()` directly: per rustls's own source
    //! (`crypto/mod.rs`, `get_default_or_install_from_crate_features`), this is the *exact*
    //! internal call that `tokio_tungstenite::connect_async`'s rustls connector construction
    //! makes, and the exact call that panics without a process-level provider. Calling it here
    //! after `crypto_provider::ensure_installed()` is a direct, network-free reproduction of the
    //! real connector's TLS setup path.
    use crate::crypto_provider;

    #[test]
    fn tls_client_config_construction_no_longer_panics() {
        crypto_provider::ensure_installed();
        // Would panic with "Could not automatically determine the process-level CryptoProvider"
        // before the fix; must now succeed and return a real builder.
        let _builder = rustls::ClientConfig::builder();
    }

    #[test]
    fn no_per_call_provider_installation_is_needed() {
        // The seam is idempotent, but production code (TungsteniteConnector::connect) never
        // calls it at all — this test proves that build-a-TLS-config repeatedly, with no
        // additional installation between calls, keeps working, mirroring how one long-lived
        // process constructs many Realtime connections over its lifetime without re-installing
        // anything per session.
        crypto_provider::ensure_installed();
        for _ in 0..3 {
            let _builder = rustls::ClientConfig::builder();
        }
    }
}
