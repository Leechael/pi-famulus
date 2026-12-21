//! RFC 9458 Key Configuration (`application/ohttp-keys`).
#![allow(dead_code)]
use hpke::{
    kem::{Kem as KemTrait, X25519HkdfSha256},
    Deserializable, Serializable,
};
use std::io::{self, Write};
use std::path::Path;

pub(crate) const KEM_X25519: u16 = 0x0020;
pub(crate) const KDF_HKDF_SHA256: u16 = 0x0001;
pub(crate) const AEAD_AES128_GCM: u16 = 0x0001;
pub(crate) const AEAD_AES256_GCM: u16 = 0x0002;
pub(crate) const AEAD_CHACHA20POLY1305: u16 = 0x0003;

#[derive(Clone)]
pub(crate) struct KeyConfig {
    pub key_id: u8,
    pub kem_id: u16,
    pub public_key: Vec<u8>,
    pub private_key: Option<Vec<u8>>,
    pub suites: Vec<(u16, u16)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyConfigError {
    Invalid,
}

impl KeyConfig {
    pub(crate) fn generate(key_id: u8) -> Self {
        let (sk, pk) = X25519HkdfSha256::gen_keypair();
        Self {
            key_id,
            kem_id: KEM_X25519,
            public_key: pk.to_bytes().to_vec(),
            private_key: Some(sk.to_bytes().to_vec()),
            suites: vec![
                (KDF_HKDF_SHA256, AEAD_AES128_GCM),
                (KDF_HKDF_SHA256, AEAD_AES256_GCM),
                (KDF_HKDF_SHA256, AEAD_CHACHA20POLY1305),
            ],
        }
    }

    pub(crate) fn encode_public(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(self.key_id);
        out.extend_from_slice(&self.kem_id.to_be_bytes());
        out.extend_from_slice(&self.public_key);
        let mut algs = Vec::new();
        for (kdf, aead) in &self.suites {
            algs.extend_from_slice(&kdf.to_be_bytes());
            algs.extend_from_slice(&aead.to_be_bytes());
        }
        out.extend_from_slice(&(algs.len() as u16).to_be_bytes());
        out.extend_from_slice(&algs);
        out
    }

    pub(crate) fn parse_public(mut input: &[u8]) -> Result<Self, KeyConfigError> {
        if input.len() < 3 {
            return Err(KeyConfigError::Invalid);
        }
        let key_id = input[0];
        let kem_id = u16::from_be_bytes(input[1..3].try_into().unwrap());
        input = &input[3..];
        let pk_len = npk(kem_id).ok_or(KeyConfigError::Invalid)?;
        if input.len() < pk_len + 2 {
            return Err(KeyConfigError::Invalid);
        }
        let public_key = input[..pk_len].to_vec();
        input = &input[pk_len..];
        let algs_len = u16::from_be_bytes(input[0..2].try_into().unwrap()) as usize;
        input = &input[2..];
        if input.len() != algs_len || !algs_len.is_multiple_of(4) || algs_len < 4 {
            return Err(KeyConfigError::Invalid);
        }
        let mut suites = Vec::new();
        for chunk in input.as_chunks::<4>().0 {
            let kdf = u16::from_be_bytes(chunk[0..2].try_into().unwrap());
            let aead = u16::from_be_bytes(chunk[2..4].try_into().unwrap());
            suites.push((kdf, aead));
        }
        Ok(Self {
            key_id,
            kem_id,
            public_key,
            private_key: None,
            suites,
        })
    }

    pub(crate) fn preferred_suite(&self) -> Option<(u16, u16)> {
        self.suites
            .iter()
            .copied()
            .find(|s| *s == (KDF_HKDF_SHA256, AEAD_AES128_GCM))
            .or_else(|| self.suites.first().copied())
    }

