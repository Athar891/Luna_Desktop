//! The Realtime GA event vocabulary Luna uses.
//!
//! Client events are built with `serde_json::json!` (the GA schema is JSON-shaped, and Luna
//! only ever *writes* these — full struct modeling would be ceremony), while server events are
//! parsed through [`parse_server_event`], which is deliberately tolerant: any event type Luna
//! doesn't consume maps to [`ServerEvent::Unknown`] rather than an error, because the server
//! legitimately emits many event types Luna ignores (transcript deltas, rate limits, …).

use serde_json::{json, Value};

/// Client → server events. `to_json` is the single place event wire shapes are written.
#[derive(Debug, Clone)]
pub enum ClientEvent {
    /// Configure the session: voice, VAD, instructions, tools. Sent once after connect.
    SessionUpdate { session: Value },
    /// Stream one chunk of base64 PCM16 microphone audio.
    InputAudioAppend { audio_base64: String },
    /// Add a user message carrying screen context: optional text plus optional JPEG image.
    UserContextItem { text: Option<String>, image_jpeg_base64: Option<String> },
    /// Report a tool result back to the model.
    FunctionCallOutput { call_id: String, output: String },
    /// Ask the model to respond (Luna drives this explicitly — `create_response` is disabled).
    ResponseCreate { instructions: Option<String> },
    /// Cancel the in-flight response.
    ResponseCancel,
    /// Barge-in bookkeeping: truncate the interrupted assistant item to what was actually heard.
    ItemTruncate { item_id: String, audio_end_ms: u64 },
}

impl ClientEvent {
    pub fn to_json(&self) -> String {
        let value = match self {
            ClientEvent::SessionUpdate { session } => json!({ "type": "session.update", "session": session }),
            ClientEvent::InputAudioAppend { audio_base64 } => json!({ "type": "input_audio_buffer.append", "audio": audio_base64 }),
            ClientEvent::UserContextItem { text, image_jpeg_base64 } => {
                let mut content = Vec::new();
                if let Some(text) = text {
                    content.push(json!({ "type": "input_text", "text": text }));
                }
                if let Some(image) = image_jpeg_base64 {
                    content.push(json!({ "type": "input_image", "image_url": format!("data:image/jpeg;base64,{image}") }));
                }
                json!({
                    "type": "conversation.item.create",
                    "item": { "type": "message", "role": "user", "content": content }
                })
            }
            ClientEvent::FunctionCallOutput { call_id, output } => json!({
                "type": "conversation.item.create",
                "item": { "type": "function_call_output", "call_id": call_id, "output": output }
            }),
            ClientEvent::ResponseCreate { instructions } => match instructions {
                Some(instructions) => json!({ "type": "response.create", "response": { "instructions": instructions } }),
                None => json!({ "type": "response.create" }),
            },
            ClientEvent::ResponseCancel => json!({ "type": "response.cancel" }),
            ClientEvent::ItemTruncate { item_id, audio_end_ms } => json!({
                "type": "conversation.item.truncate",
                "item_id": item_id,
                "content_index": 0,
                "audio_end_ms": audio_end_ms
            }),
        };
        value.to_string()
    }

    /// The wire `"type"` string for this event, exactly as [`to_json`](Self::to_json) writes it —
    /// for diagnostics only (`[LIVE_V2_DIAG] event=realtime_protocol_event`). Never the payload.
    pub fn type_name(&self) -> &'static str {
        match self {
            ClientEvent::SessionUpdate { .. } => "session.update",
            ClientEvent::InputAudioAppend { .. } => "input_audio_buffer.append",
            ClientEvent::UserContextItem { .. } => "conversation.item.create",
            ClientEvent::FunctionCallOutput { .. } => "conversation.item.create",
            ClientEvent::ResponseCreate { .. } => "response.create",
            ClientEvent::ResponseCancel => "response.cancel",
            ClientEvent::ItemTruncate { .. } => "conversation.item.truncate",
        }
    }
}

