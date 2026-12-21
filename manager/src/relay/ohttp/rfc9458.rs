//! RFC 9458 Oblivious HTTP request/response encapsulation.
#![allow(dead_code)]
use super::key_config::{
    x25519_private, x25519_public, KeyConfig, AEAD_AES128_GCM, AEAD_AES256_GCM,
    AEAD_CHACHA20POLY1305, KDF_HKDF_SHA256, KEM_X25519,
};
use hpke::{
    aead::{AeadCtxR, AeadCtxS, AesGcm128, AesGcm256, ChaCha20Poly1305},
    kdf::HkdfSha256,
    kem::{Kem as KemTrait, X25519HkdfSha256},
    setup_receiver, setup_sender, Deserializable, OpModeR, OpModeS, Serializable,
};
use ring::aead::{
    Aad, LessSafeKey, Nonce, UnboundKey, AES_128_GCM, AES_256_GCM, CHACHA20_POLY1305,
};
use ring::hkdf::{KeyType, Okm, Prk, Salt, HKDF_SHA256};
use ring::rand::{SecureRandom, SystemRandom};

const REQ_INFO: &[u8] = b"message/bhttp request";
const RES_INFO: &[u8] = b"message/bhttp response";
const HDR_LEN: usize = 7;
const X25519_ENC_LEN: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OhttpError {
    Invalid,
    Crypto,
    Unsupported,
}

#[derive(Clone, Copy)]
struct AeadParams {
    id: u16,
    nk: usize,
    nn: usize,
    tag: usize,
    algorithm: &'static ring::aead::Algorithm,
}

fn aead_params(id: u16) -> Result<AeadParams, OhttpError> {
    match id {
        AEAD_AES128_GCM => Ok(AeadParams {
            id,
            nk: 16,
            nn: 12,
            tag: 16,
            algorithm: &AES_128_GCM,
        }),
        AEAD_AES256_GCM => Ok(AeadParams {
            id,
            nk: 32,
            nn: 12,
            tag: 16,
            algorithm: &AES_256_GCM,
        }),
        AEAD_CHACHA20POLY1305 => Ok(AeadParams {
            id,
            nk: 32,
            nn: 12,
            tag: 16,
            algorithm: &CHACHA20_POLY1305,
        }),
        _ => Err(OhttpError::Unsupported),
    }
}

fn nonce_len(aead: u16) -> Result<usize, OhttpError> {
    Ok(aead_params(aead)?.nn.max(aead_params(aead)?.nk))
}

struct Len(usize);
impl KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn hkdf_expand(prk: &Prk, info: &[u8], out: &mut [u8]) -> Result<(), OhttpError> {
    let info_slice = [info];
    let okm: Okm<Len> = prk
        .expand(&info_slice, Len(out.len()))
        .map_err(|_| OhttpError::Crypto)?;
    okm.fill(out).map_err(|_| OhttpError::Crypto)
}

fn derive_response_key(
    enc: &[u8],
    response_nonce: &[u8],
    secret: &[u8],
    aead: AeadParams,
) -> Result<(Vec<u8>, Vec<u8>), OhttpError> {
    let mut salt = Vec::with_capacity(enc.len() + response_nonce.len());
    salt.extend_from_slice(enc);
    salt.extend_from_slice(response_nonce);
    let prk = Salt::new(HKDF_SHA256, &salt).extract(secret);
    let mut key = vec![0_u8; aead.nk];
    let mut nonce = vec![0_u8; aead.nn];
    hkdf_expand(&prk, b"key", &mut key)?;
    hkdf_expand(&prk, b"nonce", &mut nonce)?;
    Ok((key, nonce))
}

fn aead_seal(
    params: AeadParams,
    key: &[u8],
    nonce: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, OhttpError> {
    let unbound = UnboundKey::new(params.algorithm, key).map_err(|_| OhttpError::Crypto)?;
    let key = LessSafeKey::new(unbound);
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| OhttpError::Crypto)?;
    let mut buf = plaintext.to_vec();
    key.seal_in_place_append_tag(nonce, Aad::from(aad), &mut buf)
        .map_err(|_| OhttpError::Crypto)?;
    Ok(buf)
}

