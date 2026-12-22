use super::liveness::{self, Liveness};
use super::{config::Config, str_field, Shared};
use hmac::{Hmac, Mac};
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full, Limited, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::http::{HeaderMap, Method, Request, Response};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{json, Value};
use sha2::Sha256;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};
use std::{convert::Infallible, sync::Arc};

const MODERN: &str = "2026-07-28";
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPS: &str = "io.modelcontextprotocol/clientCapabilities";
const META_INFO: &str = "io.modelcontextprotocol/clientInfo";
const VERSIONS: [&str; 5] = [
    MODERN,
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];
// The experimental session-lifecycle tools, named once so a rename is one edit.
const START_SESSION: &str = "start_session";
const SESSION_STATUS: &str = "session_status";
const STOP_SESSION: &str = "stop_session";
// Nothing larger than one relay frame can be delivered remotely.
const MAX_BODY: usize = super::frame::MAX_FRAME;
type Body = UnsyncBoxBody<Bytes, Infallible>;
type Reply = Response<Body>;

pub async fn start(
    rt: Shared,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> Result<tokio::task::JoinHandle<()>, String> {
    let listener = tokio::net::TcpListener::bind(&rt.cfg.mcp_listen)
        .await
        .map_err(|e| e.to_string())?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    if rt.cfg.mcp_token.trim().is_empty() {
        return Err("refusing unauthenticated MCP; no bearer token configured".into());
    }
    if !address.ip().is_loopback() && !rt.cfg.mcp_allow_non_loopback {
        return Err(format!(
            "refusing plain-HTTP MCP on non-loopback address {address}; set mcp_allow_non_loopback"
        ));
    }
    *rt.mcp_url.lock().unwrap() = format!("http://{address}/mcp");
    eprintln!("intercom MCP http://{address}/mcp");
    Ok(tokio::spawn(async move {
        let permits = Arc::new(tokio::sync::Semaphore::new(128));
        let throttle = Arc::new(AuthThrottle::default());
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                _ = connections.join_next(), if !connections.is_empty() => {},
                accepted = listener.accept() => {
                    let Ok((stream, peer)) = accepted else { continue };
                    let Ok(permit) = permits.clone().try_acquire_owned() else { continue };
                    let Ok(local) = stream.local_addr() else { continue };
                    let rt = rt.clone();
                    let throttle = throttle.clone();
                    connections.spawn(async move {
                        let _permit = permit;
                        let service = service_fn(move |req| {
                            let rt = rt.clone();
                            let throttle = throttle.clone();
                            async move {
                                let reply = handle(rt, &throttle, local, peer.ip(), req).await;
                                Ok::<_, Infallible>(reply)
                            }
                        });
                        // Hyper owns HTTP framing, duplicate Content-Length validation,
                        // chunked decoding and persistent-connection request boundaries.
                        let _ = http1::Builder::new()
                            .timer(TokioTimer::new())
                            .header_read_timeout(Duration::from_secs(5))
                            .max_headers(100)
                            .max_buf_size(32 * 1024)
                            .serve_connection(TokioIo::new(stream), service)
                            .await;
                    });
                }
            }
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    }))
}

fn response(status: u16, kind: &'static str, body: impl Into<Bytes>) -> Reply {
    Response::builder()
        .status(status)
        .header("content-type", kind)
        .header("cache-control", "no-cache, no-transform")
        .body(Full::new(body.into()).boxed_unsync())
        .unwrap()
}
fn text(status: u16, message: impl Into<String>) -> Reply {
    response(
        status,
        "text/plain; charset=utf-8",
        format!("{}\n", message.into()),
    )
}
fn rpc_error(id: Value, code: i64, message: impl Into<String>, data: Option<Value>) -> Value {
    let mut error = json!({"code":code,"message":message.into()});
    if let Some(data) = data {
        error["data"] = data;
    }
    json!({"jsonrpc":"2.0","id":id,"error":error})
}
fn json_reply(status: u16, value: Value) -> Reply {
    response(status, "application/json", value.to_string())
}
fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    // Go Header.Get returns the first field, never a last-wins merge.
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}
fn supported_protocol(version: &str) -> bool {
    VERSIONS.contains(&version)
}
fn bearer_ok(got: &str, want: &str) -> bool {
    let Some(prefix) = got.get(..7) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case("Bearer ") {
        return false;
    }
    let got = got[7..].trim();
    if got.len() != want.len() {
        return false;
    }
    // Mac::verify_slice compares the fixed-size authentication tags in constant
    // time, without bringing in a second crypto comparison dependency.
    let mut expected = Hmac::<Sha256>::new_from_slice(b"intercom bearer comparison").unwrap();
    expected.update(want.as_bytes());
    let mut actual = Hmac::<Sha256>::new_from_slice(b"intercom bearer comparison").unwrap();
    actual.update(got.as_bytes());
    actual
        .verify_slice(&expected.finalize().into_bytes())
        .is_ok()
}
fn origin_allowed(origin: &str) -> bool {
    origin.is_empty()
        || reqwest::Url::parse(origin).is_ok_and(|url| {
            matches!(
                url.host_str(),
                Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
            )
        })
}
fn localhost_host(host: &str) -> bool {
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.split_once(']').map(|p| p.0))
        .unwrap_or_else(|| host.split(':').next().unwrap_or(""));
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}
fn accepts(headers: &HeaderMap) -> bool {
    let mut json = false;
    let mut sse = false;
    for value in headers.get_all("accept") {
        if let Ok(value) = value.to_str() {
            for media in value.split(',') {
                match media
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "application/json" | "application/*" => json = true,
                    "text/event-stream" | "text/*" => sse = true,
                    "*/*" => {
                        json = true;
                        sse = true;
                    }
                    _ => {}
                }
            }
        }
    }
    json && sse
}

const FREE_AUTH_FAILURES: u32 = 5;
const MAX_AUTH_LOCKOUT: Duration = Duration::from_secs(60);
const AUTH_FAILURE_MEMORY: Duration = Duration::from_secs(600);
const AUTH_FAILURE_PEERS: usize = 4096;
/// Per-peer failed-bearer backoff: after a few wrong tokens a peer is refused
/// without a token check for a doubling interval, capped at a minute. Loopback
/// peers share one address across local users, so throttling them would let
/// one user lock out another's clients; a 256-bit token needs no throttle there.
#[derive(Default)]
struct AuthThrottle {
    failures: std::sync::Mutex<std::collections::HashMap<IpAddr, (u32, Instant)>>,
}
impl AuthThrottle {
    fn lockout(failures: u32) -> Duration {
        if failures < FREE_AUTH_FAILURES {
            return Duration::ZERO;
        }
        Duration::from_secs(1u64 << (failures - FREE_AUTH_FAILURES).min(6)).min(MAX_AUTH_LOCKOUT)
    }
    fn retry_after(&self, peer: IpAddr, now: Instant) -> Option<Duration> {
        if peer.to_canonical().is_loopback() {
            return None;
        }
        let failures = self.failures.lock().unwrap();
        let (count, last) = failures.get(&peer)?;
        let until = *last + Self::lockout(*count);
        (until > now).then(|| until - now)
    }
    fn failed(&self, peer: IpAddr, now: Instant) {
        if peer.to_canonical().is_loopback() {
            return;
        }
        let mut failures = self.failures.lock().unwrap();
        if failures.len() >= AUTH_FAILURE_PEERS && !failures.contains_key(&peer) {
            failures
                .retain(|_, (_, last)| now.saturating_duration_since(*last) < AUTH_FAILURE_MEMORY);
            // Still full of fresh sources: evict the stalest rather than grow.
            if failures.len() >= AUTH_FAILURE_PEERS {
                if let Some(stalest) = failures
                    .iter()
                    .min_by_key(|(_, (_, last))| *last)
                    .map(|(ip, _)| *ip)
                {
                    failures.remove(&stalest);
                }
            }
        }
        let entry = failures.entry(peer).or_insert((0, now));
        if now.saturating_duration_since(entry.1) >= AUTH_FAILURE_MEMORY {
            entry.0 = 0;
        }
        *entry = (entry.0.saturating_add(1), now);
    }
    fn succeeded(&self, peer: IpAddr) {
        self.failures.lock().unwrap().remove(&peer);
    }
}

