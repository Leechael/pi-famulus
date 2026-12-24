use super::*;
use std::collections::BTreeMap;
use std::io::Read;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};

/// An address for a daemon's MCP listener. Reserved, not bound and released:
/// a released port can be another test's listener by the time the daemon
/// binds it, and the test then talks to that one.
pub(super) fn vacant_address() -> SocketAddr {
    reserve_addr().local_addr().unwrap()
}

/// Tests here run a daemon; give each one a private copy of the binary so
/// the daemon's exe watcher never sees the shared cargo-target binary
/// replaced mid-test. A concurrent `cargo build` of the target directory
/// changes the invoked file's identity, which the watcher reports as a
/// "binary-changed" in-place upgrade: the daemon quiesces and execs, dropping
/// every relay and plugin connection and failing long tests at random points.
pub(super) fn stable_fixture() -> Fixture {
    Fixture::with_private_binary()
}

fn http(
    address: SocketAddr,
    path: &str,
    body: Value,
    headers: &[(&str, &str)],
) -> (u16, BTreeMap<String, String>, String) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let mut request = client
            .post(format!("http://{address}{path}"))
            .json(&body)
            .header("Accept", "application/json, text/event-stream");
        for (key, value) in headers {
            request = request.header(*key, *value);
        }
        // The MCP listener binds after the local socket the fixture waits for;
        // a refused connect sent nothing, so retrying it is safe.
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        let response = loop {
            match request.try_clone().unwrap().send().await {
                Err(error) if error.is_connect() && Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                result => break result.expect("HTTP response before deadline"),
            }
        };
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_string()))
            .collect();
        (status, headers, response.text().await.unwrap())
    })
}

fn rpc_response(raw: &str) -> Value {
    if let Ok(value) = serde_json::from_str(raw) {
        return value;
    }
    let data = raw
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("JSON or SSE MCP response");
    serde_json::from_str(data).unwrap()
}

pub(super) fn mcp(address: SocketAddr, token: &str, method: &str, mut params: Value) -> Value {
    params["_meta"] = json!({"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"fixture","version":"1"},"io.modelcontextprotocol/clientCapabilities":{}});
    let name = params["name"].as_str().unwrap_or_default().to_string();
    let mut headers = vec![
        ("MCP-Protocol-Version", "2026-07-28"),
        ("Mcp-Method", method),
    ];
    if !name.is_empty() {
        headers.push(("Mcp-Name", &name));
    }
    let authorization = format!("Bearer {token}");
    if !token.is_empty() {
        headers.push(("Authorization", &authorization));
    }
    let (status, _, raw) = http(
        address,
        "/mcp",
        json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}),
        &headers,
    );
    assert_eq!(status, 200, "MCP HTTP error: {raw}");
    let value = rpc_response(&raw);
    assert!(value.get("error").is_none(), "MCP protocol error: {value}");
    value["result"].clone()
}

pub(super) fn tool(address: SocketAddr, token: &str, name: &str, arguments: Value) -> Value {
    let result = mcp(
        address,
        token,
        "tools/call",
        json!({"name":name,"arguments":arguments}),
    );
    assert_ne!(result["isError"], true, "MCP tool error: {result}");
    serde_json::from_str(
        result["content"][0]["text"]
            .as_str()
            .expect("MCP tool text JSON"),
    )
    .unwrap()
}

#[test]
fn mcp_lists_non_ui_tools_sends_and_queries_receipts_without_new_turn_injection() {
    let mut fixture = stable_fixture();
    let address = vacant_address();
    let listen = address.to_string();
    fixture.start_with(
        &["--mcp-listen", &listen, "--mcp-token", "fixture-secret"],
        &[],
    );
    let _sender = fixture.plugin("sender", "busy");
    let mut target = fixture.plugin("target", "busy");
    let tools = mcp(address, "fixture-secret", "tools/list", json!({}));
    let names: Vec<&str> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    for name in [
        "send",
        "list_sessions",
        "name_session",
        "message_status",
        "notify_when_idle",
        "idle_status",
        "session_status",
        "start_session",
        "stop_session",
    ] {
        assert!(names.contains(&name), "MCP tool {name} absent: {tools}");
    }
    let sessions = tool(address, "fixture-secret", "list_sessions", json!({}));
    assert!(sessions
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["id"] == "pi/target"));
    let sent = tool(
        address,
        "fixture-secret",
        "send",
        json!({"from":"pi/sender","to":"pi/target","message":"MCP body"}),
    );
    assert_eq!(sent["status"], "delivered");
    assert_eq!(target.event("deliver")["message_id"], sent["messageId"]);
    target.ok(json!({"op":"receipt","message_id":sent["messageId"],"status":"read"}));
    let status = tool(
        address,
        "fixture-secret",
        "message_status",
        json!({"message_id":sent["messageId"]}),
    );
    assert_eq!(status["status"], "read");
    target.no_event();
}