fn aead_open(
    params: AeadParams,
    key: &[u8],
    nonce: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, OhttpError> {
    let unbound = UnboundKey::new(params.algorithm, key).map_err(|_| OhttpError::Crypto)?;
    let key = LessSafeKey::new(unbound);
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| OhttpError::Crypto)?;
    let mut buf = ciphertext.to_vec();
    let plain = key
        .open_in_place(nonce, Aad::from(aad), &mut buf)
        .map_err(|_| OhttpError::Crypto)?;
    Ok(plain.to_vec())
}

#[allow(clippy::type_complexity)]
fn parse_header(enc_request: &[u8]) -> Result<(u8, u16, u16, u16, &[u8], &[u8]), OhttpError> {
    if enc_request.len() < HDR_LEN + X25519_ENC_LEN + 16 {
        return Err(OhttpError::Invalid);
    }
    let key_id = enc_request[0];
    let kem_id = u16::from_be_bytes(enc_request[1..3].try_into().unwrap());
    let kdf_id = u16::from_be_bytes(enc_request[3..5].try_into().unwrap());
    let aead_id = u16::from_be_bytes(enc_request[5..7].try_into().unwrap());
    if kem_id != KEM_X25519 || kdf_id != KDF_HKDF_SHA256 {
        return Err(OhttpError::Unsupported);
    }
    let enc = &enc_request[HDR_LEN..HDR_LEN + X25519_ENC_LEN];
    let ct = &enc_request[HDR_LEN + X25519_ENC_LEN..];
    Ok((key_id, kem_id, kdf_id, aead_id, enc, ct))
}