async fn handle(
    rt: Shared,
    throttle: &AuthThrottle,
    local: SocketAddr,
    peer: IpAddr,
    req: Request<Incoming>,
) -> Reply {
    if req.uri().path() != "/mcp" && !req.uri().path().starts_with("/mcp/") {
        return text(404, "404 page not found");
    }
    if let Some(wait) = throttle.retry_after(peer, Instant::now()) {
        let mut reply = text(429, "too many failed authorization attempts");
        let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
        reply
            .headers_mut()
            .insert("retry-after", seconds.to_string().parse().unwrap());
        return reply;
    }
    if !bearer_ok(
        header(req.headers(), "authorization"),
        rt.cfg.mcp_token.trim(),
    ) {
        throttle.failed(peer, Instant::now());
        return json_reply(401, rpc_error(Value::Null, -32000, "unauthorized", None));
    }
    throttle.succeeded(peer);
    if !origin_allowed(header(req.headers(), "origin")) {
        return text(403, "forbidden origin");
    }
    if local.ip().is_loopback() && !localhost_host(header(req.headers(), "host")) {
        return text(403, "Forbidden: invalid Host header");
    }
    if req.method() != Method::POST {
        let mut reply = text(405, "Method Not Allowed");
        reply.headers_mut().insert("allow", "POST".parse().unwrap());
        return reply;
    }
    let (parts, body) = req.into_parts();
    let headers = &parts.headers;
    let raw = match tokio::time::timeout(
        Duration::from_secs(30),
        Limited::new(body, MAX_BODY).collect(),
    )
    .await
    {
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(error)) => {
            let oversized = error.is::<http_body_util::LengthLimitError>();
            let mut reply = text(
                if oversized { 413 } else { 400 },
                if oversized {
                    format!("request body exceeds {MAX_BODY} bytes")
                } else {
                    "failed to read body".into()
                },
            );
            reply
                .headers_mut()
                .insert("connection", "close".parse().unwrap());
            return reply;
        }
        Err(_) => {
            let mut reply = text(408, "request body timeout");
            reply
                .headers_mut()
                .insert("connection", "close".parse().unwrap());
            return reply;
        }
    };
    let version_header = header(headers, "mcp-protocol-version");
    let parsed = serde_json::from_slice::<Value>(&raw);
    let id = parsed
        .as_ref()
        .ok()
        .and_then(|v| v.get("id"))
        .cloned()
        .unwrap_or(Value::Null);
    // The Go wrapper intercepts unsupported versions before the SDK's
    // content negotiation and request parsing.
    if !version_header.is_empty() && !supported_protocol(version_header) {
        return json_reply(
            400,
            rpc_error(
                id,
                -32022,
                format!("protocol version {version_header:?} is not supported by this server"),
                Some(json!({"supported":VERSIONS,"requested":version_header})),
            ),
        );
    }
    if !header(headers, "content-type")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("application/json")
    {
        return text(415, "Content-Type must be 'application/json'");
    }
    if !accepts(headers) {
        return text(
            400,
            "Accept must contain both 'application/json' and 'text/event-stream'",
        );
    }
    if headers.contains_key("last-event-id") {
        return text(400, "can't send Last-Event-ID for POST request");
    }
    let value = match parsed {
        Ok(value) => value,
        Err(_) => return text(400, "malformed payload: invalid JSON"),
    };
    let version = if version_header.is_empty() {
        "2025-03-26"
    } else {
        version_header
    };
    let batch = value.is_array();
    if batch && version >= "2025-06-18" {
        return text(
            400,
            "JSON-RPC batching is not supported in 2025-06-18 and later",
        );
    }
    let messages: Vec<&Value> = if let Some(array) = value.as_array() {
        if array.is_empty() {
            return text(400, "empty JSON-RPC batch");
        }
        array.iter().collect()
    } else {
        vec![&value]
    };
    let mut ids = std::collections::HashSet::new();
    for message in &messages {
        if let Err(reply) = preflight(message, version, headers, !batch) {
            return reply;
        }
        if message.get("method").is_some()
            && !message["id"].is_null()
            && !ids.insert(message["id"].to_string())
        {
            return json_reply(
                400,
                rpc_error(
                    message["id"].clone(),
                    -32600,
                    "duplicate in-flight request ID",
                    None,
                ),
            );
        }
    }
    if !batch && str_field(&value, "method") == "subscriptions/listen" {
        return listen(rt, &value, version >= MODERN);
    }
    let mut replies = Vec::new();
    let mut status = 200;
    for message in messages {
        if message.get("method").is_none() || message["id"].is_null() {
            continue;
        }
        let reply = rpc(&rt, message, version >= MODERN).await;
        let code = reply["error"]["code"].as_i64().unwrap_or(0);
        if code == -32601 {
            status = 404;
        } else if version >= MODERN && matches!(code, -32602 | -32021 | -32022) {
            status = 400;
        }
        replies.push(reply);
    }
    if replies.is_empty() {
        return response(202, "application/json", Bytes::new());
    }
    // JSON responses are a standard Streamable HTTP response shape. Unlike
    // SSE, they allow the Go wrapper's method-not-found status correction.
    json_reply(
        status,
        if batch {
            json!(replies)
        } else {
            replies.remove(0)
        },
    )
}

#[allow(clippy::result_large_err)]
fn preflight(req: &Value, version: &str, headers: &HeaderMap, single: bool) -> Result<(), Reply> {
    if !req.is_object()
        || str_field(req, "jsonrpc") != "2.0"
        || req
            .get("id")
            .is_some_and(|id| !id.is_null() && !id.is_string() && id.as_i64().is_none())
    {
        return Err(text(400, "malformed JSON-RPC message"));
    }
    let Some(method) = req.get("method") else {
        if req.get("id").is_none() || (req.get("result").is_some() == req.get("error").is_some()) {
            return Err(text(400, "malformed JSON-RPC response"));
        }
        return Ok(());
    };
    let Some(method) = method.as_str() else {
        return Err(text(400, "invalid JSON-RPC method"));
    };
    let call = !req["id"].is_null();
    let (notification, required_params) = match method {
        "initialize"
        | "tools/call"
        | "prompts/get"
        | "resources/read"
        | "logging/setLevel"
        | "resources/subscribe"
        | "resources/unsubscribe"
        | "subscriptions/listen" => (false, true),
        "ping"
        | "tools/list"
        | "server/discover"
        | "prompts/list"
        | "resources/list"
        | "resources/templates/list" => (false, false),
        "notifications/initialized"
        | "notifications/cancelled"
        | "notifications/roots/list_changed" => (true, false),
        "notifications/progress" => (true, true),
        _ => {
            return Err(if version >= MODERN && call {
                json_reply(
                    404,
                    rpc_error(
                        req["id"].clone(),
                        -32601,
                        format!("method not found: {method:?} unsupported"),
                        None,
                    ),
                )
            } else {
                text(400, format!("method not found: {method:?} unsupported"))
            })
        }
    };
    if notification == call {
        return Err(text(400, "unexpected or missing JSON-RPC id"));
    }
    if required_params && req.get("params").is_none() {
        return Err(text(400, "missing required params"));
    }
    let meta_version = str_field(&req["params"]["_meta"], META_VERSION);
    if (call && version >= MODERN) || !meta_version.is_empty() {
        let header_version = header(headers, "mcp-protocol-version");
        let (code, error) = if header_version.is_empty() {
            (-32020, format!("MCP-Protocol-Version header is required for requests carrying {META_VERSION:?}"))
        } else if meta_version.is_empty() {
            (
                -32602,
                format!("missing or invalid _meta field {META_VERSION:?}"),
            )
        } else if header_version != meta_version {
            (-32020, format!("MCP-Protocol-Version header {header_version:?} does not match request {META_VERSION} {meta_version:?}"))
        } else {
            (0, String::new())
        };
        if code != 0 {
            return Err(json_reply(
                400,
                rpc_error(req["id"].clone(), code, error, None),
            ));
        }
    }
    if single && version >= MODERN {
        let method_header = header(headers, "mcp-method");
        if method_header.is_empty() || method_header != method {
            return Err(json_reply(
                400,
                rpc_error(
                    req["id"].clone(),
                    -32020,
                    "missing or mismatched Mcp-Method header",
                    None,
                ),
            ));
        }
        if matches!(method, "tools/call" | "prompts/get" | "resources/read") {
            let name = str_field(
                &req["params"],
                if method == "resources/read" {
                    "uri"
                } else {
                    "name"
                },
            );
            let name_header = header(headers, "mcp-name");
            if name_header.is_empty() || name_header != name {
                return Err(json_reply(
                    400,
                    rpc_error(
                        req["id"].clone(),
                        -32020,
                        "missing or mismatched Mcp-Name header",
                        None,
                    ),
                ));
            }
        }
        // These tools have no x-mcp-header annotations. Extra Mcp-Param-*
        // fields therefore have no defined bindings and are ignored by Go.
    }
    Ok(())
}

