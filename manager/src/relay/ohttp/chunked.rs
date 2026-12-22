//! Chunked OHTTP (`draft-ietf-ohai-chunked-ohttp` §6.1 & §6.2).
//! Supports both buffered helpers and incremental streaming response seal/open,
//! keeping every sealed chunk strictly within Cloudflare's 16 KiB per-chunk cap.

use super::bhttp::{decode_varint, encode_varint};
use super::key_config::{
    x25519_private, x25519_public, KeyConfig, KeyRing, KDF_HKDF_SHA256, KEM_X25519,
};
use super::rfc9458::{
    aead_open, aead_params, aead_seal, build_header, derive_response_key, hpke_info,
    hpke_setup_receiver, hpke_setup_sender, parse_header_prefix, AeadParams, OhttpError,
    ReceiverHpke, SenderHpke, CHUNKED_REQ_INFO_LABEL, CHUNKED_RES_INFO_LABEL, OHTTP_ENC_LEN,
    OHTTP_HDR_LEN,
};
use ring::rand::{SecureRandom, SystemRandom};
use zeroize::Zeroizing;

/// Max sealed chunk size enforced by RFC / Cloudflare OHTTP Gateway (16 KiB).
pub(crate) const MAX_CHUNK_SEALED: usize = 16 * 1024;
/// Max plaintext bytes per chunk so `plaintext + 16B AEAD tag <= MAX_CHUNK_SEALED`.
pub(crate) const MAX_CHUNK_PLAIN: usize = MAX_CHUNK_SEALED - 16;
/// Max total chunked OHTTP payload (matches Cloudflare's 5 MiB cap).
pub(crate) const MAX_CHUNKED_TOTAL: usize = 5 * 1024 * 1024;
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
    plaintext.chunks(MAX_CHUNK_PLAIN).collect()
}

pub(crate) fn encapsulate_chunked_request(
    config: &KeyConfig,
    plaintext: &[u8],
) -> Result<(Vec<u8>, ChunkedClient), OhttpError> {
    if plaintext.len() > MAX_CHUNKED_TOTAL {
        return Err(OhttpError::Invalid);
    }
    let (kdf_id, aead_id) = config.preferred_suite().ok_or(OhttpError::Unsupported)?;
    if config.kem_id != KEM_X25519 || kdf_id != KDF_HKDF_SHA256 {
        return Err(OhttpError::Unsupported);
    }
    let pk = x25519_public(&config.public_key).map_err(|_| OhttpError::Invalid)?;
    let hdr = build_header(config.key_id, config.kem_id, kdf_id, aead_id);
    let info = hpke_info(CHUNKED_REQ_INFO_LABEL, &hdr);
    let (enc, mut ctx) = hpke_setup_sender(aead_id, &pk, &info)?;
    let mut wire = Vec::with_capacity(OHTTP_HDR_LEN + enc.len() + plaintext.len() + 64);
    wire.extend_from_slice(&hdr);
    wire.extend_from_slice(&enc);
    let parts = split_plain(plaintext);
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        let aad: &[u8] = if last { FINAL_AAD } else { b"" };
        let ct = ctx.seal(aad, part)?;
        debug_assert!(ct.len() <= MAX_CHUNK_SEALED);
        encode_chunk(&mut wire, &ct, last)?;
    }
    Ok((
        wire,
        ChunkedClient {
            enc,
            aead: aead_params(aead_id)?,
            ctx,
        },
    ))
}