#[test]
fn mcp_auth_origin_and_missing_sender_reject_before_delivery() {
    let mut fixture = stable_fixture();
    let address = vacant_address();
    let listen = address.to_string();
    fixture.start_with(
        &["--mcp-listen", &listen, "--mcp-token", "fixture-secret"],
        &[],
    );
    let mut target = fixture.plugin("target", "busy");
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"send","arguments":{"to":"pi/target","message":"not authorized"}}});
    let (status, _, _) = http(
        address,
        "/mcp",
        request.clone(),
        &[("MCP-Protocol-Version", "2025-11-25")],
    );
    assert_eq!(status, 401);
    let (status, _, _) = http(
        address,
        "/mcp",
        request,
        &[
            ("MCP-Protocol-Version", "2025-11-25"),
            ("Authorization", "Bearer fixture-secret"),
            ("Origin", "https://foreign.invalid"),
        ],
    );
    assert_eq!(status, 403);
    let result = mcp(
        address,
        "fixture-secret",
        "tools/call",
        json!({"name":"send","arguments":{"to":"pi/target","message":"missing sender"}}),
    );
    assert_eq!(result["isError"], true);
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("from required"));
    target.no_event();
}

#[test]
fn mcp_without_a_configured_token_requires_a_generated_private_one() {
    use std::os::unix::fs::PermissionsExt;
    let mut fixture = stable_fixture();
    let address = vacant_address();
    let listen = address.to_string();
    fixture.start_with(&["--mcp-listen", &listen], &[]);
    let mut target = fixture.plugin("target", "busy");
    let _sender = fixture.plugin("sender", "busy");
    let token_file = fixture.root.join("state/mcp-token");
    let mode = fs::metadata(&token_file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "token file mode {mode:o}");
    let token = fixture.mcp_token();
    assert!(token.len() >= 64, "weak generated token {token:?}");
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"send","arguments":{"from":"pi/sender","to":"pi/target","message":"unauthenticated"}}});
    for authorization in ["", "Bearer ", "Bearer wrong"] {
        let mut headers = vec![("MCP-Protocol-Version", "2025-11-25")];
        if !authorization.is_empty() {
            headers.push(("Authorization", authorization));
        }
        let (status, _, raw) = http(address, "/mcp", request.clone(), &headers);
        assert_eq!(status, 401, "{authorization:?} was not rejected: {raw}");
    }
    target.no_event();
    tool(
        address,
        &token,
        "send",
        json!({"from":"pi/sender","to":"pi/target","message":"authenticated"}),
    );
    target.event("deliver");
    let output = fixture.run(&["status", "--tools", "--json"]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["mcp_token_file"],
        token_file.to_string_lossy().as_ref(),
        "status must point clients at the generated token: {report}"
    );
}

#[test]
fn mcp_send_refuses_a_sender_that_is_not_a_live_local_session() {
    let mut fixture = stable_fixture();
    let address = vacant_address();
    let listen = address.to_string();
    fixture.start_with(&["--mcp-listen", &listen], &[]);
    let mut target = fixture.plugin("target", "busy");
    for from in ["codex/forged", "pi/absent", "webhook/none"] {
        let result = mcp(
            address,
            &fixture.mcp_token(),
            "tools/call",
            json!({"name":"send","arguments":{"from":from,"to":"pi/target","message":"forged sender"}}),
        );
        assert_eq!(result["isError"], true, "forged {from} accepted: {result}");
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("not a local intercom session"),
            "wrong refusal for {from}: {result}"
        );
    }
    target.no_event();
    let _sender = fixture.plugin("sender", "busy");
    let sent = tool(
        address,
        &fixture.mcp_token(),
        "send",
        json!({"from":"pi/sender","to":"pi/target","message":"live sender"}),
    );
    assert_eq!(target.event("deliver")["message_id"], sent["messageId"]);
}