fn server_info() -> Value {
    json!({"name":"pi-famulus","version":"0.1.0"})
}
fn capabilities() -> Value {
    json!({"logging":{},"tools":{"listChanged":true}})
}
fn modern_result(result: &mut Value) {
    result["_meta"]["io.modelcontextprotocol/serverInfo"] = server_info();
    result["resultType"] = json!("complete");
}
fn invalid_params(req: &Value, message: impl Into<String>) -> Value {
    rpc_error(req["id"].clone(), -32602, message, None)
}
async fn rpc(rt: &Shared, req: &Value, modern: bool) -> Value {
    let method = str_field(req, "method");
    let params = &req["params"];
    let meta = &params["_meta"];
    if modern {
        if !meta[META_CAPS].is_object() {
            return invalid_params(req, format!("missing or invalid _meta field {META_CAPS:?}"));
        }
        if !meta[META_INFO].is_null() && !meta[META_INFO].is_object() {
            return invalid_params(req, format!("invalid _meta field {META_INFO:?}"));
        }
        if matches!(
            method,
            "initialize"
                | "ping"
                | "logging/setLevel"
                | "resources/subscribe"
                | "resources/unsubscribe"
        ) {
            return rpc_error(
                req["id"].clone(),
                -32601,
                format!("{method:?} is not supported in the new protocol"),
                None,
            );
        }
    }
    if !params.is_null() && !params.is_object() {
        return invalid_params(req, "params must be an object");
    }
    let mut result = match method {
        "initialize" => {
            if !params.is_object() {
                return invalid_params(req, "missing required params");
            }
            if params
                .get("protocolVersion")
                .is_some_and(|v| !v.is_string())
                || params
                    .get("clientInfo")
                    .is_some_and(|v| !v.is_null() && !v.is_object())
                || params
                    .get("capabilities")
                    .is_some_and(|v| !v.is_null() && !v.is_object())
            {
                return invalid_params(req, "invalid initialize parameters");
            }
            let requested = str_field(params, "protocolVersion");
            json!({"protocolVersion":if supported_protocol(requested) && requested < MODERN {requested}else{"2025-11-25"},
                "capabilities":capabilities(),"serverInfo":server_info()})
        }
        "server/discover" => {
            if !modern {
                return rpc_error(
                    req["id"].clone(),
                    -32601,
                    "server/discover is only supported in protocol version >= 2026-07-28",
                    None,
                );
            }
            json!({"supportedVersions":VERSIONS,"capabilities":capabilities(),"ttlMs":0,"cacheScope":"public"})
        }
        "ping" => json!({}),
        "tools/list" | "prompts/list" | "resources/list" | "resources/templates/list" => {
            if params.get("cursor").is_some_and(|v| !v.is_string()) {
                return invalid_params(req, "cursor must be a string");
            }
            if !str_field(params, "cursor").is_empty() {
                return invalid_params(req, "invalid cursor");
            }
            match method {
                "tools/list" => json!({"tools":tools(),"ttlMs":0,"cacheScope":"public"}),
                "prompts/list" => json!({"prompts":[],"ttlMs":0,"cacheScope":"public"}),
                "resources/list" => json!({"resources":[],"ttlMs":0,"cacheScope":"public"}),
                _ => json!({"resourceTemplates":[],"ttlMs":0,"cacheScope":"public"}),
            }
        }
        "tools/call" => {
            let name = str_field(params, "name");
            if !params["name"].is_string() {
                return invalid_params(req, "name must be a string");
            }
            let Some(tool) = tools().into_iter().find(|tool| tool["name"] == name) else {
                return invalid_params(req, format!("unknown tool {name:?}"));
            };
            let empty = json!({});
            let args = params.get("arguments").unwrap_or(&empty);
            if let Err(error) = validate_arguments(&tool, args) {
                return tool_response(req, Err(error), modern);
            }
            return tool_response(req, call_tool(rt, name, args).await, modern);
        }
        "prompts/get" => {
            return invalid_params(
                req,
                format!("unknown prompt {:?}", str_field(params, "name")),
            )
        }
        "resources/read" => {
            return rpc_error(
                req["id"].clone(),
                -32002,
                format!("resource not found: {:?}", str_field(params, "uri")),
                None,
            )
        }
        "resources/subscribe" | "resources/unsubscribe" => {
            return rpc_error(
                req["id"].clone(),
                -32601,
                "server does not support resource subscriptions",
                None,
            )
        }
        "logging/setLevel" => {
            if ![
                "debug",
                "info",
                "notice",
                "warning",
                "error",
                "critical",
                "alert",
                "emergency",
            ]
            .contains(&str_field(params, "level"))
            {
                return invalid_params(req, "invalid log level");
            }
            json!({})
        }
        _ => return rpc_error(req["id"].clone(), -32601, "method not found", None),
    };
    if modern {
        modern_result(&mut result);
    }
    json!({"jsonrpc":"2.0","id":req["id"],"result":result})
}

fn validate_arguments(tool: &Value, args: &Value) -> Result<(), String> {
    let Some(args) = args.as_object() else {
        return Err("validating arguments: expected object".into());
    };
    let schema = &tool["inputSchema"];
    for field in schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if !args.contains_key(field) {
            return Err(format!(
                "validating arguments: missing required property {field:?}"
            ));
        }
    }
    let properties = schema["properties"].as_object().unwrap();
    for (key, value) in args {
        if !properties.contains_key(key) {
            return Err(format!(
                "validating arguments: additional property {key:?} is not allowed"
            ));
        }
        if !value.is_string() {
            return Err(format!(
                "validating arguments: property {key:?} must be a string"
            ));
        }
    }
    Ok(())
}
fn tool_response(req: &Value, result: Result<Value, String>, modern: bool) -> Value {
    let mut result = match result {
        Ok(value) => {
            let failed = !str_field(&value, "messageId").is_empty()
                && matches!(str_field(&value, "status"), "unknown" | "unavailable")
                && !str_field(&value, "error").is_empty();
            let mut result = json!({"content":[{"type":"text","text":value.to_string()}]});
            if failed {
                result["isError"] = json!(true);
            }
            result
        }
        Err(error) => json!({"isError":true,"content":[{"type":"text","text":error}]}),
    };
    if modern {
        modern_result(&mut result);
    }
    json!({"jsonrpc":"2.0","id":req["id"],"result":result})
}

async fn resolve_to(rt: &Shared, to: &str) -> Result<String, String> {
    let to = to.trim();
    if to.is_empty() {
        return Err("to required".into());
    }
    if to.contains('/') {
        return Ok(to.into());
    }
    let rows = rt.directory_with_routes().await.0;
    let row = find_row(&rows, to)?;
    let id = str_field(row, "id");
    if super::remote_target(row, &rt.machine) {
        Ok(format!("{id}@{}", str_field(row, "machine_id")))
    } else {
        Ok(id.into())
    }
}
/// Match an exact ID, or an exact name for non-plaintext sessions.
fn find_row<'a>(rows: &'a [Value], to: &str) -> Result<&'a Value, String> {
    let matches: Vec<_> = rows
        .iter()
        .filter(|row| {
            str_field(row, "id") == to
                || (!super::plaintext_target(row) && str_field(row, "name") == to)
        })
        .collect();
    match matches.as_slice() {
        [] => Err(format!("unknown session {to:?}")),
        [row] => Ok(row),
        _ => Err(format!("session {to:?} is ambiguous")),
    }
}
/// What this daemon can tell about a listed row's process, and the
/// `(pid, recorded start)` it vouches for.
async fn row_liveness(rt: &Shared, row: &Value) -> (Liveness, Option<(u32, String)>) {
    let manager_port = {
        let state = rt.state.lock().unwrap();
        state
            .sessions
            .get(str_field(row, "id"))
            .is_some_and(|session| state.port_conns.contains(&session.owner))
    };
    let process = liveness::vouched_process(row, &rt.machine, manager_port);
    let state = match process.clone() {
        Some((pid, start)) => probe(pid, start).await,
        None => Liveness::Unknown,
    };
    (state, process)
}
async fn probe(pid: u32, start: String) -> Liveness {
    tokio::task::spawn_blocking(move || liveness::probe(pid, &start))
        .await
        .unwrap_or(Liveness::Unknown)
}
/// `session_status`: what this daemon can tell about a session's process.
/// It changes nothing outside this daemon's own record of the sessions it
/// created. A session this daemon did not create must name a listed row: one
/// whose row is gone is unknown, not exited.
async fn session_status(rt: &Shared, session: &str) -> Result<Value, String> {
    let session = session.trim();
    if session.is_empty() {
        return Err("session required".into());
    }
    let rows = rt.directory().await;
    if let Some(index) = find_created(rt, &rows, session)? {
        return Ok(created_status(rt, &rows, index).await);
    }
    let row = find_row(&rows, session)?;
    let id = str_field(row, "id");
    let (state, process) = row_liveness(rt, row).await;
    let mut result = json!({"id":id,"name":str_field(row,"name"),"harness":str_field(row,"harness"),
        "state":state.as_str(),"advisory_status":str_field(row,"status")});
    if let Some((pid, _)) = process {
        result["pid"] = json!(pid);
    }
    if !str_field(row, "herdr_pane_id").is_empty() {
        result["herdr_pane_id"] = row["herdr_pane_id"].clone();
    }
    Ok(result)
}