fn build_header(key_id: u8, kem_id: u16, kdf_id: u16, aead_id: u16) -> [u8; HDR_LEN] {
    let mut hdr = [0_u8; HDR_LEN];
    hdr[0] = key_id;
    hdr[1..3].copy_from_slice(&kem_id.to_be_bytes());
    hdr[3..5].copy_from_slice(&kdf_id.to_be_bytes());
    hdr[5..7].copy_from_slice(&aead_id.to_be_bytes());
    hdr
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum SenderHpke {
    Aes128(AeadCtxS<AesGcm128, HkdfSha256, X25519HkdfSha256>),
    Aes256(AeadCtxS<AesGcm256, HkdfSha256, X25519HkdfSha256>),
    ChaCha(AeadCtxS<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>),
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum ReceiverHpke {
    Aes128(AeadCtxR<AesGcm128, HkdfSha256, X25519HkdfSha256>),
    Aes256(AeadCtxR<AesGcm256, HkdfSha256, X25519HkdfSha256>),
    ChaCha(AeadCtxR<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>),
}

impl SenderHpke {
    pub(crate) fn seal(&mut self, aad: &[u8], pt: &[u8]) -> Result<Vec<u8>, OhttpError> {
        match self {
            Self::Aes128(ctx) => ctx.seal(pt, aad).map_err(|_| OhttpError::Crypto),
            Self::Aes256(ctx) => ctx.seal(pt, aad).map_err(|_| OhttpError::Crypto),
            Self::ChaCha(ctx) => ctx.seal(pt, aad).map_err(|_| OhttpError::Crypto),
        }
    }
    pub(crate) fn export(&self, info: &[u8], out: &mut [u8]) -> Result<(), OhttpError> {
        match self {
            Self::Aes128(ctx) => ctx.export(info, out).map_err(|_| OhttpError::Crypto),
            Self::Aes256(ctx) => ctx.export(info, out).map_err(|_| OhttpError::Crypto),
            Self::ChaCha(ctx) => ctx.export(info, out).map_err(|_| OhttpError::Crypto),
        }
    }
}

impl ReceiverHpke {
    pub(crate) fn open(&mut self, aad: &[u8], ct: &[u8]) -> Result<Vec<u8>, OhttpError> {
        match self {
            Self::Aes128(ctx) => ctx.open(ct, aad).map_err(|_| OhttpError::Crypto),
            Self::Aes256(ctx) => ctx.open(ct, aad).map_err(|_| OhttpError::Crypto),
            Self::ChaCha(ctx) => ctx.open(ct, aad).map_err(|_| OhttpError::Crypto),
        }
    }
    pub(crate) fn export(&self, info: &[u8], out: &mut [u8]) -> Result<(), OhttpError> {
        match self {
            Self::Aes128(ctx) => ctx.export(info, out).map_err(|_| OhttpError::Crypto),
            Self::Aes256(ctx) => ctx.export(info, out).map_err(|_| OhttpError::Crypto),
            Self::ChaCha(ctx) => ctx.export(info, out).map_err(|_| OhttpError::Crypto),
        }
    }
}

fn setup_s(
    aead_id: u16,
    pk: &<X25519HkdfSha256 as KemTrait>::PublicKey,
    info: &[u8],
) -> Result<(Vec<u8>, SenderHpke), OhttpError> {
    match aead_id {
        AEAD_AES128_GCM => {
            let (enc, ctx) =
                setup_sender::<AesGcm128, HkdfSha256, X25519HkdfSha256>(&OpModeS::Base, pk, info)
                    .map_err(|_| OhttpError::Crypto)?;
            Ok((enc.to_bytes().to_vec(), SenderHpke::Aes128(ctx)))
        }
        AEAD_AES256_GCM => {
            let (enc, ctx) =
                setup_sender::<AesGcm256, HkdfSha256, X25519HkdfSha256>(&OpModeS::Base, pk, info)
                    .map_err(|_| OhttpError::Crypto)?;
            Ok((enc.to_bytes().to_vec(), SenderHpke::Aes256(ctx)))
        }
        AEAD_CHACHA20POLY1305 => {
            let (enc, ctx) = setup_sender::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
                &OpModeS::Base,
                pk,
                info,
            )
            .map_err(|_| OhttpError::Crypto)?;
            Ok((enc.to_bytes().to_vec(), SenderHpke::ChaCha(ctx)))
        }
        _ => Err(OhttpError::Unsupported),
    }
}

fn setup_r(
    aead_id: u16,
    sk: &<X25519HkdfSha256 as KemTrait>::PrivateKey,
    enc: &[u8],
    info: &[u8],
) -> Result<ReceiverHpke, OhttpError> {
    let enc = <X25519HkdfSha256 as KemTrait>::EncappedKey::from_bytes(enc)
        .map_err(|_| OhttpError::Invalid)?;
    match aead_id {
        AEAD_AES128_GCM => {
            let ctx = setup_receiver::<AesGcm128, HkdfSha256, X25519HkdfSha256>(
                &OpModeR::Base,
                sk,
                &enc,
                info,
            )
            .map_err(|_| OhttpError::Crypto)?;
            Ok(ReceiverHpke::Aes128(ctx))
        }
        AEAD_AES256_GCM => {
            let ctx = setup_receiver::<AesGcm256, HkdfSha256, X25519HkdfSha256>(
                &OpModeR::Base,
                sk,
                &enc,
                info,
            )
            .map_err(|_| OhttpError::Crypto)?;
            Ok(ReceiverHpke::Aes256(ctx))
        }
        AEAD_CHACHA20POLY1305 => {
            let ctx = setup_receiver::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
                &OpModeR::Base,
                sk,
                &enc,
                info,
            )
            .map_err(|_| OhttpError::Crypto)?;
            Ok(ReceiverHpke::ChaCha(ctx))
        }
        _ => Err(OhttpError::Unsupported),
    }
}

pub(crate) struct ClientExchange {
    enc: Vec<u8>,
    aead: AeadParams,
    ctx: SenderHpke,
}

