//! HTTP v2 paths for proxy / OHTTP origin handling.
#![allow(dead_code)]
use super::http_auth::{self, CLOCK_SKEW_MS, NONCE_LEN};
use hyper::header::{HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, StatusCode};

pub(crate) const RPC_PATH: &str = "/relay/v2/rpc";
pub(crate) const STREAM_PATH: &str = "/relay/v2/stream";
pub(crate) const POLL_PATH: &str = "/relay/v2/poll";
pub(crate) const ACK_PATH: &str = "/relay/v2/ack";
pub(crate) const WS_PATH: &str = "/relay/v1";
pub(crate) const OHTTP_KEYS_PATH: &str = "/.well-known/ohttp-gateway";
pub(crate) const OHTTP_POST_PATH: &str = "/ohttp";
#[allow(dead_code)]
pub(crate) const STREAM_CHUNK: usize = 16 * 1024;
#[allow(dead_code)]
pub(crate) const STREAM_BUDGET: usize = 4 * 1024 * 1024;
#[allow(dead_code)]
pub(crate) const POLL_BUDGET: usize = 900 * 1024;
#[allow(dead_code)]
pub(crate) const POLL_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

pub(crate) static HDR_ROOT: HeaderName = HeaderName::from_static("x-relay-root");
pub(crate) static HDR_MEMBER: HeaderName = HeaderName::from_static("x-relay-member");
pub(crate) static HDR_TS: HeaderName = HeaderName::from_static("x-relay-ts-ms");
pub(crate) static HDR_NONCE: HeaderName = HeaderName::from_static("x-relay-nonce");
pub(crate) static HDR_LEASE: HeaderName = HeaderName::from_static("x-relay-lease-id");
pub(crate) static HDR_CLIENT_SIG: HeaderName = HeaderName::from_static("x-relay-client-sig");
pub(crate) static HDR_SPKI: HeaderName = HeaderName::from_static("x-relay-spki");
pub(crate) static HDR_RELAY_SIG: HeaderName = HeaderName::from_static("x-relay-sig");

#[derive(Clone, Debug)]
pub(crate) struct HttpClientAuth {
    pub root: String,
    pub member: Vec<u8>,
    pub ts_ms: u64,
    pub nonce: [u8; NONCE_LEN],
    pub sig: Vec<u8>,
    #[allow(dead_code)]
    pub lease_id: Option<String>,
}

pub(crate) fn header_str<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

pub(crate) fn parse_client_auth(
    headers: &HeaderMap,
    now_ms: u64,
) -> Result<HttpClientAuth, StatusCode> {
    let _ = CLOCK_SKEW_MS;
    let root = header_str(headers, &HDR_ROOT).ok_or(StatusCode::UNAUTHORIZED)?;
    let member_b64 = header_str(headers, &HDR_MEMBER).ok_or(StatusCode::UNAUTHORIZED)?;
    let ts_raw = header_str(headers, &HDR_TS).ok_or(StatusCode::UNAUTHORIZED)?;
    let nonce_b64 = header_str(headers, &HDR_NONCE).ok_or(StatusCode::UNAUTHORIZED)?;
    let sig_b64 = header_str(headers, &HDR_CLIENT_SIG).ok_or(StatusCode::UNAUTHORIZED)?;
    let ts_ms: u64 = ts_raw.parse().map_err(|_| StatusCode::UNAUTHORIZED)?;
    if ts_ms.abs_diff(now_ms) > CLOCK_SKEW_MS {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let member = http_auth::decode_b64(member_b64).ok_or(StatusCode::UNAUTHORIZED)?;
    let nonce_bytes = http_auth::decode_b64(nonce_b64).ok_or(StatusCode::UNAUTHORIZED)?;
    let nonce: [u8; NONCE_LEN] = nonce_bytes
        .try_into()
        .map_err(|_| StatusCode::UNAUTHORIZED)?;
    let sig = http_auth::decode_b64(sig_b64).ok_or(StatusCode::UNAUTHORIZED)?;
    let lease_id = header_str(headers, &HDR_LEASE).map(str::to_string);
    Ok(HttpClientAuth {
        root: root.to_string(),
        member,
        ts_ms,
        nonce,
        sig,
        lease_id,
    })
}

pub(crate) fn allowed_v2_path(path: &str) -> bool {
    matches!(path, RPC_PATH | STREAM_PATH | POLL_PATH | ACK_PATH)
}

#[allow(dead_code)]
pub(crate) fn method_ok(method: &Method, path: &str) -> bool {
    match path {
        OHTTP_KEYS_PATH => method == Method::GET,
        _ => method == Method::POST,
    }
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
        assert!(allowed_v2_path(RPC_PATH));
        assert!(allowed_v2_path(STREAM_PATH));
        assert!(!allowed_v2_path("/"));
        assert!(!allowed_v2_path("https://evil.example/"));
        assert!(!allowed_v2_path("/ohttp"));
        assert!(!allowed_v2_path("/relay/v1"));
    }
}
