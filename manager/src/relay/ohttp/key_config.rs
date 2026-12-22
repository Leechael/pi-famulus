//! RFC 9458 §3 & §3.1 Key Configuration and `application/ohttp-keys` keyring.
//! Entries in `application/ohttp-keys` carry a 2-byte big-endian length prefix.

use crate::intercom::mesh::identity;
use hpke::{
    kem::{Kem as KemTrait, X25519HkdfSha256},
    Deserializable, Serializable,
};
use std::io::Read;
use std::path::Path;
use zeroize::Zeroizing;

pub(crate) const KEM_X25519: u16 = 0x0020;
pub(crate) const KDF_HKDF_SHA256: u16 = 0x0001;
pub(crate) const AEAD_AES128_GCM: u16 = 0x0001;
pub(crate) const AEAD_AES256_GCM: u16 = 0x0002;
pub(crate) const AEAD_CHACHA20POLY1305: u16 = 0x0003;

const MAX_KEY_FILE: u64 = 64 * 1024;
const KEY_MAGIC: &[u8; 4] = b"OHK1";

#[derive(Clone)]
pub(crate) struct KeyConfig {
    pub key_id: u8,
    pub kem_id: u16,
    pub public_key: Vec<u8>,
    private_key: Option<Zeroizing<Vec<u8>>>,
    pub suites: Vec<(u16, u16)>,
}

impl std::fmt::Debug for KeyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyConfig")
            .field("key_id", &self.key_id)
            .field("kem_id", &self.kem_id)
            .field("has_private_key", &self.private_key.is_some())
            .field("suites", &self.suites)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyConfigError {
    Invalid,
    Unsupported,
}

impl KeyConfig {
    pub(crate) fn generate(key_id: u8) -> Self {
        let (sk, pk) = X25519HkdfSha256::gen_keypair();
        Self {
            key_id,
            kem_id: KEM_X25519,
            public_key: pk.to_bytes().to_vec(),
            private_key: Some(Zeroizing::new(sk.to_bytes().to_vec())),
            suites: vec![
                (KDF_HKDF_SHA256, AEAD_AES128_GCM),
                (KDF_HKDF_SHA256, AEAD_AES256_GCM),
                (KDF_HKDF_SHA256, AEAD_CHACHA20POLY1305),
            ],
        }
    }

    #[cfg(test)]
    pub(crate) fn from_x25519_private(
        key_id: u8,
        sk_bytes: Vec<u8>,
    ) -> Result<Self, KeyConfigError> {
        let sk = x25519_private(&sk_bytes)?;
        let pk = X25519HkdfSha256::sk_to_pk(&sk);
        Ok(Self {
            key_id,
            kem_id: KEM_X25519,
            public_key: pk.to_bytes().to_vec(),
            private_key: Some(Zeroizing::new(sk_bytes)),
            suites: vec![
                (KDF_HKDF_SHA256, AEAD_AES128_GCM),
                (KDF_HKDF_SHA256, AEAD_AES256_GCM),
                (KDF_HKDF_SHA256, AEAD_CHACHA20POLY1305),
            ],
        })
    }

    pub(crate) fn private_key_bytes(&self) -> Option<&[u8]> {
        self.private_key.as_deref().map(Vec::as_slice)
    }