impl ClientExchange {
    pub(crate) fn encapsulate(
        config: &KeyConfig,
        plaintext: &[u8],
    ) -> Result<(Vec<u8>, Self), OhttpError> {
        encapsulate_with_info(config, plaintext, REQ_INFO)
    }

    pub(crate) fn open_response(&self, enc_response: &[u8]) -> Result<Vec<u8>, OhttpError> {
        let n = nonce_len(self.aead.id)?;
        if enc_response.len() < n + self.aead.tag {
            return Err(OhttpError::Invalid);
        }
        let (nonce, ct) = enc_response.split_at(n);
        let mut secret = vec![0_u8; self.aead.nk];
        self.ctx.export(RES_INFO, &mut secret)?;
        let (key, aead_nonce) = derive_response_key(&self.enc, nonce, &secret, self.aead)?;
        aead_open(self.aead, &key, &aead_nonce, b"", ct)
    }
}

pub(crate) struct ServerExchange {
    enc: Vec<u8>,
    aead: AeadParams,
    ctx: ReceiverHpke,
}

impl ServerExchange {
    pub(crate) fn decapsulate(
        config: &KeyConfig,
        enc_request: &[u8],
    ) -> Result<(Vec<u8>, Self), OhttpError> {
        decapsulate_with_info(config, enc_request, REQ_INFO)
    }

    pub(crate) fn encapsulate_response(&self, plaintext: &[u8]) -> Result<Vec<u8>, OhttpError> {
        let n = nonce_len(self.aead.id)?;
        let mut response_nonce = vec![0_u8; n];
        SystemRandom::new()
            .fill(&mut response_nonce)
            .map_err(|_| OhttpError::Crypto)?;
        let mut secret = vec![0_u8; self.aead.nk];
        self.ctx.export(RES_INFO, &mut secret)?;
        let (key, aead_nonce) =
            derive_response_key(&self.enc, &response_nonce, &secret, self.aead)?;
        let ct = aead_seal(self.aead, &key, &aead_nonce, b"", plaintext)?;
        let mut out = response_nonce;
        out.extend_from_slice(&ct);
        Ok(out)
    }
}

fn encapsulate_with_info(
    config: &KeyConfig,
    plaintext: &[u8],
    info: &[u8],
) -> Result<(Vec<u8>, ClientExchange), OhttpError> {
    let (kdf_id, aead_id) = config.preferred_suite().ok_or(OhttpError::Unsupported)?;
    if config.kem_id != KEM_X25519 || kdf_id != KDF_HKDF_SHA256 {
        return Err(OhttpError::Unsupported);
    }
    let pk = x25519_public(&config.public_key).map_err(|_| OhttpError::Invalid)?;
    let hdr = build_header(config.key_id, config.kem_id, kdf_id, aead_id);
    let (enc, mut ctx) = setup_s(aead_id, &pk, info)?;
    let ct = ctx.seal(&hdr, plaintext)?;
    let mut wire = hdr.to_vec();
    wire.extend_from_slice(&enc);
    wire.extend_from_slice(&ct);
    Ok((
        wire,
        ClientExchange {
            enc,
            aead: aead_params(aead_id)?,
            ctx,
        },
    ))
}

fn decapsulate_with_info(
    config: &KeyConfig,
    enc_request: &[u8],
    info: &[u8],
) -> Result<(Vec<u8>, ServerExchange), OhttpError> {
    let (key_id, _kem, _kdf, aead_id, enc, ct) = parse_header(enc_request)?;
    if key_id != config.key_id {
        return Err(OhttpError::Invalid);
    }
    let sk = config
        .private_key
        .as_deref()
        .ok_or(OhttpError::Invalid)
        .and_then(|b| x25519_private(b).map_err(|_| OhttpError::Invalid))?;
    let hdr = &enc_request[..HDR_LEN];
    let mut ctx = setup_r(aead_id, &sk, enc, info)?;
    let pt = ctx.open(hdr, ct)?;
    Ok((
        pt,
        ServerExchange {
            enc: enc.to_vec(),
            aead: aead_params(aead_id)?,
            ctx,
        },
    ))
}