#[test]
fn mcp_legacy_initialize_and_modern_stateless_tools_share_contract() {
    let mut fixture = stable_fixture();
    let address = vacant_address();
    let listen = address.to_string();
    fixture.start_with(&["--mcp-listen", &listen], &[]);
    let authorization = format!("Bearer {}", fixture.mcp_token());
    let (status, headers, raw) = http(
        address,
        "/mcp",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}}),
        &[("Authorization", &authorization)],
    );
    assert_eq!(status, 200, "legacy initialize: {raw}");
    assert_eq!(
        rpc_response(&raw)["result"]["protocolVersion"],
        "2025-06-18"
    );
    assert!(
        !headers.contains_key("mcp-session-id"),
        "Go's stateless transport never mints a legacy session"
    );
    let session = "arbitrary-legacy-session-is-ignored";
    let (status, _, raw) = http(
        address,
        "/mcp",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        &[
            ("MCP-Protocol-Version", "2025-06-18"),
            ("Mcp-Session-Id", session),
            ("Authorization", &authorization),
        ],
    );
    assert_eq!(status, 200, "legacy tools/list: {raw}");
    assert!(rpc_response(&raw)["result"]["tools"].is_array());
    let (status, _, raw) = http(
        address,
        "/mcp",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"fixture","version":"1"},"io.modelcontextprotocol/clientCapabilities":{}}}}),
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/list"),
            ("Authorization", &authorization),
        ],
    );
    assert_eq!(status, 200, "modern stateless tools/list: {raw}");
    assert!(rpc_response(&raw)["result"]["tools"].is_array());
}

#[derive(Clone, Debug)]
struct HttpRequest {
    method: String,
    headers: BTreeMap<String, String>,
    body: Value,
    raw_body: Vec<u8>,
}

struct HttpFixture {
    address: SocketAddr,
    requests: mpsc::Receiver<HttpRequest>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl HttpFixture {
    fn new(handler: impl Fn(&HttpRequest) -> (u16, Value) + Send + 'static) -> Self {
        Self::raw(move |request| {
            let (status, value) = handler(request);
            (status, serde_json::to_vec(&value).unwrap())
        })
    }
    fn raw(handler: impl Fn(&HttpRequest) -> (u16, Vec<u8>) + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let (tx, requests) = mpsc::channel();
        let worker = thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let mut stream = match listener.accept() {
                    // BSD-derived systems inherit O_NONBLOCK from the listener.
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).unwrap_or(0) == 0 {
                    continue;
                }
                let parts: Vec<&str> = first.split_whitespace().collect();
                if parts.len() < 2 {
                    continue;
                }
                let mut headers = BTreeMap::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':') {
                        headers.insert(key.to_lowercase(), value.trim().to_string());
                    }
                }
                let length: usize = headers
                    .get("content-length")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let request = HttpRequest {
                    method: parts[0].to_string(),
                    headers,
                    body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                    raw_body: body,
                };
                let response = handler(&request);
                let _ = tx.send(request);
                let body = response.1;
                let wire = format!("HTTP/1.1 {} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",response.0,body.len());
                let _ = stream
                    .write_all(wire.as_bytes())
                    .and_then(|_| stream.write_all(&body));
            }
        });
        Self {
            address,
            requests,
            stop,
            worker: Some(worker),
        }
    }
    fn url(&self) -> String {
        format!("http://{}", self.address)
    }
    fn request(&self) -> HttpRequest {
        self.requests
            .recv_timeout(TIMEOUT)
            .expect("expected HTTP request")
    }
}

impl Drop for HttpFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[test]
fn webhook_consent_local_rpc_requires_an_exact_id_and_lists_plaintext() {
    let endpoint = HttpFixture::new(|_| (200, json!({"status":"queued"})));
    let mut fixture = stable_fixture();
    fixture.config(&format!(
        "[[endpoint]]\nname='alerts'\nurl='{}'\n",
        endpoint.url()
    ));
    fixture.start();
    let mut sender = fixture.plugin("sender", "busy");
    for to in ["alerts", "LER", "webhook/aler"] {
        sender.reject(json!({"op":"send","to":to,"body":"not explicit"}), "unknown session");
    }
    let row = fixture.sessions().into_iter().find(|row| row["id"] == "webhook/alerts").unwrap();
    assert_eq!(row["plaintext"], true, "{row}");
    let sent = sender.ok(json!({"op":"send","to":"webhook/alerts","body":"explicit"}));
    assert_eq!(sent["last_hop"], "unencrypted", "{sent}");
    assert_eq!(endpoint.request().body["message"]["body"], "explicit");
    assert!(endpoint.requests.try_recv().is_err(), "unexpected second POST");
}

