//! Per-request Ed25519 authentication for HTTP v2 and OHTTP inner requests.
#![allow(dead_code)]
use super::config::RelayIdentity;
use crate::intercom::mesh::identity::DeviceIdentity;
use crate::intercom::mesh::{handshake, identity};
use ring::rand::{SecureRandom, SystemRandom};
use std::collections::HashMap;
use std::time::Duration;

pub(crate) const REQ_DOMAIN: &[u8] = b"pi-famulus/relay/http-req/v1";
pub(crate) const RES_DOMAIN: &[u8] = b"pi-famulus/relay/http-res/v1";
pub(crate) const NONCE_LEN: usize = 16;
pub(crate) const CLOCK_SKEW_MS: u64 = identity::SKEW_MS;
const REPLAY_CAP: usize = 65_536;

#[allow(dead_code)]
pub(crate) fn random_nonce() -> Result<[u8; NONCE_LEN], ()> {
    let mut nonce = [0_u8; NONCE_LEN];
    SystemRandom::new().fill(&mut nonce).map_err(|_| ())?;
    Ok(nonce)
}

pub(crate) fn sha256(bytes: &[u8]) -> [u8; 32] {
    identity::mesh_id(bytes)
}

fn signed_message(domain: &[u8], transcript: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(domain.len() + 1 + transcript.len());
    message.extend_from_slice(domain);
    message.push(0);
    message.extend_from_slice(transcript);
    message
}

pub(crate) fn request_transcript(
    relay_pin: &[u8; 32],
    path: &str,
    ts_ms: u64,
    nonce: &[u8],
    body_digest: &[u8; 32],
) -> Vec<u8> {
    let mut t = Vec::with_capacity(32 + path.len() + 8 + nonce.len() + 32);
    t.extend_from_slice(relay_pin);
    t.extend_from_slice(path.as_bytes());
    t.extend_from_slice(&ts_ms.to_be_bytes());
    t.extend_from_slice(nonce);
    t.extend_from_slice(body_digest);
    t
}

pub(crate) fn response_transcript(
    req_nonce: &[u8],
    status: u16,
    body_digest: &[u8; 32],
) -> Vec<u8> {
    let mut t = Vec::with_capacity(req_nonce.len() + 2 + 32);
    t.extend_from_slice(req_nonce);
    t.extend_from_slice(&status.to_be_bytes());
    t.extend_from_slice(body_digest);
    t
}

pub(crate) fn sign_request(
    device: &DeviceIdentity,
    relay_pin: &[u8; 32],
    path: &str,
    ts_ms: u64,
    nonce: &[u8],
    body: &[u8],
) -> Result<[u8; 64], ()> {
    let transcript = request_transcript(relay_pin, path, ts_ms, nonce, &sha256(body));
    device
        .sign(&signed_message(REQ_DOMAIN, &transcript))
        .map_err(|_| ())
}

pub(crate) fn verify_request(
    device_spki: &[u8],
    relay_pin: &[u8; 32],
    path: &str,
    ts_ms: u64,
    nonce: &[u8],
    body: &[u8],
    signature: &[u8],
) -> bool {
    let transcript = request_transcript(relay_pin, path, ts_ms, nonce, &sha256(body));
    super::app_auth::verify_ed25519(device_spki, REQ_DOMAIN, &transcript, signature)
}

pub(crate) fn sign_response(
    relay: &RelayIdentity,
    req_nonce: &[u8],
    status: u16,
    body: &[u8],
) -> Result<[u8; 64], std::io::Error> {
    let transcript = response_transcript(req_nonce, status, &sha256(body));
    relay.sign_domain(RES_DOMAIN, &transcript)
}

pub(crate) fn verify_response(
    relay_spki: &[u8],
    req_nonce: &[u8],
    status: u16,
    body: &[u8],
    signature: &[u8],
) -> bool {
    let transcript = response_transcript(req_nonce, status, &sha256(body));
    super::app_auth::verify_ed25519(relay_spki, RES_DOMAIN, &transcript, signature)
}

pub(crate) fn encode_b64(bytes: &[u8]) -> String {
    handshake::base64_encode(bytes)
}

pub(crate) fn decode_b64(value: &str) -> Option<Vec<u8>> {
    handshake::base64_decode(value)
}

/// Bounded in-memory replay cache keyed by `(device_id, nonce)`.
pub(crate) struct ReplayGuard {
    inner: std::sync::Mutex<ReplayInner>,
}