/// How long `start_session` waits for the agent to register (herdr's
/// `start_agent` deadline). Past it, a pane with no agent means it never ran,
/// and an agent the record cannot identify is not taken for it.
const START_DEADLINE: Duration = Duration::from_secs(10);
/// How long a stop waits for a known pid to die once its pane is closed.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// How long a stop waits for herdr to identify the agent in the session's
/// pane while the session's pi (its known pid) holds that pane's foreground.
/// start_session returns on pi's registration with this daemon, and herdr
/// identifies the pi only once the pi reports to herdr. With herdr 0.9.5 and
/// pi 1.5.2, in 1 of 105 starts herdr identified it after start_session
/// returned (0.23s after; 3.9s after the call, the longest seen); a stop in
/// that gap found no agent in the pane and was refused.
const IDENTIFY_WAIT: Duration = Duration::from_secs(5);

/// A pi session `start_session` created through herdr on this daemon, kept so
/// `session_status` and `stop_session` can follow it before it registers and
/// after its row is gone. States change only when a tool call looks at the
/// record.
///
/// Its identity is the session ids herdr reported for the pi in its pane when
/// it was created, plus the intercom id it registered under; never the pane
/// id alone, which outlives the agent and can host anyone's next one.
///
/// It reads `exited` on evidence judged afresh each time: when a pid is
/// known, that pid dead or reused; without one, its pane gone, or hosting no
/// agent and no foreground process once it registered or the start deadline
/// passed. Only a stop that completed and left no known pid running makes it
/// `exited` for good. A row's presence or absence alone proves nothing.
// deferred: an identity for an agent herdr had not identified when start_session returned and
// that did not register within the start deadline | impact: it reads `unknown` and stop_session
// refuses it (stop it in herdr) | trigger: herdr's `agent.start` result carries the session id
// deferred: keeping records across a daemon restart, handover upgrade or bridge restart (each
// builds a fresh `State`) | impact: after one, stop_session refuses the sessions this daemon
// started (stop them with `session rm` or in herdr) and session_status answers for them as for
// any other session | trigger: MCP clients need to stop sessions across daemon upgrades
// deferred: recording which MCP caller created a session | impact: any holder of the MCP
// bearer token can stop a session another holder started here | trigger: MCP clients present
// per-caller credentials
// deferred: stopping created sessions when their creator goes away | impact: a session outlives
// the MCP client that started it until someone stops it | trigger: the daemon can observe an
// MCP client's lifetime
// deferred: expiring records | impact: one small record per start_session is kept for the
// daemon's lifetime (unbounded memory under automated starts) | trigger: daemons that serve
// thousands of start_session calls between restarts
#[derive(Clone)]
pub(super) struct CreatedSession {
    pane: String,
    /// The intercom id, once its registration was seen.
    id: String,
    /// The session ids herdr reported for the pi in its pane at creation.
    ident: Vec<String>,
    name: String,
    created: Instant,
    /// The pid of the session's current process, from its registration
    /// (adopted again whenever a registration vouches for another), and its
    /// recorded start time ("" when none is available).
    pid: Option<(u32, String)>,
    /// A stop completed and left no known pid running: final.
    exited: bool,
    /// Its pane was closed by a stop or seen gone: the id may since name a
    /// pane someone else opened, so nothing acts on it again.
    pane_done: bool,
    /// A stop is under way; another stop does not dispatch again.
    stopping: bool,
}

impl CreatedSession {
    /// Every id that identifies this session's agent.
    fn ids(&self) -> Vec<String> {
        let mut ids = self.ident.clone();
        if !self.id.is_empty() && !ids.contains(&self.id) {
            ids.push(self.id.clone());
        }
        ids
    }
    /// Whether `row` is this session's registration: a local pi row with its
    /// known id or, before it registered, one that claims its pane and is
    /// identified as its agent (with no identity yet, only within the start
    /// deadline).
    fn registration(&self, row: &Value, machine: &str) -> bool {
        let owner = str_field(row, "machine_id");
        if !(owner.is_empty() || owner == machine) || str_field(row, "harness") != "pi" {
            return false;
        }
        let id = str_field(row, "id");
        if !self.id.is_empty() {
            return self.id == id;
        }
        !self.exited
            && id != self.pane
            && str_field(row, "herdr_pane_id") == self.pane
            && if self.ident.is_empty() {
                self.created.elapsed() < START_DEADLINE
            } else {
                self.ident.iter().any(|known| known == id)
            }
    }
}

/// The record `handle` names: by its pane id or intercom id; by the name it
/// was started under, which stays a handle after its row is gone unless it
/// is ambiguous (several records carry it, or a live row of another session
/// does); or through the directory row `handle` resolves to, when that row is
/// the recorded session's registration.
fn find_created(rt: &Shared, rows: &[Value], handle: &str) -> Result<Option<usize>, String> {
    let state = rt.state.lock().unwrap();
    let created = &state.created;
    if let Some(index) = created
        .iter()
        .rposition(|c| c.pane == handle || (!c.id.is_empty() && c.id == handle))
    {
        return Ok(Some(index));
    }
    let named: Vec<usize> = (0..created.len())
        .filter(|&i| created[i].name == handle)
        .collect();
    match named.as_slice() {
        [] => {}
        [index] => {
            let c = &created[*index];
            if rows
                .iter()
                .any(|row| str_field(row, "name") == handle && !c.registration(row, &rt.machine))
            {
                return Err(format!(
                    "session name {handle:?} is ambiguous: another session carries it too; use the session id or pane id"
                ));
            }
            return Ok(Some(*index));
        }
        _ => {
            return Err(format!(
                "session name {handle:?} is ambiguous: several sessions started here carry it; use the session id or pane id"
            ))
        }
    }
    Ok(find_row(rows, handle).ok().and_then(|row| {
        created
            .iter()
            .rposition(|c| c.registration(row, &rt.machine))
    }))
}

/// The state of the recorded session `index`, learning its intercom id and
/// current pid from its registration, and recording a terminal `exited`
/// only on evidence (see [`CreatedSession`]).
async fn created_status(rt: &Shared, rows: &[Value], index: usize) -> Value {
    use super::herdr::PaneView;
    let mut c = rt.state.lock().unwrap().created[index].clone();
    if !c.exited && c.id.is_empty() {
        if let Some(row) = rows.iter().find(|row| c.registration(row, &rt.machine)) {
            c.id = str_field(row, "id").into();
        }
    }
    let row = rows
        .iter()
        .find(|row| !c.id.is_empty() && c.registration(row, &rt.machine));
    let mut result = json!({"name":c.name,"harness":"pi","host":"herdr","pane_id":c.pane});
    let state = if c.exited {
        "exited"
    } else {
        let liveness = match row {
            Some(row) => {
                result["advisory_status"] = row["status"].clone();
                let (liveness, vouched) = row_liveness(rt, row).await;
                if vouched.is_some() {
                    c.pid = vouched;
                }
                liveness
            }
            None => match c.pid.clone() {
                Some((pid, start)) => probe(pid, start).await,
                None => Liveness::Unknown,
            },
        };
        match liveness {
            Liveness::Exited => "exited",
            Liveness::Alive => {
                if row.is_none() {
                    // Running, but its registration is currently absent: not
                    // reachable over messaging until it registers again.
                    result["advisory_status"] = json!("unregistered");
                }
                "alive"
            }
            // No process to judge by (a registration's presence is no
            // liveness): only herdr's view of the pane can tell.
            Liveness::Unknown => {
                let registered = !c.id.is_empty();
                let fresh = c.created.elapsed() < START_DEADLINE;
                let view = if c.pane_done {
                    // Closed by a stop or seen gone: that id is no longer its pane.
                    Ok(PaneView::Gone)
                } else {
                    super::herdr::view_pane(&c.pane, &c.ids()).await
                };
                match view {
                    Ok(PaneView::Gone) => {
                        c.pane_done = true;
                        "exited"
                    }
                    // No agent but a foreground process: maybe our pi before
                    // herdr detects it, maybe the user's work; not an exit.
                    Ok(PaneView::Vacant) if super::herdr::pane_busy(&c.pane).await => {
                        if !registered && fresh {
                            "starting"
                        } else {
                            "unknown"
                        }
                    }
                    Ok(PaneView::Vacant) if registered || !fresh => "exited",
                    Ok(PaneView::Vacant) => "starting",
                    Ok(PaneView::Ours) if registered => {
                        if row.is_none() {
                            result["advisory_status"] = json!("unregistered");
                        }
                        "alive"
                    }
                    Ok(PaneView::Ours) => "starting",
                    // Not identified yet, while it may still be starting.
                    Ok(PaneView::Unidentified) if !registered && fresh => "starting",
                    Ok(PaneView::Foreign) if !registered && fresh && c.ident.is_empty() => {
                        "starting"
                    }
                    // Another agent, or one that cannot be told apart from it.
                    Ok(_) => "unknown",
                    Err(_) if registered => "unknown",
                    Err(_) => "starting",
                }
            }
        }
    };
    if let Some((pid, _)) = &c.pid {
        result["pid"] = json!(pid);
    }
    {
        let mut state_lock = rt.state.lock().unwrap();
        let r = &mut state_lock.created[index];
        if r.id.is_empty() {
            r.id = c.id.clone();
        }
        if c.pid.is_some() {
            r.pid = c.pid;
        }
        // `exited` is recorded only by a completed stop: any other exit
        // evidence is judged again on each look (pi may resume).
        r.pane_done |= c.pane_done;
    }
    if !c.id.is_empty() {
        result["id"] = json!(c.id);
    }
    result["state"] = json!(state);
    result
}