#[test]
fn webhook_consent_cli_requires_an_exact_id_and_reports_last_hop() {
    let endpoint = HttpFixture::new(|_| (200, json!({"status":"queued"})));
    let mut fixture = stable_fixture();
    fixture.config(&format!(
        "[[endpoint]]\nname='alerts'\nurl='{}'\n",
        endpoint.url()
    ));
    fixture.start();
    let rejected = fixture.run(&["send", "alerts", "not explicit"]);
    assert!(!rejected.status.success(), "CLI sent to a bare webhook name");
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("unknown session"));
    let sent = fixture.run(&["send", "webhook/alerts", "explicit"]);
    assert_cli_ok(&sent);
    assert!(String::from_utf8_lossy(&sent.stdout).contains("last_hop=unencrypted"));
    assert_eq!(endpoint.request().body["message"]["body"], "explicit");
    assert!(endpoint.requests.try_recv().is_err(), "unexpected second POST");
}

#[test]
fn webhook_consent_mcp_requires_an_exact_id_and_reports_last_hop() {
    let endpoint = HttpFixture::new(|_| (200, json!({"status":"queued"})));
    let mut fixture = stable_fixture();
    fixture.config(&format!(
        "[[endpoint]]\nname='alerts'\nurl='{}'\n",
        endpoint.url()
    ));
    let address = vacant_address();
    fixture.start_with(&["--mcp-listen", &address.to_string(), "--mcp-token", "fixture-secret"], &[]);
    let _sender = fixture.plugin("sender", "busy");
    let rejected = mcp(address, "fixture-secret", "tools/call", json!({"name":"send","arguments":{"from":"pi/sender","to":"alerts","message":"not explicit"}}));
    assert_eq!(rejected["isError"], true, "{rejected}");
    assert!(rejected["content"][0]["text"].as_str().unwrap().contains("unknown session"));
    let sent = tool(address, "fixture-secret", "send", json!({"from":"pi/sender","to":"webhook/alerts","message":"explicit"}));
    assert_eq!(sent["status"], "delivered", "{sent}");
    assert_eq!(sent["last_hop"], "unencrypted", "{sent}");
    assert_eq!(endpoint.request().body["message"]["body"], "explicit");
    assert!(endpoint.requests.try_recv().is_err(), "unexpected second POST");
}

