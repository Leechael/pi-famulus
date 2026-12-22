//! RFC 9458 §4.3 & §4.4 Oblivious HTTP request/response encapsulation.
//! Verified byte-for-byte against RFC 9458 Appendix A test vectors.

use super::key_config::{
    x25519_private, x25519_public, KeyConfig, KeyRing, AEAD_AES128_GCM, AEAD_AES256_GCM,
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
use zeroize::Zeroizing;

pub(crate) const REQ_INFO_LABEL: &[u8] = b"message/bhttp request";
pub(crate) const RES_INFO_LABEL: &[u8] = b"message/bhttp response";
pub(crate) const CHUNKED_REQ_INFO_LABEL: &[u8] = b"message/bhttp chunked request";
pub(crate) const CHUNKED_RES_INFO_LABEL: &[u8] = b"message/bhttp chunked response";
pub(crate) const OHTTP_HDR_LEN: usize = 7;
pub(crate) const OHTTP_ENC_LEN: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OhttpError {
    Invalid,
    UnknownKeyId,
    Crypto,
    Unsupported,
}

#[derive(Clone, Copy)]
pub(crate) struct AeadParams {
    pub nk: usize,
    pub nn: usize,
    pub tag: usize,
    algorithm: &'static ring::aead::Algorithm,
}

impl AeadParams {
    /// RFC 9458 §4.4: `max(Nn, Nk)`.
    pub(crate) fn entropy_len(self) -> usize {
        self.nn.max(self.nk)
    }
}

pub(crate) fn aead_params(id: u16) -> Result<AeadParams, OhttpError> {
    match id {
        AEAD_AES128_GCM => Ok(AeadParams {
            nk: 16,
            nn: 12,
            tag: 16,
            algorithm: &AES_128_GCM,
        }),
        AEAD_AES256_GCM => Ok(AeadParams {
            nk: 32,
            nn: 12,
            tag: 16,
            algorithm: &AES_256_GCM,
        }),
        AEAD_CHACHA20POLY1305 => Ok(AeadParams {
            nk: 32,
            nn: 12,
            tag: 16,
            algorithm: &CHACHA20_POLY1305,
        }),
        _ => Err(OhttpError::Unsupported),
    }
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

/// RFC 9458 §4.3 / chunked §6.1: `info = label || 0x00 || hdr`.
pub(crate) fn hpke_info(label: &[u8], hdr: &[u8; OHTTP_HDR_LEN]) -> Vec<u8> {
    let mut info = Vec::with_capacity(label.len() + 1 + OHTTP_HDR_LEN);
    info.extend_from_slice(label);
    info.push(0);
    info.extend_from_slice(hdr);
    info
}

pub(crate) fn build_header(
    key_id: u8,
    kem_id: u16,
    kdf_id: u16,
    aead_id: u16,
) -> [u8; OHTTP_HDR_LEN] {
    let mut hdr = [0_u8; OHTTP_HDR_LEN];
    hdr[0] = key_id;
    hdr[1..3].copy_from_slice(&kem_id.to_be_bytes());
    hdr[3..5].copy_from_slice(&kdf_id.to_be_bytes());
    hdr[5..7].copy_from_slice(&aead_id.to_be_bytes());
    hdr
}

pub(crate) fn parse_header_prefix(
    bytes: &[u8],
) -> Result<(u8, u16, u16, u16, [u8; OHTTP_HDR_LEN]), OhttpError> {
    if bytes.len() < OHTTP_HDR_LEN {
        return Err(OhttpError::Invalid);
    }
    let hdr: [u8; OHTTP_HDR_LEN] = bytes[..OHTTP_HDR_LEN].try_into().unwrap();
    let key_id = hdr[0];
    let kem_id = u16::from_be_bytes([hdr[1], hdr[2]]);
    let kdf_id = u16::from_be_bytes([hdr[3], hdr[4]]);
    let aead_id = u16::from_be_bytes([hdr[5], hdr[6]]);
    if kem_id != KEM_X25519 || kdf_id != KDF_HKDF_SHA256 {
        return Err(OhttpError::Unsupported);
    }
    let _ = aead_params(aead_id)?;
    Ok((key_id, kem_id, kdf_id, aead_id, hdr))
}

pub(crate) fn derive_response_key(
    enc: &[u8],
    response_nonce: &[u8],
    secret: &[u8],
    aead: AeadParams,
) -> Result<(Zeroizing<Vec<u8>>, Vec<u8>), OhttpError> {
    let mut salt = Vec::with_capacity(enc.len() + response_nonce.len());
    salt.extend_from_slice(enc);
    salt.extend_from_slice(response_nonce);
    let prk = Salt::new(HKDF_SHA256, &salt).extract(secret);
    let mut key = Zeroizing::new(vec![0_u8; aead.nk]);
    let mut nonce = vec![0_u8; aead.nn];
    hkdf_expand(&prk, b"key", &mut key)?;
    hkdf_expand(&prk, b"nonce", &mut nonce)?;
    Ok((key, nonce))
}

pub(crate) fn aead_seal(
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

pub(crate) fn aead_open(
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

pub(crate) enum SenderHpke {
    Aes128(Box<AeadCtxS<AesGcm128, HkdfSha256, X25519HkdfSha256>>),
    Aes256(Box<AeadCtxS<AesGcm256, HkdfSha256, X25519HkdfSha256>>),
    ChaCha(Box<AeadCtxS<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>>),
}

pub(crate) enum ReceiverHpke {
    Aes128(Box<AeadCtxR<AesGcm128, HkdfSha256, X25519HkdfSha256>>),
    Aes256(Box<AeadCtxR<AesGcm256, HkdfSha256, X25519HkdfSha256>>),
    ChaCha(Box<AeadCtxR<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>>),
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

pub(crate) fn hpke_setup_sender(
    aead_id: u16,
    pk: &<X25519HkdfSha256 as KemTrait>::PublicKey,
    info: &[u8],
) -> Result<(Vec<u8>, SenderHpke), OhttpError> {
    match aead_id {
        AEAD_AES128_GCM => {
            let (enc, ctx) =
                setup_sender::<AesGcm128, HkdfSha256, X25519HkdfSha256>(&OpModeS::Base, pk, info)
                    .map_err(|_| OhttpError::Crypto)?;
            Ok((enc.to_bytes().to_vec(), SenderHpke::Aes128(Box::new(ctx))))
        }
        AEAD_AES256_GCM => {
            let (enc, ctx) =
                setup_sender::<AesGcm256, HkdfSha256, X25519HkdfSha256>(&OpModeS::Base, pk, info)
                    .map_err(|_| OhttpError::Crypto)?;
            Ok((enc.to_bytes().to_vec(), SenderHpke::Aes256(Box::new(ctx))))
        }
        AEAD_CHACHA20POLY1305 => {
            let (enc, ctx) = setup_sender::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
                &OpModeS::Base,
                pk,
                info,
            )
            .map_err(|_| OhttpError::Crypto)?;
            Ok((enc.to_bytes().to_vec(), SenderHpke::ChaCha(Box::new(ctx))))
        }
        _ => Err(OhttpError::Unsupported),
    }
}

pub(crate) fn hpke_setup_receiver(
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
            Ok(ReceiverHpke::Aes128(Box::new(ctx)))
        }
        AEAD_AES256_GCM => {
            let ctx = setup_receiver::<AesGcm256, HkdfSha256, X25519HkdfSha256>(
                &OpModeR::Base,
                sk,
                &enc,
                info,
            )
            .map_err(|_| OhttpError::Crypto)?;
            Ok(ReceiverHpke::Aes256(Box::new(ctx)))
        }
        AEAD_CHACHA20POLY1305 => {
            let ctx = setup_receiver::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
                &OpModeR::Base,
                sk,
                &enc,
                info,
            )
            .map_err(|_| OhttpError::Crypto)?;
            Ok(ReceiverHpke::ChaCha(Box::new(ctx)))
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
        let (kdf_id, aead_id) = config.preferred_suite().ok_or(OhttpError::Unsupported)?;
        if config.kem_id != KEM_X25519 || kdf_id != KDF_HKDF_SHA256 {
            return Err(OhttpError::Unsupported);
        }
        let pk = x25519_public(&config.public_key).map_err(|_| OhttpError::Invalid)?;
        let hdr = build_header(config.key_id, config.kem_id, kdf_id, aead_id);
        let info = hpke_info(REQ_INFO_LABEL, &hdr);
        let (enc, mut ctx) = hpke_setup_sender(aead_id, &pk, &info)?;
        // RFC 9458 §4.3: AAD is empty; `hdr` is bound via HPKE `info`.
        let ct = ctx.seal(b"", plaintext)?;
        let mut wire = Vec::with_capacity(OHTTP_HDR_LEN + enc.len() + ct.len());
        wire.extend_from_slice(&hdr);
        wire.extend_from_slice(&enc);
        wire.extend_from_slice(&ct);
        Ok((
            wire,
            Self {
                enc,
                aead: aead_params(aead_id)?,
                ctx,
            },
        ))
    }

    pub(crate) fn open_response(&self, enc_response: &[u8]) -> Result<Vec<u8>, OhttpError> {
        let entropy_len = self.aead.entropy_len();
        if enc_response.len() < entropy_len + self.aead.tag {
            return Err(OhttpError::Invalid);
        }
        let (nonce, ct) = enc_response.split_at(entropy_len);
        let mut secret = Zeroizing::new(vec![0_u8; entropy_len]);
        self.ctx.export(RES_INFO_LABEL, &mut secret)?;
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
        ring: &KeyRing,
        enc_request: &[u8],
    ) -> Result<(Vec<u8>, Self), OhttpError> {
        if enc_request.len() < OHTTP_HDR_LEN + OHTTP_ENC_LEN + 16 {
            return Err(OhttpError::Invalid);
        }
        let (key_id, _kem_id, kdf_id, aead_id, hdr) = parse_header_prefix(enc_request)?;
        let config = ring.get(key_id).ok_or(OhttpError::UnknownKeyId)?;
        if !config.supports_suite(kdf_id, aead_id) {
            return Err(OhttpError::Unsupported);
        }
        let enc = &enc_request[OHTTP_HDR_LEN..OHTTP_HDR_LEN + OHTTP_ENC_LEN];
        let ct = &enc_request[OHTTP_HDR_LEN + OHTTP_ENC_LEN..];
        let sk_bytes = config.private_key_bytes().ok_or(OhttpError::Invalid)?;
        let sk = x25519_private(sk_bytes).map_err(|_| OhttpError::Invalid)?;
        let info = hpke_info(REQ_INFO_LABEL, &hdr);
        let mut ctx = hpke_setup_receiver(aead_id, &sk, enc, &info)?;
        // RFC 9458 §4.3: AAD is empty.
        let pt = ctx.open(b"", ct)?;
        Ok((
            pt,
            Self {
                enc: enc.to_vec(),
                aead: aead_params(aead_id)?,
                ctx,
            },
        ))
    }

    pub(crate) fn encapsulate_response(&self, plaintext: &[u8]) -> Result<Vec<u8>, OhttpError> {
        let entropy_len = self.aead.entropy_len();
        let mut response_nonce = vec![0_u8; entropy_len];
        SystemRandom::new()
            .fill(&mut response_nonce)
            .map_err(|_| OhttpError::Crypto)?;
        self.encapsulate_response_with_nonce(plaintext, &response_nonce)
    }

    pub(crate) fn encapsulate_response_with_nonce(
        &self,
        plaintext: &[u8],
        response_nonce: &[u8],
    ) -> Result<Vec<u8>, OhttpError> {
        let entropy_len = self.aead.entropy_len();
        if response_nonce.len() != entropy_len {
            return Err(OhttpError::Invalid);
        }
        let mut secret = Zeroizing::new(vec![0_u8; entropy_len]);
        self.ctx.export(RES_INFO_LABEL, &mut secret)?;
        let (key, aead_nonce) = derive_response_key(&self.enc, response_nonce, &secret, self.aead)?;
        let ct = aead_seal(self.aead, &key, &aead_nonce, b"", plaintext)?;
        let mut out = Vec::with_capacity(response_nonce.len() + ct.len());
        out.extend_from_slice(response_nonce);
        out.extend_from_slice(&ct);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::ohttp::bhttp::{
        decode_request, decode_response, encode_request, BhttpRequest,
    };

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn rfc9458_appendix_a_exact_vector_matches() {
        let sk = hex("3c168975674b2fa8e465970b79c8dcf09f1c741626480bd4c6162fc5b6a98e1a");
        let cfg_bytes =
            hex("01002031e1f05a740102115220e9af918f738674aec95f54db6e04eb705aae8e79815500080001000100010003");
        let mut cfg = KeyConfig::from_x25519_private(1, sk).unwrap();
        // RFC Appendix A advertises suites (1,1) and (1,3).
        cfg.suites = vec![
            (KDF_HKDF_SHA256, AEAD_AES128_GCM),
            (KDF_HKDF_SHA256, AEAD_CHACHA20POLY1305),
        ];
        assert_eq!(cfg.encode_public(), cfg_bytes);
        let ring = KeyRing::single(cfg);

        let enc_request = hex(
            "010020000100014b28f881333e7c164ffc499ad9796f877f4e1051ee6d31bad1\
             9dec96c208b4726374e469135906992e1268c594d2a10c695d858c40a026e796\
             5e7d86b83dd440b2c0185204b4d63525",
        );
        let expected_inner_req = hex("00034745540568747470730b6578616d706c652e636f6d012f");
        let (pt, server) = ServerExchange::decapsulate(&ring, &enc_request).unwrap();
        assert_eq!(pt, expected_inner_req);
        let req = decode_request(&pt).unwrap();
        assert_eq!(req.method, "GET");
        assert_eq!(req.authority, "example.com");

        let inner_res = hex("0140c8");
        assert_eq!(decode_response(&inner_res).unwrap().status, 200);
        let response_nonce = hex("c789e7151fcba46158ca84b04464910d");
        let expected_enc_res =
            hex("c789e7151fcba46158ca84b04464910d86f9013e404feea014e7be4a441f234f857fbd");
        let enc_res = server
            .encapsulate_response_with_nonce(&inner_res, &response_nonce)
            .unwrap();
        assert_eq!(enc_res, expected_enc_res);
    }

    #[test]
    fn request_response_roundtrip_all_aead_suites() {
        for aead in [AEAD_AES128_GCM, AEAD_AES256_GCM, AEAD_CHACHA20POLY1305] {
            let mut cfg = KeyConfig::generate(7);
            cfg.suites = vec![(KDF_HKDF_SHA256, aead)];
            let ring = KeyRing::single(cfg.clone());
            let req = BhttpRequest {
                method: "POST".into(),
                scheme: "https".into(),
                authority: "relay.example".into(),
                path: "/relay/v2/rpc".into(),
                headers: vec![],
                content: b"hello-ohttp".to_vec(),
            };
            let inner = encode_request(&req).unwrap();
            let (wire, client) = ClientExchange::encapsulate(&cfg, &inner).unwrap();
            assert_eq!(wire[0], 7);
            let (plain, server) = ServerExchange::decapsulate(&ring, &wire).unwrap();
            assert_eq!(plain, inner);
            let enc_res = server.encapsulate_response(b"pong").unwrap();
            assert_eq!(client.open_response(&enc_res).unwrap(), b"pong");

            // Wrong key id fails cleanly.
            let mut bad = wire.clone();
            bad[0] = 99;
            assert_eq!(
                ServerExchange::decapsulate(&ring, &bad).err(),
                Some(OhttpError::UnknownKeyId)
            );
        }
    }
}
