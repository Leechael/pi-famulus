//! Chunked OHTTP (draft-ietf-ohai-chunked-ohttp).
#![allow(dead_code)]
use super::bhttp::{decode_varint, encode_varint, BhttpError};
use super::key_config::{x25519_private, x25519_public, KeyConfig, KDF_HKDF_SHA256, KEM_X25519};
use super::rfc9458::{
    aead_key_nonce_len, derive_chunked_response_key, hpke_setup_receiver, hpke_setup_sender,
    ohttp_header, response_aead_open, response_aead_seal, response_nonce_len, OhttpError,
    ReceiverHpke, SenderHpke, CHUNKED_REQ_INFO, CHUNKED_RES_INFO, OHTTP_ENC_LEN, OHTTP_HDR_LEN,
};
use ring::rand::{SecureRandom, SystemRandom};

pub(crate) const MAX_CHUNK: usize = 16 * 1024;
const FINAL_AAD: &[u8] = b"final";

fn xor_nonce(base: &[u8], counter: u64) -> Vec<u8> {
    let mut nonce = base.to_vec();
    let n = nonce.len();
    let bytes = counter.to_be_bytes();
    let start = n.saturating_sub(8);
    for (i, slot) in nonce.iter_mut().enumerate().skip(start) {
        *slot ^= bytes[8 - (n - i)];
    }
    nonce
}

fn encode_chunk(out: &mut Vec<u8>, ciphertext: &[u8], final_chunk: bool) -> Result<(), OhttpError> {
    if final_chunk {
        encode_varint(out, 0).map_err(|_| OhttpError::Invalid)?;
        out.extend_from_slice(ciphertext);
    } else {
        if ciphertext.is_empty() {
            return Err(OhttpError::Invalid);
        }
        encode_varint(out, ciphertext.len() as u64).map_err(|_| OhttpError::Invalid)?;
        out.extend_from_slice(ciphertext);
    }
    Ok(())
}

fn split_plain(plaintext: &[u8]) -> Vec<&[u8]> {
    if plaintext.is_empty() {
        return vec![&[]];
    }
    plaintext.chunks(MAX_CHUNK).collect()
}

pub(crate) fn encapsulate_chunked_request(
    config: &KeyConfig,
    plaintext: &[u8],
) -> Result<(Vec<u8>, ChunkedClient), OhttpError> {
    let (kdf_id, aead_id) = config.preferred_suite().ok_or(OhttpError::Unsupported)?;
    if config.kem_id != KEM_X25519 || kdf_id != KDF_HKDF_SHA256 {
        return Err(OhttpError::Unsupported);
    }
    let pk = x25519_public(&config.public_key).map_err(|_| OhttpError::Invalid)?;
    let hdr = ohttp_header(config.key_id, config.kem_id, kdf_id, aead_id);
    let (enc, mut ctx) = hpke_setup_sender(aead_id, &pk, CHUNKED_REQ_INFO)?;
    let mut wire = hdr.to_vec();
    wire.extend_from_slice(&enc);
    let parts = split_plain(plaintext);
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        let aad: &[u8] = if last { FINAL_AAD } else { b"" };
        let ct = ctx.seal(aad, part)?;
        encode_chunk(&mut wire, &ct, last)?;
    }
    Ok((wire, ChunkedClient { enc, aead_id, ctx }))
}

pub(crate) fn decapsulate_chunked_request(
    config: &KeyConfig,
    enc_request: &[u8],
) -> Result<(Vec<u8>, ChunkedServer), OhttpError> {
    if enc_request.len() < OHTTP_HDR_LEN + OHTTP_ENC_LEN {
        return Err(OhttpError::Invalid);
    }
    let key_id = enc_request[0];
    if key_id != config.key_id {
        return Err(OhttpError::Invalid);
    }
    let aead_id = u16::from_be_bytes(enc_request[5..7].try_into().unwrap());
    let enc = &enc_request[OHTTP_HDR_LEN..OHTTP_HDR_LEN + OHTTP_ENC_LEN];
    let sk = config
        .private_key
        .as_deref()
        .ok_or(OhttpError::Invalid)
        .and_then(|b| x25519_private(b).map_err(|_| OhttpError::Invalid))?;
    let mut ctx = hpke_setup_receiver(aead_id, &sk, enc, CHUNKED_REQ_INFO)?;
    let mut rest = &enc_request[OHTTP_HDR_LEN + OHTTP_ENC_LEN..];
    let mut plain = Vec::new();
    loop {
        if rest.is_empty() {
            return Err(OhttpError::Invalid);
        }
        let before = rest;
        let len = decode_varint(&mut rest).map_err(|_| OhttpError::Invalid)?;
        let last = len == 0;
        let ct = if last {
            rest
        } else {
            let n = len as usize;
            if rest.len() < n {
                return Err(OhttpError::Invalid);
            }
            let (ct, tail) = rest.split_at(n);
            rest = tail;
            let _ = before;
            ct
        };
        let aad: &[u8] = if last { FINAL_AAD } else { b"" };
        let chunk = ctx.open(aad, ct)?;
        if !last && chunk.is_empty() {
            return Err(OhttpError::Invalid);
        }
        if chunk.len() > MAX_CHUNK {
            return Err(OhttpError::Invalid);
        }
        plain.extend_from_slice(&chunk);
        if last {
            break;
        }
    }
    Ok((
        plain,
        ChunkedServer {
            enc: enc.to_vec(),
            aead_id,
            ctx,
        },
    ))
}

