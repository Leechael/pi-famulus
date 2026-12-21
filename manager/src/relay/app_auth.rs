//! Application-layer bidirectional Challenge-Response for proxy / HTTPS-WS.
#![allow(dead_code)]
//! Domain-separated Ed25519 proofs; never trusts reverse-proxy identity headers.
use crate::intercom::mesh::{handshake, identity};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{UnparsedPublicKey, ED25519};

pub(crate) const NONCE_LEN: usize = 32;
pub(crate) const SERVER_AUTH_DOMAIN: &[u8] = b"pi-famulus/relay/ws-server-auth/v1";
pub(crate) const CLIENT_AUTH_DOMAIN: &[u8] = b"pi-famulus/relay/ws-client-auth/v1";

pub(crate) fn random_nonce() -> Result<[u8; NONCE_LEN], ()> {
    let mut nonce = [0_u8; NONCE_LEN];
    SystemRandom::new().fill(&mut nonce).map_err(|_| ())?;
    Ok(nonce)
}

pub(crate) fn encode_nonce(nonce: &[u8; NONCE_LEN]) -> String {
    handshake::base64_encode(nonce)
}

pub(crate) fn decode_nonce(value: &str) -> Option<[u8; NONCE_LEN]> {
    let bytes = handshake::base64_decode(value)?;
    bytes.try_into().ok()
}

fn signed_message(domain: &[u8], transcript: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(domain.len() + 1 + transcript.len());
    message.extend_from_slice(domain);
    message.push(0);
    message.extend_from_slice(transcript);
    message
}

fn put_len(out: &mut Vec<u8>, bytes: &[u8]) -> bool {
    let Ok(len) = u32::try_from(bytes.len()) else {
        return false;
    };
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
    true
}

pub(crate) fn server_transcript(
    client_nonce: &[u8],
    server_nonce: &[u8],
    relay_spki: &[u8],
    host: &str,
) -> Option<Vec<u8>> {
    let mut transcript = Vec::new();
    if !(put_len(&mut transcript, client_nonce)
        && put_len(&mut transcript, server_nonce)
        && put_len(&mut transcript, relay_spki)
        && put_len(&mut transcript, host.as_bytes()))
    {
        return None;
    }
    Some(transcript)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn client_transcript(
    client_nonce: &[u8],
    server_nonce: &[u8],
    relay_spki: &[u8],
    root: &str,
    member_digest: &[u8; 32],
    presentation_kind: &str,
    host: &str,
    mesh_root: bool,
) -> Option<Vec<u8>> {
    let mut transcript = Vec::new();
    if !(put_len(&mut transcript, client_nonce)
        && put_len(&mut transcript, server_nonce)
        && put_len(&mut transcript, relay_spki)
        && put_len(&mut transcript, root.as_bytes())
        && put_len(&mut transcript, member_digest)
        && put_len(&mut transcript, presentation_kind.as_bytes())
        && put_len(&mut transcript, host.as_bytes()))
    {
        return None;
    }
    transcript.push(u8::from(mesh_root));
    Some(transcript)
}

pub(crate) fn member_digest(member_bytes: &[u8]) -> [u8; 32] {
    identity::mesh_id(member_bytes)
}

pub(crate) fn verify_ed25519(
    spki: &[u8],
    domain: &[u8],
    transcript: &[u8],
    signature: &[u8],
) -> bool {
    let Some(raw) = identity::raw_from_spki(spki) else {
        return false;
    };
    if signature.len() != 64 {
        return false;
    }
    UnparsedPublicKey::new(&ED25519, raw)
        .verify(&signed_message(domain, transcript), signature)
        .is_ok()
}

pub(crate) fn pin_matches(relay_spki: &[u8], pin: [u8; 32]) -> bool {
    identity::mesh_id(relay_spki) == pin
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::config::RelayIdentity;

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("app-auth-{}", uuid::Uuid::new_v4()));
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
    fn server_challenge_roundtrip_and_pin_bind() {
        let dir = TempDir::new();
        let relay = RelayIdentity::generate_or_load(&dir.0.join("relay.pkcs8")).unwrap();
        let client_nonce = random_nonce().unwrap();
        let server_nonce = random_nonce().unwrap();
        let authority = "relay.example.com";
        let transcript =
            server_transcript(&client_nonce, &server_nonce, relay.spki(), authority).unwrap();
        let sig = relay.sign_domain(SERVER_AUTH_DOMAIN, &transcript).unwrap();
        assert!(verify_ed25519(
            relay.spki(),
            SERVER_AUTH_DOMAIN,
            &transcript,
            &sig
        ));
        assert!(pin_matches(relay.spki(), identity::mesh_id(relay.spki())));
        let other =
            server_transcript(&client_nonce, &server_nonce, relay.spki(), "evil.example").unwrap();
        assert!(!verify_ed25519(
            relay.spki(),
            SERVER_AUTH_DOMAIN,
            &other,
            &sig
        ));
    }

    #[test]
    fn client_auth_rejects_mutated_host_or_member() {
        let dir = TempDir::new();
        let device = RelayIdentity::generate_or_load(&dir.0.join("device.pkcs8")).unwrap();
        let client_nonce = [1_u8; 32];
        let server_nonce = [2_u8; 32];
        let relay_spki = [3_u8; 44];
        let member = b"member-bytes";
        let digest = member_digest(member);
        let transcript = client_transcript(
            &client_nonce,
            &server_nonce,
            &relay_spki,
            "aabb",
            &digest,
            "",
            "relay.example.com",
            false,
        )
        .unwrap();
        let sig = device.sign_domain(CLIENT_AUTH_DOMAIN, &transcript).unwrap();
        assert!(verify_ed25519(
            device.spki(),
            CLIENT_AUTH_DOMAIN,
            &transcript,
            &sig
        ));
        let tampered = client_transcript(
            &client_nonce,
            &server_nonce,
            &relay_spki,
            "aabb",
            &digest,
            "",
            "evil.example.com",
            false,
        )
        .unwrap();
        assert!(!verify_ed25519(
            device.spki(),
            CLIENT_AUTH_DOMAIN,
            &tampered,
            &sig
        ));
        let other_member = client_transcript(
            &client_nonce,
            &server_nonce,
            &relay_spki,
            "aabb",
            &member_digest(b"other"),
            "",
            "relay.example.com",
            false,
        )
        .unwrap();
        let flipped_role = client_transcript(
            &client_nonce,
            &server_nonce,
            &relay_spki,
            "aabb",
            &digest,
            "",
            "relay.example.com",
            true,
        )
        .unwrap();
        assert!(!verify_ed25519(
            device.spki(),
            CLIENT_AUTH_DOMAIN,
            &flipped_role,
            &sig
        ));
        assert!(!verify_ed25519(
            device.spki(),
            CLIENT_AUTH_DOMAIN,
            &other_member,
            &sig
        ));
    }

    #[test]
    fn nonce_codec_is_strict_32_bytes() {
        let nonce = [7_u8; 32];
        let encoded = encode_nonce(&nonce);
        assert_eq!(decode_nonce(&encoded), Some(nonce));
        assert!(decode_nonce("AAAA").is_none());
        assert!(decode_nonce("%%%%").is_none());
    }
}