#[test]
fn local_webhook_signed_handoff_accepts_queued_and_preserves_message_id() {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    let endpoint = HttpFixture::new(|_| (200, json!({"status":"queued"})));
    let mut fixture = stable_fixture();
    fixture.config(&format!(
        "[[endpoint]]\nname='fixture'\nurl='{}'\nsecret='shared-key'\n",
        endpoint.url()
    ));
    fixture.start();
    let mut sender = fixture.plugin("sender", "busy");
    let sent = sender.ok(json!({"op":"send","to":"webhook/fixture","body":"webhook body"}));
    assert_eq!(sent["status"], "delivered");
    let request = endpoint.request();
    assert_eq!(request.method, "POST");
    assert_eq!(request.body["message"]["body"], "webhook body");
    assert_eq!(request.body["message"]["id"], sent["message_id"]);
    assert_eq!(request.body["message"]["from_session"], "pi/sender");
    assert_eq!(request.body["event"], "message.created");
    let signature = request
        .headers
        .get("x-intercom-signature")
        .expect("webhook signature header");
    let mut mac = Hmac::<Sha256>::new_from_slice(b"shared-key").unwrap();
    mac.update(&request.raw_body);
    let digest = mac.finalize().into_bytes();
    let expected = format!(
        "sha256={}",
        digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    assert_eq!(signature, &expected);
    assert_eq!(request.headers.get("x-hub-signature-256"), Some(&expected));
    assert_eq!(
        request.headers.get("x-request-id").unwrap(),
        sent["message_id"].as_str().unwrap()
    );
}

#[test]
fn local_webhook_client_error_does_not_retry_or_report_success() {
    let endpoint = HttpFixture::new(|_| (400, json!({"error":"refused"})));
    let mut fixture = stable_fixture();
    fixture.config(&format!(
        "[[endpoint]]\nname='fixture'\nurl='{}'\nsecret='shared-key'\n",
        endpoint.url()
    ));
    fixture.start();
    let mut sender = fixture.plugin("sender", "busy");
    let failed = sender.call(json!({"op":"send","to":"webhook/fixture","body":"once only"}));
    assert_ne!(failed["ok"], true);
    endpoint.request();
    assert!(
        endpoint
            .requests
            .recv_timeout(Duration::from_millis(350))
            .is_err(),
        "4xx must not be retried"
    );
}

#[allow(dead_code)] // Legacy inventory tests still share this transport fixture incrementally.
type WireHandler = dyn Fn(&Value) -> Vec<Value> + Send + Sync;

pub(super) struct WireRelay {
    address: SocketAddr,
    pub(super) requests: mpsc::Receiver<Value>,
    request_tx: mpsc::Sender<Value>,
    outgoing: mpsc::Sender<Value>,
    incoming: std::sync::Mutex<Option<mpsc::Receiver<Value>>>,
    handler: Arc<WireHandler>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

#[allow(dead_code)] // Keep the fixture helpers together while remaining relay tests migrate.
impl WireRelay {
    pub(super) fn new(handler: impl Fn(&Value) -> Vec<Value> + Send + Sync + 'static) -> Self {
        let (request_tx, requests) = mpsc::channel();
        let (outgoing, incoming) = mpsc::channel();
        Self {
            address: "127.0.0.1:1".parse().unwrap(),
            requests,
            request_tx,
            outgoing,
            incoming: std::sync::Mutex::new(Some(incoming)),
            handler: Arc::new(handler),
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
        }
    }
    #[allow(dead_code)]
    fn with_transport(
        handler: impl Fn(&Value) -> Vec<Value> + Send + 'static,
        silent_after_welcome: bool,
        reject_upgrade: bool,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let (tx, requests) = mpsc::channel();
        let request_tx = tx.clone();
        let (outgoing, rx) = mpsc::channel::<Value>();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let worker = thread::spawn(move || {
            'connections: while !stopped.load(Ordering::Relaxed) {
                let mut stream = match listener.accept() {
                    // BSD-derived systems inherit O_NONBLOCK from the listener.
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                stream.set_nodelay(true).unwrap();
                // HTTP upgrades may arrive in fragments; the outbound queue's
                // short polling interval applies only after the handshake.
                stream.set_read_timeout(Some(TIMEOUT)).unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                if reject_upgrade {
                    let deadline = Instant::now() + TIMEOUT;
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n")
                        && request.len() < 32768
                        && Instant::now() < deadline
                        && !stopped.load(Ordering::Relaxed)
                    {
                        let mut byte = [0u8; 1];
                        match stream.read(&mut byte) {
                            Ok(1) => request.push(byte[0]),
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) => {}
                            _ => break,
                        }
                    }
                    let _=stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    let _=tx.send(json!({"type":"_fixture_upgrade_attempt","request":String::from_utf8_lossy(&request)}));
                    continue;
                }
                let Ok(mut ws) = tokio_tungstenite::tungstenite::accept(stream) else {
                    continue;
                };
                // Keep round-trip delivery barriers prompt without imposing
                // this polling interval on the HTTP upgrade above.
                ws.get_mut()
                    .set_read_timeout(Some(Duration::from_millis(2)))
                    .unwrap();
                let mut welcomed = false;
                let mut after_welcome = false;
                while !stopped.load(Ordering::Relaxed) {
                    if silent_after_welcome && after_welcome {
                        let _ = tx.send(json!({"type":"_fixture_silent"}));
                        let mut bytes = [0u8; 4096];
                        while !stopped.load(Ordering::Relaxed) {
                            match ws.get_mut().read(&mut bytes) {
                                Ok(0) => {
                                    let _ = tx.send(json!({"type":"_fixture_transport_closed"}));
                                    continue 'connections;
                                }
                                Ok(_) => {}
                                Err(error)
                                    if matches!(
                                        error.kind(),
                                        std::io::ErrorKind::WouldBlock
                                            | std::io::ErrorKind::TimedOut
                                    ) => {}
                                Err(_) => {
                                    let _ = tx.send(json!({"type":"_fixture_transport_closed"}));
                                    continue 'connections;
                                }
                            }
                        }
                        break;
                    }
                    for frame in rx.try_iter() {
                        if frame["_fixture_disconnect"] == true {
                            let _ = ws.close(None);
                            continue 'connections;
                        }
                        if ws
                            .send(tokio_tungstenite::tungstenite::Message::text(
                                frame.to_string(),
                            ))
                            .is_err()
                        {
                            break;
                        }
                    }
                    let frame = match ws.read() {
                        Ok(frame) => frame,
                        Err(tokio_tungstenite::tungstenite::Error::Io(e))
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            continue
                        }
                        Err(_) => break,
                    };
                    if frame.is_ping() {
                        let payload = frame.into_data();
                        let _ = ws.send(tokio_tungstenite::tungstenite::Message::Pong(
                            payload.clone(),
                        ));
                        let _ =
                            tx.send(json!({"type":"_fixture_ws_ping","payload":payload.to_vec()}));
                        continue;
                    }
                    if !frame.is_text() {
                        continue;
                    }
                    let Ok(request) = serde_json::from_str::<Value>(frame.to_text().unwrap())
                    else {
                        continue;
                    };
                    let _ = tx.send(request.clone());
                    if welcomed && request["type"] != "register" {
                        after_welcome = true;
                    }
                    for response in handler(&request) {
                        if response["type"] == "welcome" {
                            welcomed = true;
                        }
                        if ws
                            .send(tokio_tungstenite::tungstenite::Message::text(
                                response.to_string(),
                            ))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });
        Self {
            address,
            requests,
            request_tx,
            outgoing,
            incoming: std::sync::Mutex::new(None),
            handler: Arc::new(|_| Vec::new()),
            stop,
            worker: Some(worker),
        }
    }
    fn url(&self) -> String {
        format!("http://{}", self.address)
    }
    pub(super) fn push(&self, frame: Value) {
        self.outgoing.send(frame).unwrap();
    }
    /// `request`, for a frame that needs daemon time to pass (the next
    /// snapshot, a re-register after the reconnect backoff). Manual clock:
    /// step 250ms ticks while waiting, at most `RELAY_WAIT_MS` of daemon
    /// time. Real clock: plain `request`.
    pub(super) fn request_stepping(&self, fixture: &Fixture, kind: &str) -> Value {
        assert!(fixture.manual, "request_stepping needs the manual clock");
        let mut stepped = 0;
        loop {
            while let Ok(frame) = self.requests.recv_timeout(Duration::from_millis(20)) {
                if frame["type"] == kind {
                    return frame;
                }
            }
            assert!(stepped < RELAY_WAIT_MS, "no relay {kind} frame within {stepped}ms of daemon time");
            fixture.let_pass(250);
            stepped += 250;
        }
    }

    pub(super) fn request(&self, kind: &str) -> Value {
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        loop {
            let frame = self
                .requests
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("relay frame before deadline");
            if frame["type"] == kind {
                return frame;
            }
        }
    }
    /// Every frame the daemon sends while `ms` of daemon time passes
    /// (manual clock only). The window is stepped; then a marker session is
    /// registered and one more snapshot period stepped, and frames are read
    /// until a snapshot lists the marker. That snapshot was built after the
    /// window, and frames on the relay socket are ordered, so every frame
    /// sent inside the window arrived before it. No snapshot counting, so an
    /// earlier snapshot that was or was not read cannot shift the barrier.
    pub(super) fn frames_through(&self, fixture: &Fixture, ms: u64) -> Vec<Value> {
        assert!(fixture.manual, "frames_through needs the manual clock");
        fixture.let_pass(ms);
        let _marker = fixture.plugin("relay-window-marker", "busy");
        fixture.let_pass(RELAY_SNAPSHOT_MS);
        let mut frames = Vec::new();
        loop {
            let frame = self
                .requests
                .recv_timeout(TIMEOUT)
                .expect("relay snapshot listing the window marker");
            let marked = frame["type"] == "snapshot"
                && frame["sessions"].as_array().is_some_and(|rows| {
                    rows.iter().any(|row| {
                        row["id"] == "pi/relay-window-marker" || row["name"] == "name-relay-window-marker"
                    })
                });
            frames.push(frame);
            if marked {
                return frames;
            }
        }
    }

    /// No forbidden frame reaches the relay while `ms` of daemon time passes:
    /// stepped and checked through the snapshot barrier on the manual clock
    /// (`frames_through`), waited out on the real clock.
    fn assert_quiet_for(
        &self,
        fixture: &Fixture,
        ms: u64,
        forbidden: impl Fn(&Value) -> bool,
        why: &str,
    ) {
        assert!(fixture.manual, "assert_quiet_for needs the manual clock");
        for frame in self.frames_through(fixture, ms) {
            assert!(!forbidden(&frame), "{why}: {frame}");
        }
    }


}

impl Drop for WireRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[path = "network_extra.rs"]
mod extra;

pub(super) fn relay_basics(request: &Value) -> Vec<Value> {
    match request["type"].as_str().unwrap_or_default() {
        "register" => vec![
            json!({"type":"welcome","machine_id":request["device_id"],"send_message_id_v1":true}),
        ],
        "list" => vec![
            json!({"type":"list","id":request["id"],"sessions":[{"id":"pi/remote","name":"remote fixture","harness":"pi","machine_id":"other-device","status":"busy","notify_idle":true}]}),
        ],
        _ => vec![],
    }
}

/// Daemon time a stepped relay wait may take: past the 60s read timeout and
/// the reconnect backoff.
const RELAY_WAIT_MS: u64 = 120_000;

fn start_relay(fixture: &mut Fixture, relay: &WireRelay, extra: &str) {
    start_relay_options(fixture, relay, extra, &[]);
}

/// `start_relay` on the test clock (see `Fixture::start_clocked`).
#[allow(dead_code)] // Retained for the remaining clocked relay inventory migrations.
fn start_relay_clocked(fixture: &mut Fixture, relay: &WireRelay, extra: &str) {
    start_relay_options_env(fixture, relay, extra, &[], Fixture::clock_env());
    fixture.wait_session("pi/remote");
}

fn start_relay_options(fixture: &mut Fixture, relay: &WireRelay, extra: &str, args: &[&str]) {
    start_relay_options_env(fixture, relay, extra, args, &[]);
    fixture.wait_session("pi/remote");
}

fn peer_replies(handler: &dyn Fn(&Value) -> Vec<Value>, value: &Value) -> Vec<Value> {
    if value["rpc_reply"] == true {
        return Vec::new();
    }
    let replies = handler(value);
    let replies = if replies.is_empty() && value["type"] == "send" {
        vec![json!({
            "type": "send",
            "id": value["id"].clone(),
            "message_id": value["message_id"].clone(),
            "status": "accepted"
        })]
    } else {
        replies
    };
    replies
        .into_iter()
        .map(|mut reply| {
            let kind = reply["type"].as_str().unwrap_or("");
            if matches!(kind, "send" | "idle_subscribe" | "idle_cancel" | "inbound") {
                if reply["id"].as_str().unwrap_or("").is_empty() {
                    reply["id"] = value["id"].clone();
                }
                reply["rpc_reply"] = json!(true);
            }
            reply
        })
        .collect()
}

fn publish_mesh_frame(tx: &mpsc::Sender<Value>, value: Value) {
    if value["type"] == "send" {
        let mut inbound = value.clone();
        inbound["type"] = json!("inbound");
        if inbound["session_id"].as_str().unwrap_or("").is_empty() {
            inbound["session_id"] = inbound["to"].clone();
        }
        let _ = tx.send(inbound);
    }
    let _ = tx.send(value);
}

fn mesh_message_now_ms(manager_home: &std::path::Path) -> u64 {
    #[cfg(feature = "test-clock")]
    {
        super::common::clock_request(manager_home, json!({"type":"clock_status"}))["now_ms"]
            .as_u64()
            .unwrap()
    }
    #[cfg(not(feature = "test-clock"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }
}

fn mesh_inbound(mut frame: Value, manager_home: &std::path::Path) -> Value {
    if frame["type"] == "deliver" {
        let created_at_ms = mesh_message_now_ms(manager_home);
        json!({
            "type": "send",
            "id": uuid::Uuid::new_v4().to_string(),
            "message_id": frame["message_id"],
            "to": frame["session_id"],
            "body": frame["body"],
            "reply_to": frame["reply_to"],
            "created_at_ms": created_at_ms,
            "expires_at_ms": created_at_ms + 60 * 60 * 1000,
        })
    } else {
        if frame["id"].as_str().unwrap_or("").is_empty() {
            frame["id"] = json!(uuid::Uuid::new_v4().to_string());
        }
        frame
    }
}

pub(super) fn start_relay_options_env(
    fixture: &mut Fixture,
    relay: &WireRelay,
    extra: &str,
    args: &[&str],
    env: &[(&str, &str)],
) {
    let leaf = Fixture::new();
    super::mesh::provision_root(fixture, "rooty");
    super::mesh::join_from(fixture, &leaf, "leaf");
    super::mesh::configure_mesh(
        fixture,
        &format!("{extra}[mesh]\nlisten = '127.0.0.1:0'\n"),
    );
    fixture.spawn_serve(args, env);
    fixture.wait_supervised();
    let addr = super::mesh::wait_listening(fixture);
    let incoming = relay
        .incoming
        .lock()
        .unwrap()
        .take()
        .expect("mesh injector already attached");
    let request_tx = relay.request_tx.clone();
    let stop = relay.stop.clone();
    let manager_home = fixture.root.join("manager");
    let local = super::mesh::local_identity(&leaf);
    let handler = relay.handler.clone();
    thread::spawn(move || {
        let rt = super::mesh::mesh_rt();
        let mut established = super::mesh::dial_on(&rt, local, &addr, 0).unwrap();
        let listed = handler(&json!({"type":"list","id":"fixture-list"}));
        let sessions = listed
            .iter()
            .find(|row| row["type"] == "list")
            .and_then(|row| row.get("sessions").cloned())
            .unwrap_or_else(|| {
                json!([{
                    "id":"pi/remote",
                    "name":"remote fixture",
                    "harness":"pi",
                    "status":"busy",
                    "notify_idle":true
                }])
            });
        rt.block_on(async {
            established
                .send_text(&json!({"type":"snapshot","sessions":sessions}).to_string())
                .await
                .unwrap();
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                while let Ok(Ok(text)) =
                    tokio::time::timeout(Duration::from_millis(1), established.read_text()).await
                {
                    if let Ok(value) = serde_json::from_str::<Value>(&text) {
                        let replies = peer_replies(handler.as_ref(), &value);
                        for reply in replies {
                            if established.send_text(&reply.to_string()).await.is_err() {
                                return;
                            }
                        }
                        publish_mesh_frame(&request_tx, value);
                    }
                }
                let Ok(frame) = incoming.try_recv() else {
                    match tokio::time::timeout(Duration::from_millis(20), established.read_text())
                        .await
                    {
                        Ok(Ok(text)) => {
                            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                                let replies = peer_replies(handler.as_ref(), &value);
                                for reply in replies {
                                    if established.send_text(&reply.to_string()).await.is_err() {
                                        return;
                                    }
                                }
                                publish_mesh_frame(&request_tx, value);
                            }
                        }
                        Ok(Err(_)) => return,
                        Err(_) => {}
                    }
                    continue;
                };
                let text = mesh_inbound(frame, &manager_home).to_string();
                if established.send_text(&text).await.is_err() {
                    return;
                }
            }
        });
        drop(leaf);
    });
}

#[test]
fn mcp_list_sessions_and_relay_snapshot_omit_internal_fields() {
    let relay = WireRelay::new(relay_basics);
    let mut fixture = stable_fixture();
    let address = vacant_address();
    let listen = address.to_string();
    start_relay_options(
        &mut fixture,
        &relay,
        "",
        &["--mcp-listen", &listen, "--mcp-token", "fixture-secret"],
    );
    let mut plugin = fixture.connect();
    plugin.ok(json!({"op":"register","session":{"id":"leaky","name":"leaky","cwd":"/fixture/leaky","pid":std::process::id(),"status":"busy","_socket":"/private/socket","_generation":"g1","caps":["read_receipts"]}}));
    let leaked = |row: &Value| {
        row.as_object()
            .unwrap()
            .keys()
            .any(|key| key.starts_with('_') || key == "pid")
    };
    let sessions = tool(address, "fixture-secret", "list_sessions", json!({}));
    let listed = sessions
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "pi/leaky")
        .expect("registered session listed over MCP");
    assert!(
        !leaked(listed),
        "MCP list_sessions leaked internals: {listed}"
    );
    assert_eq!(listed["cwd"], "/fixture/leaky");
    let deadline = Instant::now() + TIMEOUT;
    let published = loop {
        let snapshot = relay.request_stepping(&fixture, "snapshot");
        if let Some(row) = snapshot["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|row| row["id"] == "pi/leaky")
        {
            break row.clone();
        }
        assert!(
            Instant::now() < deadline,
            "snapshot never published pi/leaky"
        );
    };
    assert!(
        !leaked(&published),
        "relay snapshot leaked internals: {published}"
    );
    assert_eq!(published["cwd"], "/fixture/leaky");
}