pub(crate) struct ChunkedClient {
    enc: Vec<u8>,
    aead_id: u16,
    ctx: SenderHpke,
}

impl ChunkedClient {
    pub(crate) fn open_response(&self, enc_response: &[u8]) -> Result<Vec<u8>, OhttpError> {
        let n = response_nonce_len(self.aead_id)?;
        if enc_response.len() < n {
            return Err(OhttpError::Invalid);
        }
        let (nonce, mut rest) = enc_response.split_at(n);
        let (nk, nn) = aead_key_nonce_len(self.aead_id)?;
        let mut secret = vec![0_u8; nk];
        self.ctx.export(CHUNKED_RES_INFO, &mut secret)?;
        let (key, base_nonce) =
            derive_chunked_response_key(&self.enc, nonce, &secret, self.aead_id)?;
        let mut plain = Vec::new();
        let mut counter = 0_u64;
        loop {
            if rest.is_empty() {
                return Err(OhttpError::Invalid);
            }
            let len = decode_varint(&mut rest).map_err(|_| OhttpError::Invalid)?;
            let last = len == 0;
            let ct = if last {
                rest
            } else {
                let n = len as usize;
                if rest.len() < n {
                    return Err(OhttpError::Invalid);
                }
                let (ct, tail) = rest.split_at(n);
                rest = tail;
                ct
            };
            let chunk_nonce = xor_nonce(&base_nonce, counter);
            if chunk_nonce.len() != nn {
                return Err(OhttpError::Crypto);
            }
            let aad: &[u8] = if last { FINAL_AAD } else { b"" };
            let chunk = response_aead_open(self.aead_id, &key, &chunk_nonce, aad, ct)?;
            if !last && chunk.is_empty() {
                return Err(OhttpError::Invalid);
            }
            if chunk.len() > MAX_CHUNK {
                return Err(OhttpError::Invalid);
            }
            plain.extend_from_slice(&chunk);
            if last {
                break;
            }
            counter = counter.checked_add(1).ok_or(OhttpError::Invalid)?;
        }
        let _ = BhttpError::Invalid;
        Ok(plain)
    }
}

pub(crate) struct ChunkedServer {
    enc: Vec<u8>,
    aead_id: u16,
    ctx: ReceiverHpke,
}

impl ChunkedServer {
    pub(crate) fn encapsulate_response(&self, plaintext: &[u8]) -> Result<Vec<u8>, OhttpError> {
        let n = response_nonce_len(self.aead_id)?;
        let mut response_nonce = vec![0_u8; n];
        SystemRandom::new()
            .fill(&mut response_nonce)
            .map_err(|_| OhttpError::Crypto)?;
        let (nk, nn) = aead_key_nonce_len(self.aead_id)?;
        let mut secret = vec![0_u8; nk];
        self.ctx.export(CHUNKED_RES_INFO, &mut secret)?;
        let (key, base_nonce) =
            derive_chunked_response_key(&self.enc, &response_nonce, &secret, self.aead_id)?;
        let mut wire = response_nonce;
        let parts = split_plain(plaintext);
        for (i, part) in parts.iter().enumerate() {
            let last = i + 1 == parts.len();
            let chunk_nonce = xor_nonce(&base_nonce, i as u64);
            if chunk_nonce.len() != nn {
                return Err(OhttpError::Crypto);
            }
            let aad: &[u8] = if last { FINAL_AAD } else { b"" };
            let ct = response_aead_seal(self.aead_id, &key, &chunk_nonce, aad, part)?;
            encode_chunk(&mut wire, &ct, last)?;
        }
        Ok(wire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::ohttp::key_config::KeyConfig;

    #[test]
    fn chunked_roundtrip_and_16kib_boundary() {
        let config = KeyConfig::generate(2);
        let payload = vec![7_u8; MAX_CHUNK + 13];
        let (wire, client) = encapsulate_chunked_request(&config, &payload).unwrap();
        let (plain, server) = decapsulate_chunked_request(&config, &wire).unwrap();
        assert_eq!(plain, payload);
        let big = vec![9_u8; MAX_CHUNK * 2];
        let enc_res = server.encapsulate_response(&big).unwrap();
        assert_eq!(client.open_response(&enc_res).unwrap(), big);
        let empty_res = server.encapsulate_response(&[]).unwrap();
        assert_eq!(client.open_response(&empty_res).unwrap(), b"");
    }
}