struct ReplayInner {
    by_expiry: Vec<(u64, String, [u8; NONCE_LEN])>,
    seen: HashMap<(String, [u8; NONCE_LEN]), u64>,
}

impl ReplayGuard {
    pub(crate) fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(ReplayInner {
                by_expiry: Vec::new(),
                seen: HashMap::new(),
            }),
        }
    }

    pub(crate) fn accept(
        &self,
        device_id: &str,
        nonce: [u8; NONCE_LEN],
        ts_ms: u64,
        now_ms: u64,
    ) -> bool {
        if ts_ms.abs_diff(now_ms) > CLOCK_SKEW_MS {
            return false;
        }
        let mut inner = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        inner.gc(now_ms);
        let key = (device_id.to_string(), nonce);
        if inner.seen.contains_key(&key) {
            return false;
        }
        if inner.seen.len() >= REPLAY_CAP {
            return false;
        }
        let expires = ts_ms.saturating_add(CLOCK_SKEW_MS);
        inner.seen.insert(key.clone(), expires);
        inner.by_expiry.push((expires, key.0, key.1));
        true
    }
}

impl ReplayInner {
    fn gc(&mut self, now_ms: u64) {
        let mut keep = 0;
        for i in 0..self.by_expiry.len() {
            let (expires, device, nonce) = self.by_expiry[i].clone();
            if expires < now_ms {
                self.seen.remove(&(device, nonce));
            } else {
                self.by_expiry.swap(keep, i);
                keep += 1;
            }
        }
        self.by_expiry.truncate(keep);
        let _ = Duration::from_millis(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intercom::mesh::identity::{DeviceIdentity, RootAuthority};
    use crate::relay::config::RelayIdentity;

    fn mesh_device() -> (DeviceIdentity, TempDir) {
        let dir = TempDir::new();
        let mesh = RootAuthority::init(&dir.0.join("mesh"), "machine", 1_000_000, 100_000).unwrap();
        (mesh.device, dir)
    }

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("http-auth-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn request_signature_covers_path_body_and_timestamp() {
        let (device, _dir) = mesh_device();
        let pin = [9_u8; 32];
        let nonce = [3_u8; 16];
        let body = b"{\"type\":\"list\"}";
        let sig = sign_request(&device, &pin, "/relay/v2/rpc", 1_000, &nonce, body).unwrap();
        assert!(verify_request(
            device.spki(),
            &pin,
            "/relay/v2/rpc",
            1_000,
            &nonce,
            body,
            &sig
        ));
        assert!(!verify_request(
            device.spki(),
            &pin,
            "/relay/v2/poll",
            1_000,
            &nonce,
            body,
            &sig
        ));
        assert!(!verify_request(
            device.spki(),
            &pin,
            "/relay/v2/rpc",
            1_000,
            &nonce,
            b"tampered",
            &sig
        ));
        assert!(!verify_request(
            device.spki(),
            &pin,
            "/relay/v2/rpc",
            2_000,
            &nonce,
            body,
            &sig
        ));
    }

    #[test]
    fn replay_guard_rejects_duplicate_and_skewed_timestamps() {
        let guard = ReplayGuard::new();
        let nonce = [1_u8; 16];
        let now = 10_000_000;
        assert!(guard.accept("dev", nonce, now, now));
        assert!(!guard.accept("dev", nonce, now, now));
        assert!(guard.accept("dev", [2_u8; 16], now, now));
        assert!(!guard.accept("dev", [3_u8; 16], now + CLOCK_SKEW_MS + 1, now));
        assert!(!guard.accept(
            "dev",
            [4_u8; 16],
            now.saturating_sub(CLOCK_SKEW_MS + 1),
            now
        ));
    }

    #[test]
    fn response_signature_binds_request_nonce_and_status() {
        let dir = TempDir::new();
        let relay = RelayIdentity::generate_or_load(&dir.0.join("relay.pkcs8")).unwrap();
        let nonce = [8_u8; 16];
        let body = b"ok";
        let sig = sign_response(&relay, &nonce, 200, body).unwrap();
        assert!(verify_response(relay.spki(), &nonce, 200, body, &sig));
        assert!(!verify_response(relay.spki(), &nonce, 500, body, &sig));
        assert!(!verify_response(relay.spki(), &[9_u8; 16], 200, body, &sig));
    }
}