/// The longest name herdr accepts for an agent.
const MAX_SESSION_NAME: usize = 32;
/// A name `start_session` gives the agent: what herdr 0.9.5 accepts as an
/// agent name, which it states as "agent name must start with a lowercase
/// letter and contain only lowercase letters, digits, '-' or '_' (1-32
/// characters)". herdr refuses anything else with `invalid_agent_name`,
/// but only after the pane is open. (A name therefore never starts with
/// `-`, so pi cannot take it for a flag.)
fn check_session_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("name required".into());
    }
    let mut chars = name.chars();
    let starts_lowercase = chars.next().is_some_and(|c| c.is_ascii_lowercase());
    if !starts_lowercase
        || name.len() > MAX_SESSION_NAME
        || !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_".contains(c))
    {
        return Err(format!(
            "name {name:?} must start with a lowercase letter and contain only lowercase letters, digits, '-' or '_' (1-{MAX_SESSION_NAME} characters), as herdr requires"
        ));
    }
    Ok(())
}

/// `start_session`: a pi agent in a new herdr pane in `cwd`, recorded as
/// created by this daemon. Only `--model` reaches the agent from the caller.
async fn start_session(rt: &Shared, args: &Value) -> Result<Value, String> {
    let cwd = str_field(args, "cwd").to_string();
    let name = str_field(args, "name").to_string();
    let model = str_field(args, "model");
    super::herdr::relay_cwd(&cwd)
        .map_err(|_| format!("cwd {cwd:?} must be an existing absolute directory"))?;
    check_session_name(&name)?;
    let mut agent_args = Vec::new();
    if !model.is_empty() {
        agent_args = vec![json!("--model"), json!(model)];
        super::herdr::relay_agent_args(&json!(agent_args))
            .map_err(|_| format!("model {model:?} is not an accepted model name"))?;
    }
    super::herdr::call("ping", json!({}), Duration::from_secs(8))
        .await
        .map_err(|e| {
            // herdr's own error already starts with "herdr not available".
            let reason = e.strip_prefix("herdr not available: ").unwrap_or(&e);
            format!(
                "daemon-hosted sessions are not implemented yet, and herdr is not available: {reason}"
            )
        })?;
    // Creation and its record complete together even if the caller goes
    // away mid-start (the request future is dropped): otherwise herdr would
    // run an agent nothing can stop.
    let task_rt = rt.clone();
    let index = tokio::spawn(async move {
        let created = Instant::now();
        let out = super::herdr::dispatch(
            &task_rt,
            &json!({"op":"session_create","name":name,"cwd":cwd,"agent":"pi","args":agent_args}),
        )
        .await?;
        let pane = str_field(&out, "pane_id").to_string();
        let session = str_field(&out, "session_id");
        let id = if session == pane { "" } else { session };
        let ident = super::herdr::pane_pi_ids(&pane).await.unwrap_or_default();
        let mut state = task_rt.state.lock().unwrap();
        state.created.push(CreatedSession {
            pane,
            id: id.into(),
            ident,
            name,
            created,
            pid: None,
            exited: false,
            pane_done: false,
            stopping: false,
        });
        Ok::<_, String>(state.created.len() - 1)
    })
    .await
    .map_err(|e| format!("start_session failed: {e}"))??;
    let rows = rt.directory().await;
    Ok(created_status(rt, &rows, index).await)
}

/// `stop_session`: stop a session this daemon created, the way `session rm`
/// does (no pid is signalled). Anything else is refused before any herdr
/// request that sends keys or closes a pane, and so is a pane whose agent
/// cannot be identified as this session. Stopping an exited session succeeds
/// and closes its pane only if it hosts no agent and no foreground process.
async fn stop_session(rt: &Shared, session: &str) -> Result<Value, String> {
    let session = session.trim();
    if session.is_empty() {
        return Err("session required".into());
    }
    let rows = rt.directory().await;
    let Some(index) = find_created(rt, &rows, session)? else {
        return Err(format!(
            "session {session:?} was not started by this daemon; stop_session stops only sessions start_session created here"
        ));
    };
    {
        let mut state = rt.state.lock().unwrap();
        let c = &mut state.created[index];
        if c.stopping {
            let mut result = json!({"name":c.name,"harness":"pi","host":"herdr","pane_id":c.pane,
                "state":"stopping","stop_in_progress":true});
            if !c.id.is_empty() {
                result["id"] = json!(c.id);
            }
            return Ok(result);
        }
        c.stopping = true;
    }
    // Run to the end even if the caller goes away, so `stopping` is cleared.
    let task_rt = rt.clone();
    tokio::spawn(async move {
        let result = stop_created(&task_rt, rows, index).await;
        task_rt.state.lock().unwrap().created[index].stopping = false;
        result
    })
    .await
    .map_err(|e| format!("stop_session failed: {e}"))?
}