    /// Encodes a single bare RFC 9458 §3 Key Configuration (no outer length prefix).
    pub(crate) fn encode_public(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + self.public_key.len() + self.suites.len() * 4);
        out.push(self.key_id);
        out.extend_from_slice(&self.kem_id.to_be_bytes());
        out.extend_from_slice(&self.public_key);
        let algs_len = (self.suites.len() * 4) as u16;
        out.extend_from_slice(&algs_len.to_be_bytes());
        for (kdf, aead) in &self.suites {
            out.extend_from_slice(&kdf.to_be_bytes());
            out.extend_from_slice(&aead.to_be_bytes());
        }
        out
    }

    /// Parses a single bare RFC 9458 §3 Key Configuration.
    pub(crate) fn parse_public(mut input: &[u8]) -> Result<Self, KeyConfigError> {
        if input.len() < 3 {
            return Err(KeyConfigError::Invalid);
        }
        let key_id = input[0];
        let kem_id = u16::from_be_bytes([input[1], input[2]]);
        input = &input[3..];
        let pk_len = npk(kem_id).ok_or(KeyConfigError::Unsupported)?;
        if input.len() < pk_len + 2 {
            return Err(KeyConfigError::Invalid);
        }
        let public_key = input[..pk_len].to_vec();
        input = &input[pk_len..];
        let algs_len = u16::from_be_bytes([input[0], input[1]]) as usize;
        input = &input[2..];
        if input.len() != algs_len || algs_len < 4 || !algs_len.is_multiple_of(4) {
            return Err(KeyConfigError::Invalid);
        }
        let mut suites = Vec::with_capacity(algs_len / 4);
        for chunk in input.as_chunks::<4>().0 {
            let kdf = u16::from_be_bytes([chunk[0], chunk[1]]);
            let aead = u16::from_be_bytes([chunk[2], chunk[3]]);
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

    /// Encodes one or more Key Configurations in RFC 9458 §3.1 `application/ohttp-keys`
    /// wire format: each entry prefixed by a 2-byte big-endian length.
    pub(crate) fn encode_key_configs(configs: &[KeyConfig]) -> Result<Vec<u8>, KeyConfigError> {
        if configs.is_empty() {
            return Err(KeyConfigError::Invalid);
        }
        let mut out = Vec::new();
        for cfg in configs {
            let encoded = cfg.encode_public();
            let len = u16::try_from(encoded.len()).map_err(|_| KeyConfigError::Invalid)?;
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(&encoded);
        }
        Ok(out)
    }

    /// Parses an RFC 9458 §3.1 `application/ohttp-keys` document.
    /// Unknown KEM entries are skipped as long as at least one supported config remains.
    pub(crate) fn parse_key_configs(mut input: &[u8]) -> Result<Vec<KeyConfig>, KeyConfigError> {
        if input.is_empty() {
            return Err(KeyConfigError::Invalid);
        }
        let mut configs = Vec::new();
        while !input.is_empty() {
            if input.len() < 2 {
                return Err(KeyConfigError::Invalid);
            }
            let len = u16::from_be_bytes([input[0], input[1]]) as usize;
            input = &input[2..];
            if len == 0 || input.len() < len {
                return Err(KeyConfigError::Invalid);
            }
            let entry = &input[..len];
            input = &input[len..];
            match Self::parse_public(entry) {
                Ok(cfg) => configs.push(cfg),
                Err(KeyConfigError::Unsupported) => continue,
                Err(e) => return Err(e),
            }
        }
        if configs.is_empty() {
            return Err(KeyConfigError::Unsupported);
        }
        Ok(configs)
    }

    pub(crate) fn supports_suite(&self, kdf_id: u16, aead_id: u16) -> bool {
        self.suites.contains(&(kdf_id, aead_id))
    }

    pub(crate) fn preferred_suite(&self) -> Option<(u16, u16)> {
        [
            (KDF_HKDF_SHA256, AEAD_AES128_GCM),
            (KDF_HKDF_SHA256, AEAD_AES256_GCM),
            (KDF_HKDF_SHA256, AEAD_CHACHA20POLY1305),
        ]
        .into_iter()
        .find(|&wanted| self.suites.contains(&wanted))
    }
}

/// Collection of gateway key configurations supporting lookup by `key_id` for rotation.
#[derive(Clone, Debug)]
pub(crate) struct KeyRing {
    configs: Vec<KeyConfig>,
}

impl KeyRing {
    pub(crate) fn single(config: KeyConfig) -> Self {
        Self {
            configs: vec![config],
        }
    }

    #[cfg(test)]
    pub(crate) fn configs(&self) -> &[KeyConfig] {
        &self.configs
    }

    pub(crate) fn get(&self, key_id: u8) -> Option<&KeyConfig> {
        self.configs.iter().find(|c| c.key_id == key_id)
    }

    pub(crate) fn encode_public_list(&self) -> Result<Vec<u8>, KeyConfigError> {
        KeyConfig::encode_key_configs(&self.configs)
    }

    pub(crate) fn save_private(&self, path: &Path) -> Result<(), String> {
        let mut blob = Zeroizing::new(Vec::new());
        blob.extend_from_slice(KEY_MAGIC);
        let count = u16::try_from(self.configs.len()).map_err(|_| "too many OHTTP keys")?;
        blob.extend_from_slice(&count.to_be_bytes());
        for cfg in &self.configs {
            let sk = cfg.private_key_bytes().ok_or("missing OHTTP private key")?;
            let pub_bytes = cfg.encode_public();
            let pub_len =
                u16::try_from(pub_bytes.len()).map_err(|_| "OHTTP public key too long")?;
            let sk_len = u16::try_from(sk.len()).map_err(|_| "OHTTP private key too long")?;
            blob.extend_from_slice(&pub_len.to_be_bytes());
            blob.extend_from_slice(&pub_bytes);
            blob.extend_from_slice(&sk_len.to_be_bytes());
            blob.extend_from_slice(sk);
        }
        identity::write_private_file(path, blob.as_slice()).map_err(|e| e.to_string())
    }

    pub(crate) fn load_private(path: &Path) -> Result<Self, String> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options
            .open(path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        let metadata = file
            .metadata()
            .map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
        if !metadata.is_file() || metadata.len() > MAX_KEY_FILE {
            return Err(format!("invalid OHTTP key file {}", path.display()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            // SAFETY: geteuid takes no arguments and cannot invalidate memory.
            let uid = unsafe { libc::geteuid() };
            if metadata.uid() != uid || metadata.permissions().mode() & 0o077 != 0 {
                return Err(format!(
                    "OHTTP key file {} must be owner-only (mode 0600)",
                    path.display()
                ));
            }
        }
        let mut bytes = Zeroizing::new(Vec::with_capacity(metadata.len() as usize + 1));
        file.take(MAX_KEY_FILE + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if bytes.len() as u64 != metadata.len() {
            return Err("OHTTP key file changed during read".into());
        }
        let mut input = bytes.as_slice();
        if input.len() < KEY_MAGIC.len() + 2 || &input[..4] != KEY_MAGIC {
            return Err("invalid OHTTP key file header".into());
        }
        input = &input[4..];
        let count = u16::from_be_bytes([input[0], input[1]]) as usize;
        input = &input[2..];
        if count == 0 {
            return Err("OHTTP key file contains no keys".into());
        }
        let mut configs = Vec::with_capacity(count);
        for _ in 0..count {
            if input.len() < 2 {
                return Err("truncated OHTTP key file".into());
            }
            let pub_len = u16::from_be_bytes([input[0], input[1]]) as usize;
            input = &input[2..];
            if input.len() < pub_len + 2 {
                return Err("truncated OHTTP public key".into());
            }
            let mut cfg = KeyConfig::parse_public(&input[..pub_len])
                .map_err(|_| "invalid OHTTP public key".to_string())?;
            input = &input[pub_len..];
            let sk_len = u16::from_be_bytes([input[0], input[1]]) as usize;
            input = &input[2..];
            if input.len() < sk_len {
                return Err("truncated OHTTP private key".into());
            }
            let sk_bytes = input[..sk_len].to_vec();
            input = &input[sk_len..];
            let sk = x25519_private(&sk_bytes)
                .map_err(|_| "invalid OHTTP X25519 private key".to_string())?;
            let derived = X25519HkdfSha256::sk_to_pk(&sk).to_bytes().to_vec();
            if derived != cfg.public_key {
                return Err("OHTTP public/private key mismatch".into());
            }
            cfg.private_key = Some(Zeroizing::new(sk_bytes));
            configs.push(cfg);
        }
        if !input.is_empty() {
            return Err("trailing bytes in OHTTP key file".into());
        }
        Ok(Self { configs })
    }

    pub(crate) fn load_or_generate(path: &Path) -> Result<Self, String> {
        if path.exists() {
            Self::load_private(path)
        } else {
            let ring = Self::single(KeyConfig::generate(1));
            ring.save_private(path)?;
            Ok(ring)
        }
    }
}

fn npk(kem_id: u16) -> Option<usize> {
    match kem_id {
        KEM_X25519 => Some(32),
        _ => None,
    }
}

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

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn key_configs_use_rfc9458_2byte_length_prefix() {
        let rfc_single =
            hex("01002031e1f05a740102115220e9af918f738674aec95f54db6e04eb705aae8e79815500080001000100010003");
        let parsed = KeyConfig::parse_public(&rfc_single).unwrap();
        assert_eq!(parsed.key_id, 1);
        assert_eq!(parsed.kem_id, KEM_X25519);
        assert_eq!(parsed.suites, vec![(0x0001, 0x0001), (0x0001, 0x0003)]);

        // application/ohttp-keys list prefixes each config with u16 BE length.
        let list = KeyConfig::encode_key_configs(std::slice::from_ref(&parsed)).unwrap();
        assert_eq!(
            u16::from_be_bytes([list[0], list[1]]) as usize,
            rfc_single.len()
        );
        assert_eq!(&list[2..], rfc_single.as_slice());
        assert_eq!(KeyConfig::parse_key_configs(&list).unwrap().len(), 1);
        // Bare config without length prefix MUST fail parse_key_configs.
        assert!(KeyConfig::parse_key_configs(&rfc_single).is_err());

        // Unknown KEM entry is skipped if a supported entry follows.
        let unknown = [0x09, 0x00, 0x99, 0x00, 0x00];
        let mut mixed = Vec::new();
        mixed.extend_from_slice(&(unknown.len() as u16).to_be_bytes());
        mixed.extend_from_slice(&unknown);
        mixed.extend_from_slice(&list);
        let decoded = KeyConfig::parse_key_configs(&mixed).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].key_id, 1);
    }

    #[test]
    fn keyring_persists_with_private_permissions() {
        let dir = std::env::temp_dir().join(format!("ohttp-key-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("ohttp-keys.bin");
        let ring = KeyRing::load_or_generate(&path).unwrap();
        let loaded = KeyRing::load_private(&path).unwrap();
        assert_eq!(loaded.configs()[0].public_key, ring.configs()[0].public_key);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(KeyRing::load_private(&path).is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