/// Server → client events Luna consumes.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerEvent {
    SessionCreated,
    SessionUpdated,
    /// The user started speaking — the barge-in trigger. The server has already cancelled any
    /// in-flight response; Luna must stop local playback and truncate.
    SpeechStarted,
    SpeechStopped,
    /// The user's audio turn was committed to the conversation (end of a user turn).
    InputCommitted { item_id: String },
    ResponseCreated { response_id: String },
    /// A chunk of assistant audio (base64 PCM16 24 kHz).
    AudioDelta { response_id: String, item_id: String, audio_base64: String },
    AudioDone { response_id: String, item_id: String },
    /// A completed tool invocation from the model.
    FunctionCall { response_id: String, call_id: String, name: String, arguments: String },
    /// Response finished (`status`: completed / cancelled / failed / incomplete).
    ResponseDone { response_id: String, status: String },
    /// Server-reported error. `code`/`message` are surfaced as error *kinds* only — the message
    /// may echo request content, so callers must not log it verbatim at info level.
    Error { code: String, message: String },
    /// Anything Luna doesn't consume. Carried by type name only.
    Unknown { event_type: String },
}

impl ServerEvent {
    /// The wire `"type"` string this event was parsed from — for diagnostics only
    /// (`[LIVE_V2_DIAG] event=realtime_protocol_event`). Never the payload (audio, transcript
    /// text, tool arguments, error message). Mirrors [`parse_server_event`]'s match arms; kept as
    /// a second, explicit mapping rather than folding logging into the parser so parsing stays a
    /// pure `&str -> ServerEvent` function.
    pub fn type_name(&self) -> &str {
        match self {
            ServerEvent::SessionCreated => "session.created",
            ServerEvent::SessionUpdated => "session.updated",
            ServerEvent::SpeechStarted => "input_audio_buffer.speech_started",
            ServerEvent::SpeechStopped => "input_audio_buffer.speech_stopped",
            ServerEvent::InputCommitted { .. } => "input_audio_buffer.committed",
            ServerEvent::ResponseCreated { .. } => "response.created",
            ServerEvent::AudioDelta { .. } => "response.output_audio.delta",
            ServerEvent::AudioDone { .. } => "response.output_audio.done",
            ServerEvent::FunctionCall { .. } => "response.function_call_arguments.done",
            ServerEvent::ResponseDone { .. } => "response.done",
            ServerEvent::Error { .. } => "error",
            ServerEvent::Unknown { event_type } => event_type.as_str(),
        }
    }
}

fn str_field(value: &Value, field: &str) -> String {
    value.get(field).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// Parses one raw websocket text frame. Malformed JSON is a protocol-level `Error` event (not a
/// panic and not a session-killer by itself — the controller decides severity).
pub fn parse_server_event(raw: &str) -> ServerEvent {
    let value: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(_) => return ServerEvent::Error { code: "malformed_event".into(), message: "unparseable server event".into() },
    };
    let event_type = str_field(&value, "type");
    match event_type.as_str() {
        "session.created" => ServerEvent::SessionCreated,
        "session.updated" => ServerEvent::SessionUpdated,
        "input_audio_buffer.speech_started" => ServerEvent::SpeechStarted,
        "input_audio_buffer.speech_stopped" => ServerEvent::SpeechStopped,
        "input_audio_buffer.committed" => ServerEvent::InputCommitted { item_id: str_field(&value, "item_id") },
        "response.created" => ServerEvent::ResponseCreated {
            response_id: value.pointer("/response/id").and_then(Value::as_str).unwrap_or_default().to_string(),
        },
        "response.output_audio.delta" => ServerEvent::AudioDelta {
            response_id: str_field(&value, "response_id"),
            item_id: str_field(&value, "item_id"),
            audio_base64: str_field(&value, "delta"),
        },
        "response.output_audio.done" => ServerEvent::AudioDone {
            response_id: str_field(&value, "response_id"),
            item_id: str_field(&value, "item_id"),
        },
        "response.function_call_arguments.done" => ServerEvent::FunctionCall {
            response_id: str_field(&value, "response_id"),
            call_id: str_field(&value, "call_id"),
            name: str_field(&value, "name"),
            arguments: str_field(&value, "arguments"),
        },
        "response.done" => ServerEvent::ResponseDone {
            response_id: value.pointer("/response/id").and_then(Value::as_str).unwrap_or_default().to_string(),
            status: value.pointer("/response/status").and_then(Value::as_str).unwrap_or_default().to_string(),
        },
        "error" => ServerEvent::Error {
            code: value.pointer("/error/code").and_then(Value::as_str).unwrap_or("unknown").to_string(),
            message: value.pointer("/error/message").and_then(Value::as_str).unwrap_or_default().to_string(),
        },
        other => ServerEvent::Unknown { event_type: other.to_string() },
    }
}