/// The one place this daemon sends keys to or closes a pane for MCP: a stop
/// whose `session_close` finds, right before each key and before the close,
/// that herdr identifies the pane's agent as this session. Anything else
/// leaves the pane as it is and reports its id.
async fn stop_created(rt: &Shared, rows: Vec<Value>, index: usize) -> Result<Value, String> {
    let mut result = created_status(rt, &rows, index).await;
    let c = rt.state.lock().unwrap().created[index].clone();
    let pane = c.pane.clone();
    if result["state"] == "exited" {
        // Nothing of ours is left to stop. Its pane id may now name someone
        // else's pane, so nothing is closed: the caller gets the id.
        result["already_exited"] = json!(true);
        result["pane"] = json!("left_open");
        return Ok(result);
    }
    if c.pane_done {
        // A stop already closed its pane (or it was seen gone): there is
        // nothing left to act on, only the process to report.
        result["already_exited"] = json!(false);
        result["pane"] = json!("closed_earlier");
        if result["state"] == "alive" {
            result["still_running"] = json!(true);
        }
        return Ok(result);
    }
    let ids = c.ids();
    if ids.is_empty() {
        return Err(format!(
            "pane {pane} hosts an agent not yet identified as session {:?}; stopped nothing",
            c.name
        ));
    }
    // Through its registration while it has one (checked to still be in its
    // pane), else through the pane itself: an agent whose registration
    // dropped is still running there. session_close re-checks the pane and
    // the agent's identity right before each key and before the close.
    let target = match rows
        .iter()
        .find(|row| !c.id.is_empty() && c.registration(row, &rt.machine))
    {
        Some(row) if str_field(row, "herdr_pane_id") != pane => {
            return Err(format!(
                "session {} is no longer in pane {pane} that this daemon created; stopped nothing",
                c.id
            ));
        }
        Some(_) => c.id.clone(),
        None => pane.clone(),
    };
    // The session's pi is in the pane's foreground but herdr has not
    // identified it yet: wait for herdr's identification (bounded), since
    // keys go only to an agent herdr identifies as this session.
    if let Some((pid, _)) = &c.pid {
        if !super::herdr::await_identification(&pane, &ids, *pid, IDENTIFY_WAIT).await {
            return Err(format!(
                "stop of session {:?} in pane {pane}: nothing was sent; its pi (pid {pid}) runs in the pane, but herdr has not identified the pane's agent as this session within {}s; left it untouched",
                c.name,
                IDENTIFY_WAIT.as_secs()
            ));
        }
    }
    // deferred: a partial failure of session_close | impact: on an error after ctrl+c was sent
    // the record keeps its last state until a later call observes the exit | trigger: callers
    // need stop_session to report a stopped-but-pane-left-open outcome as a success
    super::herdr::dispatch(
        rt,
        &json!({"op":"session_close","to":target,"expect_pane":pane,"expect_ids":ids}),
    )
    .await
    .map_err(|e| format!("stop of session {:?} in pane {pane}: {e}", c.name))?;
    // session_close answers only after it closed the pane or found it gone.
    rt.state.lock().unwrap().created[index].pane_done = true;
    result["already_exited"] = json!(false);
    result["pane"] = json!("closed");
    let pid = rt.state.lock().unwrap().created[index].pid.clone();
    if let Some((pid, start)) = pid {
        let deadline = Instant::now() + STOP_GRACE;
        while probe(pid, start.clone()).await == Liveness::Alive {
            if Instant::now() >= deadline {
                // Its pane is closed but its process runs: not exited.
                result["state"] = json!("alive");
                result["pid"] = json!(pid);
                result["still_running"] = json!(true);
                return Ok(result);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    rt.state.lock().unwrap().created[index].exited = true;
    result["state"] = json!("exited");
    Ok(result)
}
// deferred: binding `from` to a caller credential | impact: any holder of the one MCP bearer
// token (this user's MCP clients) can speak as any live local agent session, never as a
// remote, webhook or unknown id | trigger: MCP clients can present a per-session credential
async fn local_sender(rt: &Shared, from: &str) -> Result<(), String> {
    let rows = rt.directory().await;
    if rows
        .iter()
        .any(|row| str_field(row, "id") == from && rt.local_agent(row))
    {
        Ok(())
    } else {
        Err(format!("from {from:?} is not a local intercom session"))
    }
}
async fn call_tool(rt: &Shared, name: &str, args: &Value) -> Result<Value, String> {
    match name {
        "list_sessions" => {
            let query = str_field(args, "query").to_lowercase();
            let rows: Vec<_> = rt
                .directory()
                .await
                .into_iter()
                .filter(|row| {
                    query.is_empty()
                        || ["id", "name", "machine_id", "machine_name", "cwd"]
                            .iter()
                            .any(|key| str_field(row, key).to_lowercase().contains(&query))
                })
                .map(super::public_row)
                .collect();
            Ok(json!(rows))
        }
        "send" => {
            let from = str_field(args, "from").trim();
            if from.is_empty() {
                return Err(
                    "from required: pass your intercom session id (codex/<threadId>)".into(),
                );
            }
            local_sender(rt, from).await?;
            let to = resolve_to(rt, str_field(args, "to")).await?;
            let value = rt
                .send("", &to, str_field(args, "message"), from, "")
                .await?;
            let status = match str_field(&value, "status") {
                "" => "accepted",
                status => status,
            };
            let mut result = json!({"messageId":value["message_id"],"status":status});
            for key in ["error", "last_hop", "authority"] {
                if !str_field(&value, key).is_empty() {
                    result[key] = value[key].clone();
                }
            }
            Ok(result)
        }
        "message_status" => {
            let id = str_field(args, "message_id").trim();
            if id.is_empty() {
                return Err("message_id required".into());
            }
            if let Some((status, updated, inbound)) = rt.endpoint_message_status(id) {
                let mut output = json!({"messageId":id,"status":status,"updatedAt":rfc3339(updated),
                    "last_hop":crate::relay::endpoint::LAST_HOP});
                if inbound {
                    output["unverified_source"] = json!(true);
                } else {
                    output["authority"] = json!("relay");
                }
                return Ok(output);
            }
            let mut state = rt.state.lock().unwrap();
            state.prune_deliveries(rt.clock.now_ms());
            state.messages.get(id).filter(|_| state.history.contains(id)).map(|delivery| {
                let mut output = json!({"messageId":id,"status":delivery.status,"updatedAt":rfc3339(delivery.updated_at)});
                super::Runtime::add_message_provenance(delivery, &mut output);
                output
            }).ok_or_else(|| "unknown message id".into())
        }
        "notify_when_idle" => {
            // `from` authorization matches `send` without a duplicate gate:
            // `Runtime::subscribe` -> `start_idle` rejects any watcher that is
            // not a live local agent session ("watcher ... is not a local
            // session"), which is exactly what `local_sender` enforces.
            let from = str_field(args, "from").trim();
            if from.is_empty() {
                return Err(
                    "from required: pass your intercom session id (codex/<threadId>)".into(),
                );
            }
            let to = resolve_to(rt, str_field(args, "to")).await?;
            let value = rt.subscribe(from, &to).await?;
            Ok(
                json!({"subscriptionId":value["subscription_id"],"status":value["status"],"delivery_mode":value["delivery_mode"],"target":to}),
            )
        }
        "idle_status" => {
            let id = str_field(args, "subscription_id").trim();
            if id.is_empty() {
                return Err("subscription_id required".into());
            }
            let state = rt.state.lock().unwrap();
            state.subscriptions.get(id).map(|subscription| json!({
                "subscriptionId":id,"status":subscription.status,"target":subscription.target,"delivery_mode":subscription.mode
            })).ok_or_else(|| "unknown subscription id".into())
        }
        "name_session" => {
            let row = rt.resolve(str_field(args, "session")).await?;
            let name = str_field(args, "name");
            if name.is_empty() {
                return Err("name required".into());
            }
            rt.native.rename(&row, name).await?;
            rt.state
                .lock()
                .unwrap()
                .aliases
                .insert(str_field(&row, "id").into(), name.into());
            Ok(json!({"ok":true}))
        }
        SESSION_STATUS => session_status(rt, str_field(args, "session")).await,
        START_SESSION => start_session(rt, args).await,
        STOP_SESSION => stop_session(rt, str_field(args, "session")).await,
        _ => Err("unknown tool".into()),
    }
}

// Gregorian civil-date conversion from Unix days, kept local to the one MCP
// wire field that uses RFC3339 rather than intercom's millisecond timestamps.
fn rfc3339(ms: u64) -> String {
    let seconds = ms / 1000;
    let z = (seconds / 86400) as i64 + 719468;
    let era = z / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60,
        ms % 1000
    )
}

fn listen(rt: Shared, req: &Value, modern: bool) -> Reply {
    let params = &req["params"];
    if !params["notifications"].is_object() {
        return json_reply(
            if modern { 400 } else { 200 },
            invalid_params(req, "missing required notifications field"),
        );
    }
    if modern && !params["_meta"][META_CAPS].is_object() {
        return json_reply(
            400,
            invalid_params(req, format!("missing or invalid _meta field {META_CAPS:?}")),
        );
    }
    let active = params["notifications"]["toolsListChanged"]
        .as_bool()
        .unwrap_or(false);
    let id = req["id"].clone();
    let agreed = if active {
        json!({"toolsListChanged":true})
    } else {
        json!({})
    };
    let ack = json!({"jsonrpc":"2.0","method":"notifications/subscriptions/acknowledged",
        "params":{"_meta":{"io.modelcontextprotocol/subscriptionId":id},"notifications":agreed}});
    let mut result = json!({"_meta":{"io.modelcontextprotocol/subscriptionId":id}});
    if modern {
        modern_result(&mut result);
    }
    let done = json!({"jsonrpc":"2.0","id":id,"result":result});
    let initial = format!("event: message\ndata: {ack}\n\n");
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(2);
    let mut stop = rt.stop.subscribe();
    tokio::spawn(async move {
        if tx.send(initial.into()).await.is_err() {
            return;
        }
        if active {
            tokio::select! { _ = stop.changed() => {}, _ = tx.closed() => return }
        }
        let _ = tx
            .send(format!("event: message\ndata: {done}\n\n").into())
            .await;
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async {
        rx.recv()
            .await
            .map(|bytes| (Ok::<_, Infallible>(Frame::data(bytes)), rx))
    });
    response_stream(StreamBody::new(stream).boxed_unsync())
}
fn response_stream(body: Body) -> Reply {
    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache, no-transform")
        .body(body)
        .unwrap()
}
fn tools() -> Vec<Value> {
    type ToolDefinition = (
        &'static str,
        &'static str,
        &'static [(&'static str, &'static str, bool)],
    );
    let definitions: [ToolDefinition; 9] = [
        ("send", "Send a message to another agent session over intercom", &[
            ("to", "target session name or id", true),
            ("message", "message text", true),
            ("from", "sender intercom session id (required)", false),
        ]),
        ("list_sessions", "List agent sessions visible over intercom", &[
            ("query", "optional filter over id, name, machine, cwd", false),
        ]),
        ("name_session", "Assign a display name to a session", &[
            ("session", "session id or name", true),
            ("name", "display name to assign", true),
        ]),
        ("message_status", "Look up the latest delivery status of a message id (accepted, queued, unavailable, delivered, unknown, read, held, denied, refused, expired, dropped)", &[
            ("message_id", "message id returned by send", true),
        ]),
        ("notify_when_idle", "Subscribe once to an agent becoming idle. Returns delivery_mode: pi_push for an upgraded Pi watcher, otherwise query_only (use idle_status); does not inject a turn or native notification into Codex or MCP Claude.", &[
            ("from", "watcher intercom session id (e.g. codex/<threadId>)", true),
            ("to", "target session name or id", true),
        ]),
        ("idle_status", "Look up the latest status of an idle notification subscription", &[
            ("subscription_id", "subscription id returned by notify_when_idle", true),
        ]),
        (SESSION_STATUS, "Report whether a session's process is alive, exited, or unknown to this daemon (no pid, or another machine); starting only for a session start_session returned before it registered. Judged from the process, not the advisory registry status. Read-only.", &[
            ("session", "session id or unique name", true),
        ]),
        (START_SESSION, "Experimental: start a pi agent session in a new herdr pane in cwd and track it. The call returns once the agent has registered (normally a few seconds), with its intercom id and state alive; only if it has not registered within 10s does it return state starting, with pane_id as the handle. The session id, the pane id and the name given here are handles for session_status and stop_session.", &[
            ("cwd", "existing absolute directory to run the agent in", true),
            ("name", "session name: starts with a lowercase letter, then lowercase letters, digits, '-' or '_'; 1-32 characters", true),
            ("model", "optional model name, passed as --model", false),
        ]),
        (STOP_SESSION, "Experimental: stop a session that start_session created on this daemon, the way `session rm` does. Any other session is refused. Stopping an exited session succeeds. While herdr has not yet identified the session's agent in its pane, the stop waits up to 5s for it, then refuses without sending anything.", &[
            ("session", "session id, unique name, or the pane_id start_session returned", true),
        ]),
    ];
    let mut tools: Vec<_> = definitions
        .into_iter()
        .map(|(name, description, fields)| {
            let mut properties = serde_json::Map::new();
            let mut required = Vec::new();
            for &(field, description, needed) in fields {
                properties.insert(
                    field.into(),
                    json!({"type":"string","description":description}),
                );
                if needed {
                    required.push(field);
                }
            }
            let mut schema =
                json!({"type":"object","properties":properties,"additionalProperties":false});
            if !required.is_empty() {
                schema["required"] = json!(required);
            }
            json!({"name":name,"description":description,"inputSchema":schema})
        })
        .collect();
    tools.sort_by(|a, b| str_field(a, "name").cmp(str_field(b, "name")));
    tools
}
fn inspect_config(c: &Config) -> Result<(String, String), String> {
    let bytes = std::fs::read(c.state_dir.join("inspect.json"))
        .map_err(|e| format!("inspection discovery: {e}"))?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let url = str_field(&v, "url");
    let token = str_field(&v, "token");
    let parsed = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
    if !parsed
        .host_str()
        .is_some_and(|host| localhost_host(&format!("{host}:0")))
        || parsed.scheme() != "http"
        || token.is_empty()
    {
        return Err("invalid local inspection capability".into());
    }
    Ok((url.into(), token.into()))
}
pub async fn inspect_message(c: &Config, id: &str) -> Result<(), String> {
    let (url, token) = inspect_config(c)?;
    let mut url = reqwest::Url::parse(&url).map_err(|e| e.to_string())?;
    url.path_segments_mut()
        .map_err(|_| "invalid URL")?
        .extend(["v1", "messages", id]);
    let client = super::config::http_client()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?;
    let v: Value = client
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    super::cli::print_json(&v);
    Ok(())
}
pub async fn inspect_events(c: &Config, mut since: u64, follow: bool) -> Result<(), String> {
    loop {
        let (url, token) = inspect_config(c)?;
        let client = super::config::http_client()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        let v: Value = client
            .get(format!("{url}/v1/events"))
            .query(&[("since", since.to_string()), ("limit", "1000".into())])
            .bearer_auth(token)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        for event in v.as_array().into_iter().flatten() {
            let seq = event["seq"].as_u64().ok_or("invalid inspection sequence")?;
            if seq <= since {
                return Err("inspection sequence did not increase".into());
            }
            since = seq;
            super::cli::print_json(event);
        }
        if !follow {
            return Ok(());
        }
        tokio::select! {_=tokio::signal::ctrl_c()=>return Ok(()),_=tokio::time::sleep(Duration::from_millis(250))=>{}}
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn modern_request(method: &str) -> Value {
        json!({"jsonrpc":"2.0","id":1,"method":method,"params":{"_meta":{
            META_VERSION:MODERN, META_CAPS:{}
        }}})
    }

    #[tokio::test]
    async fn mcp_display_name_keeps_direct_peer_identity_when_ids_collide() {
        use super::super::link::LinkId;
        let rt = super::super::engine::transport_runtime_on(
            super::super::Config::default(),
            crate::clock::Clock::manual_for_test(),
        );
        {
            let mut state = rt.state.lock().unwrap();
            for (n, machine, name) in [(1, "peer-one", "other"), (2, "peer-two", "chosen")] {
                let link = state.links.insert(LinkId::Mesh([n; 32]));
                link.connection.directory = vec![json!({
                    "id":"pi/same-id","machine_id":machine,"name":name,"harness":"pi"
                })];
            }
        }
        let target = resolve_to(&rt, "chosen").await.unwrap();
        assert_eq!(target, "pi/same-id@peer-two");
        let (_, route) = rt.resolve_with_link(&target).await.unwrap();
        assert_eq!(route, Some(LinkId::Mesh([2; 32])));
    }

    #[tokio::test]
    async fn mcp_bare_name_does_not_resolve_relay_only_session() {
        use crate::{
            clock::Clock,
            intercom::{config::Config, engine, relay_link, Session},
            relay::tests::{delivery_wire::add_member, Fixture, NOW},
        };
        use std::sync::Arc;
        use tokio::sync::mpsc;

        let mut fixture = Fixture::start().await;
        let (viewer, viewer_member) = add_member(&mut fixture, "mcp-viewer");
        let (advertiser, advertiser_member) = add_member(&mut fixture, "relay-advertiser");
        let root = fixture.mesh.authority.root_spki().to_vec();
        let manager = |name: &str| {
            let state_dir = fixture.temp.0.join(name);
            std::fs::create_dir_all(state_dir.join("mesh")).unwrap();
            let clock = Clock::manual_for_test();
            clock.resume_at(NOW);
            engine::transport_runtime_on(Config { state_dir, ..Config::default() }, clock)
        };
        let local = manager("mcp-viewer-state");
        let remote = manager("relay-advertiser-state");
        let (tx, _rx) = mpsc::channel(1);
        remote.state.lock().unwrap().sessions.insert(
            "pi/relay-only".into(),
            Session {
                value: json!({"id":"pi/relay-only","name":"relay-only","harness":"pi"}),
                owner: 1, epoch: 1, tx, disconnect: None,
                caps: Default::default(), idle_since: None,
            },
        );
        let peer = |device, credential| Arc::new(relay_link::Peer {
            addr: fixture.addr, pin: fixture.pin, root: root.clone(),
            device: Arc::new(device), credential, fixture_key: [41; 32], ohttp: None,
        });
        let advertised = relay_link::attach(
            &remote,
            peer(advertiser.device, advertiser_member.as_bytes().to_vec()),
        ).await.unwrap();
        let viewer = relay_link::attach(
            &local,
            peer(viewer.device, viewer_member.as_bytes().to_vec()),
        ).await.unwrap();
        viewer.refresh().await.unwrap();
        assert!(local.directory().await.iter().any(|row| row["id"] == "pi/relay-only"));

        let error = resolve_to(&local, "relay-only").await.unwrap_err();
        assert!(error.contains("unknown session"), "{error}");

        viewer.stop().await;
        advertised.stop().await;
        fixture.stop().await;
    }

    #[test]
    fn bearer_scheme_is_case_insensitive_but_token_is_not() {
        assert!(bearer_ok("bEaReR   secret  ", "secret"));
        assert!(!bearer_ok("Bearer SECRET", "secret"));
        assert!(!bearer_ok("Bearer secrex", "secret"));
        assert!(!bearer_ok("Basic secret", "secret"));
        assert!(!bearer_ok("\u{80}\u{80}\u{80}\u{80}", "secret"));
    }

    #[test]
    fn repeated_bad_tokens_lock_out_only_that_peer_with_growing_backoff() {
        let throttle = AuthThrottle::default();
        let attacker: IpAddr = "192.0.2.7".parse().unwrap();
        let other: IpAddr = "192.0.2.8".parse().unwrap();
        let start = Instant::now();
        for attempt in 0..FREE_AUTH_FAILURES {
            assert_eq!(throttle.retry_after(attacker, start), None, "{attempt}");
            throttle.failed(attacker, start);
        }
        assert_eq!(
            throttle.retry_after(attacker, start),
            Some(Duration::from_secs(1))
        );
        assert_eq!(throttle.retry_after(other, start), None);
        let later = start + Duration::from_secs(1);
        assert_eq!(throttle.retry_after(attacker, later), None);
        throttle.failed(attacker, later);
        assert_eq!(
            throttle.retry_after(attacker, later),
            Some(Duration::from_secs(2))
        );
        for _ in 0..20 {
            throttle.failed(attacker, later);
        }
        assert_eq!(
            throttle.retry_after(attacker, later),
            Some(MAX_AUTH_LOCKOUT)
        );
        let forgotten = later + AUTH_FAILURE_MEMORY;
        throttle.failed(attacker, forgotten);
        assert_eq!(throttle.retry_after(attacker, forgotten), None);
        throttle.succeeded(attacker);
        assert!(throttle.failures.lock().unwrap().is_empty());
    }

    #[test]
    fn loopback_peers_are_never_locked_out_by_another_local_user() {
        let throttle = AuthThrottle::default();
        let start = Instant::now();
        for peer in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            let peer: IpAddr = peer.parse().unwrap();
            for _ in 0..FREE_AUTH_FAILURES * 4 {
                throttle.failed(peer, start);
            }
            assert_eq!(throttle.retry_after(peer, start), None);
        }
    }

    #[test]
    fn failure_table_stays_bounded_under_a_flood_of_fresh_sources() {
        let throttle = AuthThrottle::default();
        let now = Instant::now();
        for n in 0..(AUTH_FAILURE_PEERS as u32 + 500) {
            throttle.failed(
                IpAddr::V6(std::net::Ipv6Addr::from(
                    0x2001_0db8_u128 << 96 | u128::from(n),
                )),
                now,
            );
        }
        assert!(throttle.failures.lock().unwrap().len() <= AUTH_FAILURE_PEERS);
    }

    #[test]
    fn duplicate_headers_use_first_value() {
        let mut headers = HeaderMap::new();
        headers.append("authorization", "Bearer wrong".parse().unwrap());
        headers.append("authorization", "Bearer secret".parse().unwrap());
        assert!(!bearer_ok(header(&headers, "authorization"), "secret"));
        headers.append("mcp-protocol-version", "1900-01-01".parse().unwrap());
        headers.append("mcp-protocol-version", MODERN.parse().unwrap());
        assert!(!supported_protocol(header(
            &headers,
            "mcp-protocol-version"
        )));
    }

    #[test]
    fn accepts_requires_json_and_stream_and_allows_go_wildcards() {
        let mut headers = HeaderMap::new();
        headers.insert("accept", "application/json".parse().unwrap());
        assert!(!accepts(&headers));
        headers.append(
            "accept",
            "text/event-stream; charset=utf-8".parse().unwrap(),
        );
        assert!(accepts(&headers));
        headers.insert("accept", "*/*".parse().unwrap());
        assert!(accepts(&headers));
    }

    #[test]
    fn local_origin_and_host_policy_covers_ipv6() {
        for origin in [
            "",
            "http://localhost:3000",
            "http://127.0.0.1",
            "http://[::1]:1234",
        ] {
            assert!(origin_allowed(origin), "{origin}");
        }
        for origin in [
            "null",
            "http://evil.test",
            "http://localhost.evil.test",
            "http://127.0.0.2",
        ] {
            assert!(!origin_allowed(origin), "{origin}");
        }
        assert!(localhost_host("[::1]:8080"));
        assert!(localhost_host("127.0.0.2:8080"));
        assert!(!localhost_host("localhost.evil.test:8080"));
    }

    #[tokio::test]
    async fn modern_headers_and_meta_must_match() {
        let req = modern_request("tools/list");
        let mut headers = HeaderMap::new();
        headers.insert("mcp-protocol-version", MODERN.parse().unwrap());
        let reply = preflight(&req, MODERN, &headers, true).err().unwrap();
        assert_eq!(reply.status(), 400);
        let body = reply.into_body().collect().await.unwrap().to_bytes();
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"]["code"], -32020);
        headers.insert("mcp-method", "tools/list".parse().unwrap());
        assert!(preflight(&req, MODERN, &headers, true).is_ok());
        headers.insert("mcp-protocol-version", "2025-11-25".parse().unwrap());
        assert!(preflight(&req, "2025-11-25", &headers, true).is_err());
        headers.remove("mcp-protocol-version");
        assert!(preflight(&req, "2025-03-26", &headers, true).is_err());
    }

    #[test]
    fn notifications_require_no_id_and_calls_require_id() {
        let headers = HeaderMap::new();
        let notification = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        assert!(preflight(&notification, "2025-06-18", &headers, true).is_ok());
        let call = json!({"jsonrpc":"2.0","id":1,"method":"notifications/initialized"});
        assert!(preflight(&call, "2025-06-18", &headers, true).is_err());
        let missing_id = json!({"jsonrpc":"2.0","method":"tools/list"});
        assert!(preflight(&missing_id, "2025-06-18", &headers, true).is_err());
    }

    #[test]
    fn status_timestamps_use_rfc3339_milliseconds() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(951827696123), "2000-02-29T12:34:56.123Z");
        assert_eq!(rfc3339(1791964800000), "2026-10-14T08:00:00.000Z");
    }

    #[test]
    fn tool_schema_checks_types_required_and_unknown_arguments() {
        let tools = tools();
        let send = tools.iter().find(|t| t["name"] == "send").unwrap();
        assert!(validate_arguments(send, &json!({"to":"pi/target","message":"hi"})).is_ok());
        for args in [
            json!({"to":"pi/target"}),
            json!({"to":1,"message":"hi"}),
            json!({"to":"a","message":"hi","unknown":"x"}),
            Value::Null,
        ] {
            assert!(validate_arguments(send, &args).is_err());
        }
    }

    #[test]
    fn modern_tool_errors_remain_tool_results_with_server_identity() {
        let req = modern_request("tools/call");
        let reply = tool_response(
            &req,
            Ok(json!({"messageId":"m","status":"unknown","error":"lost reply"})),
            true,
        );
        assert_eq!(reply["result"]["isError"], true);
        assert_eq!(reply["result"]["resultType"], "complete");
        assert_eq!(
            reply["result"]["_meta"]["io.modelcontextprotocol/serverInfo"],
            server_info()
        );
        assert!(reply.get("error").is_none());
    }

    #[test]
    fn session_status_takes_one_required_session_string() {
        let tool = tools()
            .into_iter()
            .find(|tool| tool["name"] == "session_status")
            .expect("session_status is listed");
        assert_eq!(tool["inputSchema"]["required"], json!(["session"]));
        assert!(validate_arguments(&tool, &json!({"session":"pi/a"})).is_ok());
        for args in [
            json!({}),
            json!({"session":1}),
            json!({"session":"a","pid":"1"}),
        ] {
            assert!(validate_arguments(&tool, &args).is_err(), "{args}");
        }
    }

    #[test]
    fn send_schema_matches_go_optional_from() {
        let send = tools()
            .into_iter()
            .find(|tool| tool["name"] == "send")
            .unwrap();
        assert_eq!(send["inputSchema"]["required"], json!(["to", "message"]));
        assert_eq!(send["inputSchema"]["additionalProperties"], false);
        assert_eq!(
            send["description"],
            "Send a message to another agent session over intercom"
        );
    }

    #[test]
    fn inspection_discovery_accepts_bracketed_ipv6_loopback_only() {
        let dir = std::env::temp_dir().join(format!("intercom-inspect-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let cfg = Config {
            state_dir: dir.clone(),
            ..Config::default()
        };
        let check = |url: &str| {
            std::fs::write(
                dir.join("inspect.json"),
                json!({"url":url,"token":"t"}).to_string(),
            )
            .unwrap();
            inspect_config(&cfg)
        };
        for url in [
            "http://[::1]:4100",
            "http://127.0.0.1:4100",
            "http://localhost:4100",
        ] {
            assert_eq!(check(url).unwrap().0, url);
        }
        for url in [
            "http://[2001:db8::1]:4100",
            "http://192.0.2.1:4100",
            "https://[::1]:4100",
        ] {
            assert!(check(url).is_err(), "{url}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
