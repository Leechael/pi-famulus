//! Pure-Rust TLS 1.3 hybrid post-quantum key exchange (`X25519MLKEM768`).
//!
//! Implements IETF `draft-ietf-tls-ecdhe-mlkem` (`NamedGroup::X25519MLKEM768`, `0x11ec`)
//! by combining `ml-kem` (ML-KEM-768) with `rustls::crypto::ring::kx_group::X25519`.
//!
//! Wire layout (`post_quantum_first: true`):
//! - Client key share: `mlkem_ek (1184 B) || x25519_pub (32 B)` = `1216 B`
//! - Server key share: `mlkem_ct (1088 B) || x25519_pub (32 B)` = `1120 B`
//! - Shared secret:    `mlkem_ss (32 B)   || x25519_ss (32 B)`  = `64 B`

use ml_kem::kem::{Decapsulate, Encapsulate, Kem};
use ml_kem::{DecapsulationKey768, EncapsulationKey768, KeyExport, MlKem768, TryKeyInit};
use rustls::crypto::ring::kx_group::{SECP256R1, SECP384R1, X25519};
use rustls::crypto::{
    ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup,
};
use rustls::ffdhe_groups::FfdheGroup;
use rustls::{CommonState, Error, NamedGroup, PeerMisbehaved, ProtocolVersion};
use zeroize::Zeroize;

const MLKEM768_EK_LEN: usize = 1184;
const MLKEM768_CT_LEN: usize = 1088;
const MLKEM768_SS_LEN: usize = 32;
const X25519_PUB_LEN: usize = 32;
const X25519_SS_LEN: usize = 32;
const HYBRID_CLIENT_SHARE_LEN: usize = MLKEM768_EK_LEN + X25519_PUB_LEN; // 1216
const HYBRID_SERVER_SHARE_LEN: usize = MLKEM768_CT_LEN + X25519_PUB_LEN; // 1120
const HYBRID_SS_LEN: usize = MLKEM768_SS_LEN + X25519_SS_LEN; // 64

/// Hybrid post-quantum key exchange group `X25519MLKEM768` (`0x11ec`).
pub static X25519MLKEM768: &'static dyn SupportedKxGroup = &X25519MlKem768Group;

#[derive(Debug)]
struct X25519MlKem768Group;

impl SupportedKxGroup for X25519MlKem768Group {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let (mlkem_dk, mlkem_ek) = MlKem768::generate_keypair();
        let x25519 = X25519.start()?;

        let mlkem_ek_bytes = mlkem_ek.to_bytes();
        let mut combined_pub_key = Vec::with_capacity(HYBRID_CLIENT_SHARE_LEN);
        combined_pub_key.extend_from_slice(&mlkem_ek_bytes);
        combined_pub_key.extend_from_slice(x25519.pub_key());

