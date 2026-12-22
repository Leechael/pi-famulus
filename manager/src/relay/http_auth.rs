//! Per-request Ed25519 authentication and bounded replay guard for HTTP v2 / OHTTP.

use super::config::RelayIdentity;
use crate::intercom::mesh::identity::DeviceIdentity;
use crate::intercom::mesh::{handshake, identity};
use ring::rand::{SecureRandom, SystemRandom};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

pub(crate) const REQ_DOMAIN: &[u8] = b"pi-famulus/relay/http-req/v2";
pub(crate) const RES_DOMAIN: &[u8] = b"pi-famulus/relay/http-res/v1";
pub(crate) const STREAM_ITEM_DOMAIN: &[u8] = b"pi-famulus/relay/http-stream-item/v1";
pub(crate) const NONCE_LEN: usize = 16;
pub(crate) const CLOCK_SKEW_MS: u64 = identity::SKEW_MS;
/// A nonce is remembered for up to five minutes when clocks agree. The manager's
/// fixed timers alone make about 8 requests/s with a plaintext endpoint and a
/// pending endpoint receipt; messages, acks and receives come on top. This
/// allows a sustained 54 requests/s per device.
const PER_DEVICE_REPLAY_CAP: usize = 16_384;
/// 27 requests/s for each of 128 admitted devices, at roughly 100 bytes a nonce.
const GLOBAL_REPLAY_CAP: usize = 1_048_576;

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