    pub(crate) fn save_private(&self, path: &Path) -> io::Result<()> {
        let sk = self
            .private_key
            .as_ref()
            .ok_or_else(|| io::Error::other("missing OHTTP private key"))?;
        let mut blob = self.encode_public();
        blob.extend_from_slice(&(sk.len() as u16).to_be_bytes());
        blob.extend_from_slice(sk);
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let tmp = parent.join(format!(".ohttp-keys-{}.tmp", uuid::Uuid::new_v4()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&blob)?;
            f.sync_all()?;
        }
        #[cfg(not(unix))]
        std::fs::write(&tmp, &blob)?;
        if let Err(err) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(())
    }

    pub(crate) fn load_private(path: &Path) -> io::Result<Self> {
        let bytes = std::fs::read(path)?;
        if bytes.len() < 4 {
            return Err(io::Error::other("invalid ohttp-keys.bin"));
        }
        // Public encoding is variable; recover by parsing then remaining sk.
        // Try from the end: last 2+sk_len.
        let mut cfg = Self::parse_public_prefix(&bytes)
            .map_err(|_| io::Error::other("invalid ohttp-keys.bin"))?;
        let used = cfg.encode_public().len();
        if bytes.len() < used + 2 {
            return Err(io::Error::other("invalid ohttp-keys.bin"));
        }
        let sk_len = u16::from_be_bytes(bytes[used..used + 2].try_into().unwrap()) as usize;
        if bytes.len() != used + 2 + sk_len {
            return Err(io::Error::other("invalid ohttp-keys.bin"));
        }
        cfg.private_key = Some(bytes[used + 2..].to_vec());
        Ok(cfg)
    }

    fn parse_public_prefix(bytes: &[u8]) -> Result<Self, KeyConfigError> {
        if bytes.len() < 5 {
            return Err(KeyConfigError::Invalid);
        }
        let kem_id = u16::from_be_bytes(bytes[1..3].try_into().unwrap());
        let pk_len = npk(kem_id).ok_or(KeyConfigError::Invalid)?;
        if bytes.len() < 3 + pk_len + 2 {
            return Err(KeyConfigError::Invalid);
        }
        let algs_len =
            u16::from_be_bytes(bytes[3 + pk_len..5 + pk_len].try_into().unwrap()) as usize;
        let total = 3 + pk_len + 2 + algs_len;
        if bytes.len() < total {
            return Err(KeyConfigError::Invalid);
        }
        Self::parse_public(&bytes[..total])
    }
}

fn npk(kem_id: u16) -> Option<usize> {
    match kem_id {
        KEM_X25519 => Some(32),
        _ => None,
    }
}

#[allow(dead_code)]
pub(crate) fn x25519_public(
    bytes: &[u8],
) -> Result<<X25519HkdfSha256 as KemTrait>::PublicKey, KeyConfigError> {
    <X25519HkdfSha256 as KemTrait>::PublicKey::from_bytes(bytes)
        .map_err(|_| KeyConfigError::Invalid)
}

pub(crate) fn x25519_private(
    bytes: &[u8],
) -> Result<<X25519HkdfSha256 as KemTrait>::PrivateKey, KeyConfigError> {
    <X25519HkdfSha256 as KemTrait>::PrivateKey::from_bytes(bytes)
        .map_err(|_| KeyConfigError::Invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_parse_roundtrip_and_rfc9458_example_header() {
        let generated = KeyConfig::generate(1);
        let encoded = generated.encode_public();
        let parsed = KeyConfig::parse_public(&encoded).unwrap();
        assert_eq!(parsed.key_id, 1);
        assert_eq!(parsed.kem_id, KEM_X25519);
        assert_eq!(parsed.public_key, generated.public_key);
        assert!(parsed.suites.contains(&(KDF_HKDF_SHA256, AEAD_AES128_GCM)));
        // RFC 9458 Appendix A key_config prefix: key_id=1, kem=0x0020.
        let rfc = hex("01002031e1f05a740102115220e9af918f738674aec95f54db6e04eb705aae8e79815500080001000100010003");
        let parsed = KeyConfig::parse_public(&rfc).unwrap();
        assert_eq!(parsed.key_id, 1);
        assert_eq!(parsed.kem_id, 0x0020);
        assert_eq!(parsed.public_key.len(), 32);
        assert_eq!(parsed.suites, vec![(0x0001, 0x0001), (0x0001, 0x0003)]);
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
}