        Ok(Box::new(ActiveX25519MlKem768 {
            mlkem_dk,
            x25519,
            combined_pub_key,
        }))
    }

    fn start_and_complete(&self, client_pub_key: &[u8]) -> Result<CompletedKeyExchange, Error> {
        if client_pub_key.len() != HYBRID_CLIENT_SHARE_LEN {
            return Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare));
        }
        let (mlkem_ek_bytes, x25519_pub) = client_pub_key.split_at(MLKEM768_EK_LEN);

        let ek = EncapsulationKey768::new_from_slice(mlkem_ek_bytes)
            .map_err(|_| Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))?;
        let (ct, mut mlkem_ss) = ek.encapsulate();
        let x25519_res = X25519.start_and_complete(x25519_pub)?;
        if x25519_res.secret.secret_bytes().len() != X25519_SS_LEN {
            mlkem_ss.as_mut_slice().zeroize();
            return Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare));
        }

        let mut pub_key = Vec::with_capacity(HYBRID_SERVER_SHARE_LEN);
        pub_key.extend_from_slice(&ct);
        pub_key.extend_from_slice(&x25519_res.pub_key);

        let mut concat = [0u8; HYBRID_SS_LEN];
        concat[..MLKEM768_SS_LEN].copy_from_slice(&mlkem_ss);
        concat[MLKEM768_SS_LEN..].copy_from_slice(x25519_res.secret.secret_bytes());
        let secret = SharedSecret::from(&concat[..]);
        concat.zeroize();
        mlkem_ss.as_mut_slice().zeroize();

        Ok(CompletedKeyExchange {
            group: NamedGroup::X25519MLKEM768,
            pub_key,
            secret,
        })
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    fn fips(&self) -> bool {
        false
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

struct ActiveX25519MlKem768 {
    mlkem_dk: DecapsulationKey768,
    x25519: Box<dyn ActiveKeyExchange>,
    combined_pub_key: Vec<u8>,
}

impl ActiveKeyExchange for ActiveX25519MlKem768 {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, Error> {
        if peer_pub_key.len() != HYBRID_SERVER_SHARE_LEN {
            return Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare));
        }
        let (ct_bytes, x25519_pub) = peer_pub_key.split_at(MLKEM768_CT_LEN);

        let mut mlkem_ss = self
            .mlkem_dk
            .decapsulate_slice(ct_bytes)
            .map_err(|_| Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))?;
        let x25519_ss = self.x25519.complete(x25519_pub)?;
        if x25519_ss.secret_bytes().len() != X25519_SS_LEN {
            mlkem_ss.as_mut_slice().zeroize();
            return Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare));
        }

        let mut concat = [0u8; HYBRID_SS_LEN];
        concat[..MLKEM768_SS_LEN].copy_from_slice(&mlkem_ss);
        concat[MLKEM768_SS_LEN..].copy_from_slice(x25519_ss.secret_bytes());
        let secret = SharedSecret::from(&concat[..]);
        concat.zeroize();
        mlkem_ss.as_mut_slice().zeroize();

        Ok(secret)
    }

    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((self.x25519.group(), self.x25519.pub_key()))
    }

    fn complete_hybrid_component(
        self: Box<Self>,
        peer_pub_key: &[u8],
    ) -> Result<SharedSecret, Error> {
        self.x25519.complete(peer_pub_key)
    }

    fn pub_key(&self) -> &[u8] {
        &self.combined_pub_key
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

/// Returns a `ring`-backed `CryptoProvider` with `X25519MLKEM768` preferred first,
/// followed by `X25519`, `secp256r1`, and `secp384r1` for classical fallback.
pub fn pqc_ring_provider() -> CryptoProvider {
    #[allow(deprecated)]
    let mut provider = rustls::crypto::ring::default_provider();
    provider.kx_groups = vec![X25519MLKEM768, X25519, SECP256R1, SECP384R1];
    provider
}

/// Formats the negotiated TLS key exchange group from a `rustls::CommonState`,
/// returning `""` if no key exchange has completed.
pub fn format_kx_group(conn: &CommonState) -> String {
    match conn.negotiated_key_exchange_group() {
        Some(group) => format!("{:?}", group.name()),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x25519mlkem768_round_trip_matches_shared_secret() {
        assert_eq!(X25519MLKEM768.name(), NamedGroup::X25519MLKEM768);
        assert!(X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_3));
        assert!(!X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_2));
        assert!(!X25519MLKEM768.fips());

        let client = X25519MLKEM768.start().expect("client start");
        assert_eq!(client.group(), NamedGroup::X25519MLKEM768);
        assert_eq!(client.pub_key().len(), 1216);

        let server = X25519MLKEM768
            .start_and_complete(client.pub_key())
            .expect("server start_and_complete");
        assert_eq!(server.group, NamedGroup::X25519MLKEM768);
        assert_eq!(server.pub_key.len(), 1120);
        assert_eq!(server.secret.secret_bytes().len(), 64);

        let client_secret = client.complete(&server.pub_key).expect("client complete");
        assert_eq!(client_secret.secret_bytes().len(), 64);
        assert_eq!(client_secret.secret_bytes(), server.secret.secret_bytes());
    }

    #[test]
    fn x25519mlkem768_rejects_invalid_key_share_lengths() {
        let client = X25519MLKEM768.start().expect("client start");
        let short_server = vec![0u8; 1119];
        let err = match client.complete(&short_server) {
            Ok(_) => panic!("expected InvalidKeyShare for short server share"),
            Err(err) => err,
        };
        assert_eq!(err, Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare));

        let client2 = X25519MLKEM768.start().expect("client start");
        let long_server = vec![0u8; 1121];
        let err = match client2.complete(&long_server) {
            Ok(_) => panic!("expected InvalidKeyShare for long server share"),
            Err(err) => err,
        };
        assert_eq!(err, Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare));

        for bad_len in [0, 1184, 1215, 1217] {
            let bad_client = vec![0u8; bad_len];
            let err = match X25519MLKEM768.start_and_complete(&bad_client) {
                Ok(_) => panic!("expected InvalidKeyShare for client len {bad_len}"),
                Err(err) => err,
            };
            assert_eq!(err, Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare));
        }
    }
}