fn put_len(out: &mut Vec<u8>, bytes: &[u8]) -> Option<()> {
    let len = u32::try_from(bytes.len()).ok()?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
    Some(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn request_transcript(
    relay_pin: &[u8; 32],
    method: &str,
    path: &str,
    root: &str,
    member_digest: &[u8; 32],
    ts_ms: u64,
    nonce: &[u8],
    body_digest: &[u8; 32],
    presentation_kind: &str,
    mesh_root: bool,
    lease: &str,
) -> Option<Vec<u8>> {
    let mut t = Vec::new();
    put_len(&mut t, relay_pin)?;
    put_len(&mut t, method.as_bytes())?;
    put_len(&mut t, path.as_bytes())?;
    put_len(&mut t, root.as_bytes())?;
    put_len(&mut t, member_digest)?;
    t.extend_from_slice(&ts_ms.to_be_bytes());
    put_len(&mut t, nonce)?;
    put_len(&mut t, body_digest)?;
    put_len(&mut t, presentation_kind.as_bytes())?;
    t.push(u8::from(mesh_root));
    put_len(&mut t, lease.as_bytes())?;
    Some(t)
}

pub(crate) fn response_transcript(
    req_nonce: &[u8],
    status: u16,
    body_digest: &[u8; 32],
) -> Option<Vec<u8>> {
    let mut t = Vec::new();
    put_len(&mut t, req_nonce)?;
    t.extend_from_slice(&status.to_be_bytes());
    put_len(&mut t, body_digest)?;
    Some(t)
}

pub(crate) fn stream_item_transcript(
    req_nonce: &[u8],
    seq: u64,
    item_digest: &[u8; 32],
) -> Option<Vec<u8>> {
    let mut t = Vec::new();
    put_len(&mut t, req_nonce)?;
    t.extend_from_slice(&seq.to_be_bytes());
    put_len(&mut t, item_digest)?;
    Some(t)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn sign_request(
    device: &DeviceIdentity,
    relay_pin: &[u8; 32],
    method: &str,
    path: &str,
    root: &str,
    member_bytes: &[u8],
    ts_ms: u64,
    nonce: &[u8],
    body: &[u8],
    presentation_kind: &str,
    mesh_root: bool,
    lease: &str,
) -> Result<[u8; 64], ()> {
    let transcript = request_transcript(
        relay_pin,
        method,
        path,
        root,
        &sha256(member_bytes),
        ts_ms,
        nonce,
        &sha256(body),
        presentation_kind,
        mesh_root,
        lease,
    )
    .ok_or(())?;
    device
        .sign(&signed_message(REQ_DOMAIN, &transcript))
        .map_err(|_| ())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_request(
    device_spki: &[u8],
    relay_pin: &[u8; 32],
    method: &str,
    path: &str,
    root: &str,
    member_bytes: &[u8],
    ts_ms: u64,
    nonce: &[u8],
    body: &[u8],
    presentation_kind: &str,
    mesh_root: bool,
    lease: &str,
    signature: &[u8],
) -> bool {
    let Some(transcript) = request_transcript(
        relay_pin,
        method,
        path,
        root,
        &sha256(member_bytes),
        ts_ms,
        nonce,
        &sha256(body),
        presentation_kind,
        mesh_root,
        lease,
    ) else {
        return false;
    };
    super::app_auth::verify_ed25519(device_spki, REQ_DOMAIN, &transcript, signature)
}

pub(crate) fn sign_response(
    relay: &RelayIdentity,
    req_nonce: &[u8],
    status: u16,
    body: &[u8],
) -> Result<[u8; 64], std::io::Error> {
    let transcript = response_transcript(req_nonce, status, &sha256(body))
        .ok_or_else(|| std::io::Error::other("invalid response transcript"))?;
    relay.sign_domain(RES_DOMAIN, &transcript)
}

pub(crate) fn verify_response(
    relay_spki: &[u8],
    req_nonce: &[u8],
    status: u16,
    body: &[u8],
    signature: &[u8],
) -> bool {
    let Some(transcript) = response_transcript(req_nonce, status, &sha256(body)) else {
        return false;
    };
    super::app_auth::verify_ed25519(relay_spki, RES_DOMAIN, &transcript, signature)
}

pub(crate) fn sign_stream_item(
    relay: &RelayIdentity,
    req_nonce: &[u8],
    seq: u64,
    item_bytes: &[u8],
) -> Result<[u8; 64], std::io::Error> {
    let transcript = stream_item_transcript(req_nonce, seq, &sha256(item_bytes))
        .ok_or_else(|| std::io::Error::other("invalid stream item transcript"))?;
    relay.sign_domain(STREAM_ITEM_DOMAIN, &transcript)
}

pub(crate) fn verify_stream_item(
    relay_spki: &[u8],
    req_nonce: &[u8],
    seq: u64,
    item_bytes: &[u8],
    signature: &[u8],
) -> bool {
    let Some(transcript) = stream_item_transcript(req_nonce, seq, &sha256(item_bytes)) else {
        return false;
    };
    super::app_auth::verify_ed25519(relay_spki, STREAM_ITEM_DOMAIN, &transcript, signature)
}

pub(crate) fn encode_b64(bytes: &[u8]) -> String {
    handshake::base64_encode(bytes)
}

pub(crate) fn decode_b64(value: &str) -> Option<Vec<u8>> {
    handshake::base64_decode(value)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Replay {
    Fresh,
    /// Seen before, or outside the accepted clock window. Says nothing about
    /// the device's membership.
    Rejected,
    /// The quota is used up; the request may be retried later.
    Exhausted,
}

type NonceKey = [u8; 16];

/// Bounded in-memory replay cache of `(device_id, nonce)` digests, evicted in
/// order of expiry, and per-device quotas so one abusive peer cannot
/// exhaust the global cache.
pub(crate) struct ReplayGuard {
    inner: std::sync::Mutex<ReplayInner>,
    per_device_cap: usize,
    global_cap: usize,
}

struct ReplayInner {
    /// Ordered by expiry: clocks differ, so arrival order is not enough.
    expiry: BTreeMap<(u64, NonceKey), Arc<str>>,
    seen: HashSet<NonceKey>,
    counts: HashMap<Arc<str>, usize>,
}

fn nonce_key(device_id: &str, nonce: &[u8; NONCE_LEN]) -> NonceKey {
    let digest = sha256(&[nonce.as_slice(), device_id.as_bytes()].concat());
    digest[..16].try_into().expect("16-byte digest prefix")
}

impl ReplayGuard {
    pub(crate) fn new() -> Self {
        Self::with_caps(PER_DEVICE_REPLAY_CAP, GLOBAL_REPLAY_CAP)
    }

    pub(crate) fn with_caps(per_device_cap: usize, global_cap: usize) -> Self {
        Self {
            inner: std::sync::Mutex::new(ReplayInner {
                expiry: BTreeMap::new(),
                seen: HashSet::new(),
                counts: HashMap::new(),
            }),
            per_device_cap,
            global_cap,
        }
    }

    pub(crate) fn accept(
        &self,
        device_id: &str,
        nonce: [u8; NONCE_LEN],
        ts_ms: u64,
        now_ms: u64,
    ) -> Replay {
        if ts_ms.abs_diff(now_ms) > CLOCK_SKEW_MS {
            return Replay::Rejected;
        }
        let Ok(mut inner) = self.inner.lock() else {
            return Replay::Exhausted;
        };
        inner.gc(now_ms);
        let key = nonce_key(device_id, &nonce);
        if inner.seen.contains(&key) {
            return Replay::Rejected;
        }
        let (device, count) = match inner.counts.get_key_value(device_id) {
            Some((device, count)) => (Arc::clone(device), *count),
            None => (Arc::from(device_id), 0),
        };
        if inner.seen.len() >= self.global_cap || count >= self.per_device_cap {
            return Replay::Exhausted;
        }
        inner.seen.insert(key);
        inner.counts.insert(Arc::clone(&device), count + 1);
        inner
            .expiry
            .insert((ts_ms.saturating_add(CLOCK_SKEW_MS), key), device);
        Replay::Fresh
    }
}

impl ReplayInner {
    fn gc(&mut self, now_ms: u64) {
        while let Some(entry) = self.expiry.first_entry() {
            if entry.key().0 >= now_ms {
                break;
            }
            let ((_, key), device) = entry.remove_entry();
            self.seen.remove(&key);
            if let Some(count) = self.counts.get_mut(&device) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.counts.remove(&device);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intercom::mesh::identity::RootAuthority;

    fn mesh_device() -> (DeviceIdentity, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("http-auth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let mesh = RootAuthority::init(&dir.join("mesh"), "machine", 1_000_000, 100_000).unwrap();
        (mesh.device, dir)
    }

    #[test]
    fn request_signature_binds_all_fields() {
        let (device, dir) = mesh_device();
        let pin = [9_u8; 32];
        let nonce = [3_u8; 16];
        let member = b"member-v1";
        let body = b"{\"type\":\"list\"}";
        let sig = sign_request(
            &device,
            &pin,
            "POST",
            "/relay/v2/rpc",
            "root-fp",
            member,
            1_000,
            &nonce,
            body,
            "",
            false,
            "lease-1",
        )
        .unwrap();
        assert!(verify_request(
            device.spki(),
            &pin,
            "POST",
            "/relay/v2/rpc",
            "root-fp",
            member,
            1_000,
            &nonce,
            body,
            "",
            false,
            "lease-1",
            &sig
        ));
        // Flipped mesh_root, method, path, member, or body all fail.
        assert!(!verify_request(
            device.spki(),
            &pin,
            "POST",
            "/relay/v2/rpc",
            "root-fp",
            member,
            1_000,
            &nonce,
            body,
            "",
            true,
            "lease-1",
            &sig
        ));
        assert!(!verify_request(
            device.spki(),
            &pin,
            "GET",
            "/relay/v2/rpc",
            "root-fp",
            member,
            1_000,
            &nonce,
            body,
            "",
            false,
            "lease-1",
            &sig
        ));
        assert!(!verify_request(
            device.spki(),
            &pin,
            "POST",
            "/relay/v2/poll",
            "root-fp",
            member,
            1_000,
            &nonce,
            body,
            "",
            false,
            "lease-1",
            &sig
        ));
        assert!(!verify_request(
            device.spki(),
            &pin,
            "POST",
            "/relay/v2/rpc",
            "root-fp",
            b"other-member",
            1_000,
            &nonce,
            body,
            "",
            false,
            "lease-1",
            &sig
        ));
        assert!(!verify_request(
            device.spki(),
            &pin,
            "POST",
            "/relay/v2/rpc",
            "root-fp",
            member,
            1_000,
            &nonce,
            body,
            "",
            false,
            "lease-2",
            &sig
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_guard_separates_replays_from_exhausted_quota() {
        let guard = ReplayGuard::with_caps(2, 3);
        let now = 10_000_000;
        assert_eq!(guard.accept("dev-a", [1; 16], now, now), Replay::Fresh);
        assert_eq!(guard.accept("dev-a", [1; 16], now, now), Replay::Rejected);
        assert_eq!(guard.accept("dev-a", [2; 16], now, now), Replay::Fresh);
        // The per-device cap stops dev-a, but a replay is still a replay.
        assert_eq!(guard.accept("dev-a", [3; 16], now, now), Replay::Exhausted);
        assert_eq!(guard.accept("dev-a", [2; 16], now, now), Replay::Rejected);
        // The same nonce from another device is unrelated.
        assert_eq!(guard.accept("dev-b", [1; 16], now, now), Replay::Fresh);
        // The global cap bounds everyone.
        assert_eq!(guard.accept("dev-b", [2; 16], now, now), Replay::Exhausted);
        // After the window elapses, dev-a can send again.
        let later = now + CLOCK_SKEW_MS + 1;
        assert_eq!(guard.accept("dev-a", [4; 16], later, later), Replay::Fresh);
        let skewed = later + CLOCK_SKEW_MS + 1;
        assert_eq!(
            guard.accept("dev-a", [5; 16], skewed, later),
            Replay::Rejected
        );
    }

    #[test]
    fn one_fast_clock_does_not_delay_the_expiry_of_other_nonces() {
        let guard = ReplayGuard::with_caps(8, 2);
        let now = 10_000_000;
        assert_eq!(
            guard.accept("fast", [1; 16], now + CLOCK_SKEW_MS, now),
            Replay::Fresh
        );
        assert_eq!(guard.accept("exact", [1; 16], now, now), Replay::Fresh);
        let later = now + CLOCK_SKEW_MS + 1;
        assert_eq!(guard.accept("exact", [2; 16], later, later), Replay::Fresh);
    }

    #[test]
    fn replay_quota_covers_a_busy_device_for_the_whole_window() {
        let guard = ReplayGuard::new();
        // 25 requests/s for ten minutes.
        for index in 0..15_000_u64 {
            let now = 10_000_000 + index * 40;
            let mut nonce = [0; 16];
            nonce[..8].copy_from_slice(&index.to_be_bytes());
            assert_eq!(guard.accept("busy", nonce, now, now), Replay::Fresh);
        }
    }

    #[test]
    fn response_and_stream_item_signatures_bind_nonce_and_seq() {
        let dir = std::env::temp_dir().join(format!("http-auth-r-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let relay = RelayIdentity::generate_or_load(&dir.join("relay.pkcs8")).unwrap();
        let nonce = [8_u8; 16];
        let sig = sign_response(&relay, &nonce, 200, b"ok").unwrap();
        assert!(verify_response(relay.spki(), &nonce, 200, b"ok", &sig));
        assert!(!verify_response(relay.spki(), &nonce, 500, b"ok", &sig));
        assert!(!verify_response(relay.spki(), &[9; 16], 200, b"ok", &sig));

        let item_sig = sign_stream_item(&relay, &nonce, 7, b"line").unwrap();
        assert!(verify_stream_item(
            relay.spki(),
            &nonce,
            7,
            b"line",
            &item_sig
        ));
        assert!(!verify_stream_item(
            relay.spki(),
            &nonce,
            8,
            b"line",
            &item_sig
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