pub(crate) fn decapsulate_chunked_request(
    ring: &KeyRing,
    enc_request: &[u8],
) -> Result<(Vec<u8>, ChunkedServer), OhttpError> {
    if enc_request.len() < OHTTP_HDR_LEN + OHTTP_ENC_LEN + 1 {
        return Err(OhttpError::Invalid);
    }
    let (key_id, _kem_id, kdf_id, aead_id, hdr) = parse_header_prefix(enc_request)?;
    let config = ring.get(key_id).ok_or(OhttpError::UnknownKeyId)?;
    if !config.supports_suite(kdf_id, aead_id) {
        return Err(OhttpError::Unsupported);
    }
    let enc = &enc_request[OHTTP_HDR_LEN..OHTTP_HDR_LEN + OHTTP_ENC_LEN];
    let sk_bytes = config.private_key_bytes().ok_or(OhttpError::Invalid)?;
    let sk = x25519_private(sk_bytes).map_err(|_| OhttpError::Invalid)?;
    let info = hpke_info(CHUNKED_REQ_INFO_LABEL, &hdr);
    let mut ctx = hpke_setup_receiver(aead_id, &sk, enc, &info)?;
    let mut rest = &enc_request[OHTTP_HDR_LEN + OHTTP_ENC_LEN..];
    let mut plain = Vec::new();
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
            if n > MAX_CHUNK_SEALED || rest.len() < n {
                return Err(OhttpError::Invalid);
            }
            let (ct, tail) = rest.split_at(n);
            rest = tail;
            ct
        };
        if last && ct.len() > MAX_CHUNK_SEALED {
            return Err(OhttpError::Invalid);
        }
        let aad: &[u8] = if last { FINAL_AAD } else { b"" };
        let chunk = ctx.open(aad, ct)?;
        if !last && chunk.is_empty() {
            return Err(OhttpError::Invalid);
        }
        if plain.len().saturating_add(chunk.len()) > MAX_CHUNKED_TOTAL {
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
            aead: aead_params(aead_id)?,
            ctx,
        },
    ))
}

pub(crate) struct ChunkedClient {
    enc: Vec<u8>,
    aead: AeadParams,
    ctx: SenderHpke,
}

