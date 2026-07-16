use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tiny_http::{Header, Method, Response, Server};

pub const MOCK_TOKEN: &str = "mock-ha-token";
pub const MOCK_PORT: u16 = 18123;

static STARTED: AtomicBool = AtomicBool::new(false);

/// Starts a tiny local Home Assistant stand-in (a couple of lights you can flip)
/// so the smart-home flow is demoable without a real HA instance. Idempotent —
/// calling this more than once just returns the already-running port.
pub fn start() -> Result<u16, String> {
    if STARTED.swap(true, Ordering::SeqCst) {
        return Ok(MOCK_PORT);
    }

    let server = Server::http(("127.0.0.1", MOCK_PORT)).map_err(|e| {
        STARTED.store(false, Ordering::SeqCst);
        e.to_string()
    })?;

    let states: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::from([
        ("light.living_room".to_string(), "off".to_string()),
        ("light.bedroom".to_string(), "off".to_string()),
    ])));

    std::thread::spawn(move || {
        for mut request in server.incoming_requests() {
            let method = request.method().clone();
            let url = request.url().to_string();

            if url == "/api/" && method == Method::Get {
                respond_json(request, 200, serde_json::json!({ "message": "Mock Home Assistant API running." }));
                continue;
            }

            if url == "/api/states" && method == Method::Get {
                let st = states.lock().unwrap();
                let list: Vec<_> = st.iter().map(|(k, v)| serde_json::json!({ "entity_id": k, "state": v })).collect();
                respond_json(request, 200, serde_json::json!(list));
                continue;
            }

            if let Some(rest) = url.strip_prefix("/api/services/") {
                let mut parts = rest.splitn(2, '/');
                let _domain = parts.next().unwrap_or("");
                let service = parts.next().unwrap_or("");

                let mut body = String::new();
                let _ = request.as_reader().read_to_string(&mut body);
                let entity_id = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| v.get("entity_id").and_then(|e| e.as_str()).map(|s| s.to_string()))
                    .unwrap_or_default();

                let mut st = states.lock().unwrap();
                let new_state = match service {
                    "turn_on" => "on".to_string(),
                    "turn_off" => "off".to_string(),
                    "toggle" => {
                        if st.get(&entity_id).map(|s| s.as_str()) == Some("on") {
                            "off".to_string()
                        } else {
                            "on".to_string()
                        }
                    }
                    _ => "on".to_string(),
                };
                st.insert(entity_id.clone(), new_state.clone());
                drop(st);

                respond_json(request, 200, serde_json::json!([{ "entity_id": entity_id, "state": new_state }]));
                continue;
            }

            let _ = request.respond(Response::from_string("not found").with_status_code(404));
        }
    });

    Ok(MOCK_PORT)
}

fn respond_json(request: tiny_http::Request, status: u16, body: serde_json::Value) {
    let header = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap();
    let response = Response::from_string(body.to_string()).with_status_code(status).with_header(header);
    let _ = request.respond(response);
}
