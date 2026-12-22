//! HTTP v2 paths, headers, limits, and JSON envelopes for proxy / OHTTP origin handling.

use super::http_auth::{self, NONCE_LEN};
use super::wire::Push;
use hyper::header::{HeaderMap, HeaderName, HeaderValue};
use hyper::StatusCode;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Starts a client session and returns the lease every other request must name.
pub(crate) const OPEN_PATH: &str = "/relay/v2/open";
pub(crate) const RPC_PATH: &str = "/relay/v2/rpc";
pub(crate) const STREAM_PATH: &str = "/relay/v2/stream";
pub(crate) const POLL_PATH: &str = "/relay/v2/poll";
pub(crate) const ACK_PATH: &str = "/relay/v2/ack";
pub(crate) const WS_PATH: &str = "/relay/v1";
pub(crate) const OHTTP_KEYS_PATH: &str = "/.well-known/ohttp-gateway";
pub(crate) const OHTTP_POST_PATH: &str = "/ohttp";

pub(crate) const CT_OHTTP_KEYS: &str = "application/ohttp-keys";
pub(crate) const CT_OHTTP_REQ: &str = "message/ohttp-req";
pub(crate) const CT_OHTTP_RES: &str = "message/ohttp-res";
pub(crate) const CT_OHTTP_CHUNKED_REQ: &str = "message/ohttp-chunked-req";
pub(crate) const CT_OHTTP_CHUNKED_RES: &str = "message/ohttp-chunked-res";

/// Max decoded body for direct `/relay/v2/*` requests.
pub(crate) const MAX_V2_REQ_BODY: usize = 1024 * 1024;
/// Max decoded body of everything but an RPC. The largest one a client sends has
/// 512 acks of 39 bytes and 64 paused sessions.
pub(crate) const MAX_CONTROL_BODY: usize = 64 * 1024;
/// Max outer `message/ohttp-req` body (matches Cloudflare 1 MB cap).
pub(crate) const MAX_OHTTP_REQ_BODY: usize = 1024 * 1024;
/// Max outer `message/ohttp-chunked-req` body (matches Cloudflare 5 MB cap).
pub(crate) const MAX_OHTTP_CHUNKED_REQ_BODY: usize = 5 * 1024 * 1024;
/// Max aggregate JSON response for `/relay/v2/poll` (headroom under CF 1 MB cap).
/// A single item over it (max opaque is 640 KiB, 854 KiB in base64) is still
/// sent, alone.
pub(crate) const POLL_BUDGET: usize = 850 * 1024;
/// Max aggregate bytes emitted on a single `/relay/v2/stream` (headroom under CF 5 MB cap).
pub(crate) const STREAM_BUDGET: usize = 4 * 1024 * 1024;
/// Upper bound of what framing adds to a serialized push: ack id, sequence
/// number and signature.
pub(crate) const ITEM_OVERHEAD: usize = 256;
pub(crate) const POLL_MAX_WAIT: Duration = Duration::from_secs(20);
pub(crate) const STREAM_MAX_WAIT: Duration = Duration::from_secs(25);
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(200);

pub(crate) static HDR_ROOT: HeaderName = HeaderName::from_static("x-relay-root");
pub(crate) static HDR_MEMBER: HeaderName = HeaderName::from_static("x-relay-member");
pub(crate) static HDR_TS: HeaderName = HeaderName::from_static("x-relay-ts-ms");
pub(crate) static HDR_NONCE: HeaderName = HeaderName::from_static("x-relay-nonce");
pub(crate) static HDR_CLIENT_SIG: HeaderName = HeaderName::from_static("x-relay-client-sig");
pub(crate) static HDR_PRESENTATION_KIND: HeaderName =
    HeaderName::from_static("x-relay-presentation-kind");
pub(crate) static HDR_AUTHORITY: HeaderName = HeaderName::from_static("x-relay-authority");
pub(crate) static HDR_LEASE: HeaderName = HeaderName::from_static("x-relay-lease");
pub(crate) static HDR_SPKI: HeaderName = HeaderName::from_static("x-relay-spki");
pub(crate) static HDR_RELAY_SIG: HeaderName = HeaderName::from_static("x-relay-sig");