impl ChunkedClient {
    pub(crate) fn response_reader(&self) -> ChunkedResponseReader {
        ChunkedResponseReader {
            enc: self.enc.clone(),
            aead: self.aead,
            secret: {
                let mut s = Zeroizing::new(vec![0_u8; self.aead.entropy_len()]);
                let _ = self.ctx.export(CHUNKED_RES_INFO_LABEL, &mut s);
                s
            },
            key: None,
            base_nonce: Vec::new(),
            counter: 0,
            buf: Vec::new(),
            total_plain: 0,
            finished: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn open_response(&self, enc_response: &[u8]) -> Result<Vec<u8>, OhttpError> {
        let mut reader = self.response_reader();
        let mut out = reader.feed(enc_response)?;
        out.extend_from_slice(&reader.finish()?);
        Ok(out)
    }
}

pub(crate) struct ChunkedServer {
    enc: Vec<u8>,
    aead: AeadParams,
    ctx: ReceiverHpke,
}

impl ChunkedServer {
    pub(crate) fn response_writer(&self) -> Result<(ChunkedResponseWriter, Vec<u8>), OhttpError> {
        let entropy_len = self.aead.entropy_len();
        let mut response_nonce = vec![0_u8; entropy_len];
        SystemRandom::new()
            .fill(&mut response_nonce)
            .map_err(|_| OhttpError::Crypto)?;
        let mut secret = Zeroizing::new(vec![0_u8; entropy_len]);
        self.ctx.export(CHUNKED_RES_INFO_LABEL, &mut secret)?;
        let (key, base_nonce) =
            derive_response_key(&self.enc, &response_nonce, &secret, self.aead)?;
        Ok((
            ChunkedResponseWriter {
                aead: self.aead,
                key,
                base_nonce,
                counter: 0,
                finished: false,
            },
            response_nonce,
        ))
    }

    pub(crate) fn encapsulate_response(&self, plaintext: &[u8]) -> Result<Vec<u8>, OhttpError> {
        let (mut writer, mut wire) = self.response_writer()?;
        let parts = split_plain(plaintext);
        let (last, init) = parts.split_last().ok_or(OhttpError::Invalid)?;
        for part in init {
            wire.extend_from_slice(&writer.seal_chunk(part)?);
        }
        wire.extend_from_slice(&writer.seal_final(last)?);
        Ok(wire)
    }
}

pub(crate) struct ChunkedResponseWriter {
    aead: AeadParams,
    key: Zeroizing<Vec<u8>>,
    base_nonce: Vec<u8>,
    counter: u64,
    finished: bool,
}

impl ChunkedResponseWriter {
    pub(crate) fn seal_chunk(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, OhttpError> {
        if self.finished {
            return Err(OhttpError::Invalid);
        }
        let mut out = Vec::new();
        for part in plaintext.chunks(MAX_CHUNK_PLAIN) {
            let nonce = xor_nonce(&self.base_nonce, self.counter);
            let ct = aead_seal(self.aead, &self.key, &nonce, b"", part)?;
            encode_chunk(&mut out, &ct, false)?;
            self.counter = self.counter.checked_add(1).ok_or(OhttpError::Invalid)?;
        }
        Ok(out)
    }

    pub(crate) fn seal_final(mut self, plaintext: &[u8]) -> Result<Vec<u8>, OhttpError> {
        if self.finished {
            return Err(OhttpError::Invalid);
        }
        let mut out = Vec::new();
        let parts = split_plain(plaintext);
        for (i, part) in parts.iter().enumerate() {
            let last = i + 1 == parts.len();
            let nonce = xor_nonce(&self.base_nonce, self.counter);
            let aad: &[u8] = if last { FINAL_AAD } else { b"" };
            let ct = aead_seal(self.aead, &self.key, &nonce, aad, part)?;
            encode_chunk(&mut out, &ct, last)?;
            if !last {
                self.counter = self.counter.checked_add(1).ok_or(OhttpError::Invalid)?;
            }
        }
        self.finished = true;
        Ok(out)
    }
}

/// Incremental reader for streaming `message/ohttp-chunked-res` bodies.
/// Non-final chunks decrypt as soon as their length-prefixed frame completes;
/// the final `0`-length frame decrypts in `finish()` once EOF is reached.
pub(crate) struct ChunkedResponseReader {
    enc: Vec<u8>,
    aead: AeadParams,
    secret: Zeroizing<Vec<u8>>,
    key: Option<Zeroizing<Vec<u8>>>,
    base_nonce: Vec<u8>,
    counter: u64,
    buf: Vec<u8>,
    total_plain: usize,
    finished: bool,
}

impl ChunkedResponseReader {
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Result<Vec<u8>, OhttpError> {
        if self.finished {
            return Err(OhttpError::Invalid);
        }
        if self.buf.len().saturating_add(bytes.len()) > MAX_CHUNKED_TOTAL + 128 * 1024 {
            return Err(OhttpError::Invalid);
        }
        self.buf.extend_from_slice(bytes);
        if self.key.is_none() {
            let entropy_len = self.aead.entropy_len();
            if self.buf.len() < entropy_len {
                return Ok(Vec::new());
            }
            let nonce: Vec<u8> = self.buf.drain(..entropy_len).collect();
            let (key, base_nonce) =
                derive_response_key(&self.enc, &nonce, &self.secret, self.aead)?;
            self.key = Some(key);
            self.base_nonce = base_nonce;
        }
        let mut out = Vec::new();
        loop {
            if self.buf.is_empty() {
                break;
            }
            let mut cursor = self.buf.as_slice();
            let len = match decode_varint(&mut cursor) {
                Ok(l) => l,
                Err(super::bhttp::BhttpError::Truncated) => break,
                Err(_) => return Err(OhttpError::Invalid),
            };
            if len == 0 {
                // Final chunk runs until EOF; wait for `finish()`.
                break;
            }
            let n = len as usize;
            if n > MAX_CHUNK_SEALED {
                return Err(OhttpError::Invalid);
            }
            if cursor.len() < n {
                break;
            }
            let prefix_len = self.buf.len() - cursor.len();
            let ct = cursor[..n].to_vec();
            self.buf.drain(..prefix_len + n);
            let nonce = xor_nonce(&self.base_nonce, self.counter);
            let key = self.key.as_ref().ok_or(OhttpError::Crypto)?;
            let plain = aead_open(self.aead, key, &nonce, b"", &ct)?;
            if plain.is_empty() {
                return Err(OhttpError::Invalid);
            }
            self.total_plain = self.total_plain.saturating_add(plain.len());
            if self.total_plain > MAX_CHUNKED_TOTAL {
                return Err(OhttpError::Invalid);
            }
            self.counter = self.counter.checked_add(1).ok_or(OhttpError::Invalid)?;
            out.extend_from_slice(&plain);
        }
        Ok(out)
    }

    pub(crate) fn finish(mut self) -> Result<Vec<u8>, OhttpError> {
        let mut cursor = self.buf.as_slice();
        let len = decode_varint(&mut cursor).map_err(|_| OhttpError::Invalid)?;
        if len != 0 || cursor.len() > MAX_CHUNK_SEALED {
            return Err(OhttpError::Invalid);
        }
        let nonce = xor_nonce(&self.base_nonce, self.counter);
        let key = self.key.as_ref().ok_or(OhttpError::Crypto)?;
        let plain = aead_open(self.aead, key, &nonce, FINAL_AAD, cursor)?;
        self.total_plain = self.total_plain.saturating_add(plain.len());
        if self.total_plain > MAX_CHUNKED_TOTAL {
            return Err(OhttpError::Invalid);
        }
        self.finished = true;
        Ok(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_roundtrip_and_16kib_cap() {
        let cfg = KeyConfig::generate(2);
        let ring = KeyRing::single(cfg.clone());
        let payload = vec![7_u8; MAX_CHUNK_PLAIN + 13];
        let (wire, client) = encapsulate_chunked_request(&cfg, &payload).unwrap();
        let (plain, server) = decapsulate_chunked_request(&ring, &wire).unwrap();
        assert_eq!(plain, payload);

        let big = vec![9_u8; MAX_CHUNK_PLAIN * 2 + 5];
        let enc_res = server.encapsulate_response(&big).unwrap();
        assert_eq!(client.open_response(&enc_res).unwrap(), big);

        let empty_res = server.encapsulate_response(&[]).unwrap();
        assert_eq!(client.open_response(&empty_res).unwrap(), b"");

        // Reject unsupported KEM header even with valid key_id.
        let mut bad_kem = wire.clone();
        bad_kem[1..3].copy_from_slice(&0x0010_u16.to_be_bytes());
        assert!(decapsulate_chunked_request(&ring, &bad_kem).is_err());
    }

    #[test]
    fn chunked_streaming_writer_and_reader_incremental() {
        let cfg = KeyConfig::generate(3);
        let ring = KeyRing::single(cfg.clone());
        let (req_wire, client) = encapsulate_chunked_request(&cfg, b"stream").unwrap();
        let (_pt, server) = decapsulate_chunked_request(&ring, &req_wire).unwrap();
        let (mut writer, nonce) = server.response_writer().unwrap();
        let c1 = writer.seal_chunk(b"first-chunk\n").unwrap();
        let c2 = writer.seal_chunk(b"second-chunk\n").unwrap();
        let c3 = writer.seal_final(b"last\n").unwrap();

        let mut reader = client.response_reader();
        assert!(reader.feed(&nonce).unwrap().is_empty());
        assert_eq!(reader.feed(&c1).unwrap(), b"first-chunk\n");
        assert_eq!(reader.feed(&c2).unwrap(), b"second-chunk\n");
        // Final chunk stays buffered until EOF (`finish`).
        assert!(reader.feed(&c3).unwrap().is_empty());
        assert_eq!(reader.finish().unwrap(), b"last\n");
    }
}