/// Builds the GA `session.update` payload for a Live Share voice session.
///
/// The three deliberate choices, all load-bearing for the product behavior:
/// - `semantic_vad` — the server still detects user speech turns and emits `speech_started` /
///   `speech_stopped` / `input_audio_buffer.committed`; this is Luna's turn-boundary signal.
/// - `interrupt_response: false` (Phase 9G.R2, Defect A) — the server must *not* autonomously
///   cancel an in-flight response on detected speech. That behavior made the server a second,
///   faster interruption authority that cancelled responses when the mic merely picked up Luna's
///   own speaker output, before Luna's local self-playback classifier could reject the barge-in.
///   With it off, Luna's `classify_barge_in` is the single interruption authority: on a genuine
///   accepted barge-in the controller sends `response.cancel` itself (see the controller's
///   `SpeechStarted`/`GenuineUserBargeIn` path); a rejected self-playback trigger cancels nothing.
/// - `create_response: false` — the server never auto-responds on turn end; Luna injects the
///   freshest screen context first and then explicitly sends `response.create`. This is what
///   makes screen analysis event-driven rather than an uncontrolled side effect of VAD.
pub fn live_share_session_config(voice: &str, instructions: &str, tools: Value) -> Value {
    json!({
        "type": "realtime",
        "model": super::REALTIME_MODEL,
        "output_modalities": ["audio"],
        "audio": {
            "input": {
                "format": { "type": "audio/pcm", "rate": 24000 },
                "turn_detection": {
                    "type": "semantic_vad",
                    "interrupt_response": false,
                    "create_response": false
                }
            },
            "output": {
                "format": { "type": "audio/pcm", "rate": 24000 },
                "voice": voice
            }
        },
        "instructions": instructions,
        "tools": tools,
        "tool_choice": "auto"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_append_wire_shape() {
        let event = ClientEvent::InputAudioAppend { audio_base64: "QUJD".into() };
        let parsed: Value = serde_json::from_str(&event.to_json()).unwrap();
        assert_eq!(parsed["type"], "input_audio_buffer.append");
        assert_eq!(parsed["audio"], "QUJD");
    }

    #[test]
    fn user_context_item_carries_text_and_image_parts() {
        let event = ClientEvent::UserContextItem { text: Some("screen changed".into()), image_jpeg_base64: Some("aW1n".into()) };
        let parsed: Value = serde_json::from_str(&event.to_json()).unwrap();
        assert_eq!(parsed["item"]["role"], "user");
        let content = parsed["item"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(content[1]["type"], "input_image");
        assert!(content[1]["image_url"].as_str().unwrap().starts_with("data:image/jpeg;base64,"));
    }

    #[test]
    fn truncate_pins_content_index_zero() {
        let event = ClientEvent::ItemTruncate { item_id: "item_1".into(), audio_end_ms: 1234 };
        let parsed: Value = serde_json::from_str(&event.to_json()).unwrap();
        assert_eq!(parsed["type"], "conversation.item.truncate");
        assert_eq!(parsed["item_id"], "item_1");
        assert_eq!(parsed["audio_end_ms"], 1234);
        assert_eq!(parsed["content_index"], 0);
    }

    #[test]
    fn parses_speech_started_and_audio_delta() {
        assert_eq!(parse_server_event(r#"{"type":"input_audio_buffer.speech_started","audio_start_ms":100,"item_id":"i1"}"#), ServerEvent::SpeechStarted);
        let delta = parse_server_event(r#"{"type":"response.output_audio.delta","response_id":"r1","item_id":"i2","delta":"cGNt"}"#);
        assert_eq!(delta, ServerEvent::AudioDelta { response_id: "r1".into(), item_id: "i2".into(), audio_base64: "cGNt".into() });
    }

    #[test]
    fn parses_function_call_done() {
        let raw = r#"{"type":"response.function_call_arguments.done","response_id":"r1","call_id":"c1","name":"guide","arguments":"{\"instruction\":\"Click General.\"}"}"#;
        match parse_server_event(raw) {
            ServerEvent::FunctionCall { response_id, call_id, name, arguments } => {
                assert_eq!(response_id, "r1");
                assert_eq!(call_id, "c1");
                assert_eq!(name, "guide");
                assert!(arguments.contains("Click General."));
            }
            other => panic!("expected FunctionCall, got {other:?}"),
        }
    }

    #[test]
    fn parses_response_done_status() {
        let raw = r#"{"type":"response.done","response":{"id":"r9","status":"cancelled"}}"#;
        assert_eq!(parse_server_event(raw), ServerEvent::ResponseDone { response_id: "r9".into(), status: "cancelled".into() });
    }

    #[test]
    fn unknown_event_types_do_not_error() {
        assert_eq!(
            parse_server_event(r#"{"type":"rate_limits.updated","rate_limits":[]}"#),
            ServerEvent::Unknown { event_type: "rate_limits.updated".into() }
        );
    }

    #[test]
    fn malformed_json_is_a_protocol_error_event() {
        match parse_server_event("not json") {
            ServerEvent::Error { code, .. } => assert_eq!(code, "malformed_event"),
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn client_event_type_name_matches_the_wire_type_field() {
        let cases: Vec<(ClientEvent, &str)> = vec![
            (ClientEvent::SessionUpdate { session: json!({}) }, "session.update"),
            (ClientEvent::InputAudioAppend { audio_base64: "QUJD".into() }, "input_audio_buffer.append"),
            (ClientEvent::UserContextItem { text: None, image_jpeg_base64: None }, "conversation.item.create"),
            (ClientEvent::FunctionCallOutput { call_id: "c1".into(), output: "ok".into() }, "conversation.item.create"),
            (ClientEvent::ResponseCreate { instructions: None }, "response.create"),
            (ClientEvent::ResponseCancel, "response.cancel"),
            (ClientEvent::ItemTruncate { item_id: "i1".into(), audio_end_ms: 0 }, "conversation.item.truncate"),
        ];
        for (event, expected_type) in cases {
            let parsed: Value = serde_json::from_str(&event.to_json()).unwrap();
            assert_eq!(event.type_name(), expected_type);
            assert_eq!(parsed["type"], expected_type, "type_name must match to_json's wire type");
        }
    }

    #[test]
    fn server_event_type_name_round_trips_through_parse_server_event() {
        let cases = [
            r#"{"type":"session.created"}"#,
            r#"{"type":"session.updated"}"#,
            r#"{"type":"input_audio_buffer.speech_started"}"#,
            r#"{"type":"input_audio_buffer.speech_stopped"}"#,
            r#"{"type":"input_audio_buffer.committed","item_id":"i1"}"#,
            r#"{"type":"response.created","response":{"id":"r1"}}"#,
            r#"{"type":"response.output_audio.delta","response_id":"r1","item_id":"i2","delta":"cGNt"}"#,
            r#"{"type":"response.output_audio.done","response_id":"r1","item_id":"i2"}"#,
            r#"{"type":"response.function_call_arguments.done","response_id":"r1","call_id":"c1","name":"n","arguments":"{}"}"#,
            r#"{"type":"response.done","response":{"id":"r1","status":"completed"}}"#,
            r#"{"type":"error","error":{"code":"e","message":"m"}}"#,
        ];
        for raw in cases {
            let expected_type: Value = serde_json::from_str(raw).unwrap();
            let event = parse_server_event(raw);
            assert_eq!(event.type_name(), expected_type["type"].as_str().unwrap());
        }
        // Unknown carries whatever type string arrived on the wire, verbatim.
        let unknown = parse_server_event(r#"{"type":"rate_limits.updated"}"#);
        assert_eq!(unknown.type_name(), "rate_limits.updated");
    }

    #[test]
    fn session_config_keeps_semantic_vad_but_disables_server_side_interruption_and_auto_response() {
        // Phase 9G.R2 (Defect A): the exact serialized turn_detection Luna depends on — semantic
        // VAD retained (turn detection / speech_started still fire), but the server must neither
        // auto-cancel an in-flight response (`interrupt_response:false` — Luna is the single
        // interruption authority now) nor auto-create responses (`create_response:false`).
        let config = live_share_session_config("marin", "guide the user", json!([]));
        let turn_detection = &config["audio"]["input"]["turn_detection"];
        assert_eq!(turn_detection["type"], "semantic_vad");
        assert_eq!(turn_detection["interrupt_response"], false);
        assert_eq!(turn_detection["create_response"], false);
        assert_eq!(config["audio"]["output"]["voice"], "marin");
        assert_eq!(config["model"], crate::openai_realtime::REALTIME_MODEL);
    }
}