#[derive(Clone, Debug)]
pub(crate) struct HttpClientAuth {
    pub root: String,
    pub member: Vec<u8>,
    pub ts_ms: u64,
    pub nonce: [u8; NONCE_LEN],
    pub sig: Vec<u8>,
    pub presentation_kind: String,
    pub authority: bool,
    /// Empty on `open` and restricted credential requests.
    pub lease: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OpenResponse {
    pub lease: String,
}

/// Sessions a receive may name as paused.
pub(crate) const MAX_PAUSED: usize = 64;

/// `max_deliveries` and `paused` say how much the recipient can take. Receipts
/// and authority requests are never held back by them.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PollRequest {
    #[serde(default)]
    pub acks: Vec<String>,
    #[serde(default)]
    pub max_items: Option<usize>,
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// Unlimited when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_deliveries: Option<usize>,
    /// Sessions whose deliveries stay at the relay for now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paused: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PollItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ack_id: Option<String>,
    pub push: Push,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PollResponse {
    pub items: Vec<PollItem>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AckRequest {
    pub acks: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AckResponse {
    pub confirmed: usize,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StreamRequest {
    #[serde(default)]
    pub acks: Vec<String>,
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// Unlimited when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_deliveries: Option<usize>,
    /// Sessions whose deliveries stay at the relay for now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paused: Vec<String>,
}

/// NDJSON frame emitted by `/relay/v2/stream`. Each item carries an origin
/// Ed25519 signature bound to the request nonce and frame sequence number.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum StreamFrame {
    Item {
        seq: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ack_id: Option<String>,
        push: Box<Push>,
        sig: String,
    },
    Eof {
        seq: u64,
        sig: String,
    },
}

#[derive(Serialize)]
struct StreamItemSignable<'a> {
    seq: u64,
    ack_id: &'a Option<String>,
    push: &'a Push,
}

#[derive(Serialize)]
struct StreamEofSignable {
    seq: u64,
    eof: bool,
}

pub(crate) fn stream_item_signing_bytes(
    seq: u64,
    ack_id: &Option<String>,
    push: &Push,
) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(&StreamItemSignable { seq, ack_id, push })
}

pub(crate) fn stream_eof_signing_bytes(seq: u64) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(&StreamEofSignable { seq, eof: true })
}

pub(crate) fn header_str<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

pub(crate) fn parse_client_auth(headers: &HeaderMap) -> Result<HttpClientAuth, StatusCode> {
    let root = header_str(headers, &HDR_ROOT).ok_or(StatusCode::UNAUTHORIZED)?;
    let member_b64 = header_str(headers, &HDR_MEMBER).ok_or(StatusCode::UNAUTHORIZED)?;
    let ts_raw = header_str(headers, &HDR_TS).ok_or(StatusCode::UNAUTHORIZED)?;
    let nonce_b64 = header_str(headers, &HDR_NONCE).ok_or(StatusCode::UNAUTHORIZED)?;
    let sig_b64 = header_str(headers, &HDR_CLIENT_SIG).ok_or(StatusCode::UNAUTHORIZED)?;
    let ts_ms: u64 = ts_raw.parse().map_err(|_| StatusCode::UNAUTHORIZED)?;
    let member = http_auth::decode_b64(member_b64).ok_or(StatusCode::UNAUTHORIZED)?;
    let nonce_bytes = http_auth::decode_b64(nonce_b64).ok_or(StatusCode::UNAUTHORIZED)?;
    let nonce: [u8; NONCE_LEN] = nonce_bytes
        .try_into()
        .map_err(|_| StatusCode::UNAUTHORIZED)?;
    let sig = http_auth::decode_b64(sig_b64).ok_or(StatusCode::UNAUTHORIZED)?;
    let presentation_kind = match header_str(headers, &HDR_PRESENTATION_KIND) {
        None | Some("") => String::new(),
        Some("first") => "first".into(),
        Some("renew") => "renew".into(),
        Some(_) => return Err(StatusCode::UNAUTHORIZED),
    };
    let authority = match header_str(headers, &HDR_AUTHORITY) {
        None | Some("false") | Some("0") => false,
        Some("true") | Some("1") => true,
        Some(_) => return Err(StatusCode::UNAUTHORIZED),
    };
    if !presentation_kind.is_empty() && authority {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let lease = header_str(headers, &HDR_LEASE).unwrap_or("").to_string();
    if lease.len() > 64 {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(HttpClientAuth {
        root: root.to_string(),
        member,
        ts_ms,
        nonce,
        sig,
        presentation_kind,
        authority,
        lease,
    })
}

/// Strict allowlist for inner BHTTP target paths (SSRF guard).
pub(crate) fn allowed_v2_path(path: &str) -> bool {
    matches!(
        path,
        OPEN_PATH | RPC_PATH | STREAM_PATH | POLL_PATH | ACK_PATH
    )
}

/// Extracts media type (lowercased, ignoring parameters like `; charset=utf-8`).
pub(crate) fn media_type(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(hyper::header::CONTENT_TYPE)?.to_str().ok()?;
    let base = raw.split(';').next()?.trim().to_ascii_lowercase();
    (!base.is_empty()).then_some(base)
}

pub(crate) fn insert_str(headers: &mut HeaderMap, name: HeaderName, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        headers.insert(name, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_paths_are_allowlisted_against_ssrf() {
        assert!(allowed_v2_path(OPEN_PATH));
        assert!(allowed_v2_path(RPC_PATH));
        assert!(allowed_v2_path(STREAM_PATH));
        assert!(allowed_v2_path(POLL_PATH));
        assert!(allowed_v2_path(ACK_PATH));
        assert!(!allowed_v2_path("/"));
        assert!(!allowed_v2_path("https://evil.example/"));
        assert!(!allowed_v2_path("/ohttp"));
        assert!(!allowed_v2_path("/relay/v1"));
    }
}