pub(crate) fn hpke_setup_sender(
    aead_id: u16,
    pk: &<X25519HkdfSha256 as KemTrait>::PublicKey,
    info: &[u8],
) -> Result<(Vec<u8>, SenderHpke), OhttpError> {
    setup_s(aead_id, pk, info)
}

pub(crate) fn hpke_setup_receiver(
    aead_id: u16,
    sk: &<X25519HkdfSha256 as KemTrait>::PrivateKey,
    enc: &[u8],
    info: &[u8],
) -> Result<ReceiverHpke, OhttpError> {
    setup_r(aead_id, sk, enc, info)
}

pub(crate) fn response_aead_seal(
    aead_id: u16,
    key: &[u8],
    nonce: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, OhttpError> {
    aead_seal(aead_params(aead_id)?, key, nonce, aad, plaintext)
}

pub(crate) fn response_aead_open(
    aead_id: u16,
    key: &[u8],
    nonce: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, OhttpError> {
    aead_open(aead_params(aead_id)?, key, nonce, aad, ciphertext)
}

pub(crate) fn derive_chunked_response_key(
    enc: &[u8],
    response_nonce: &[u8],
    secret: &[u8],
    aead_id: u16,
) -> Result<(Vec<u8>, Vec<u8>), OhttpError> {
    derive_response_key(enc, response_nonce, secret, aead_params(aead_id)?)
}

pub(crate) fn ohttp_header(key_id: u8, kem_id: u16, kdf_id: u16, aead_id: u16) -> [u8; HDR_LEN] {
    build_header(key_id, kem_id, kdf_id, aead_id)
}

pub(crate) fn aead_key_nonce_len(aead_id: u16) -> Result<(usize, usize), OhttpError> {
    let p = aead_params(aead_id)?;
    Ok((p.nk, p.nn))
}

pub(crate) fn response_nonce_len(aead_id: u16) -> Result<usize, OhttpError> {
    nonce_len(aead_id)
}

pub(crate) const CHUNKED_REQ_INFO: &[u8] = b"message/bhttp chunked request";
pub(crate) const CHUNKED_RES_INFO: &[u8] = b"message/bhttp chunked response";
pub(crate) const OHTTP_HDR_LEN: usize = HDR_LEN;
pub(crate) const OHTTP_ENC_LEN: usize = X25519_ENC_LEN;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::ohttp::bhttp::{encode_request, BhttpRequest};

    #[test]
    fn request_response_roundtrip() {
        let mut config = KeyConfig::generate(7);
        let req = BhttpRequest {
            method: "POST".into(),
            scheme: "https".into(),
            authority: "relay.example".into(),
            path: "/relay/v2/rpc".into(),
            headers: vec![],
            content: b"hello-ohttp".to_vec(),
        };
        let inner = encode_request(&req).unwrap();
        let (wire, client) = ClientExchange::encapsulate(&config, &inner).unwrap();
        assert_eq!(wire[0], 7);
        let (plain, server) = ServerExchange::decapsulate(&config, &wire).unwrap();
        assert_eq!(plain, inner);
        let enc_res = server.encapsulate_response(b"pong").unwrap();
        let opened = client.open_response(&enc_res).unwrap();
        assert_eq!(opened, b"pong");
        config.private_key = None;
        assert!(ServerExchange::decapsulate(&config, &wire).is_err());
    }

    #[test]
    fn rfc9458_key_config_and_inner_bhttp_example() {
        let inner = hex("00034745540568747470730b6578616d706c652e636f6d012f");
        let decoded = crate::relay::ohttp::bhttp::decode_request(&inner).unwrap();
        assert_eq!(decoded.method, "GET");
        assert_eq!(decoded.scheme, "https");
        assert_eq!(decoded.authority, "example.com");
        assert_eq!(decoded.path, "/");
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
}
