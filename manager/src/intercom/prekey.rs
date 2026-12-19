#![allow(dead_code)] // The relay-path adapter is M2 slice 4b.

use super::mesh::identity::{self, DeviceIdentity};
use hpke::{
    kem::{X25519HkdfSha256, XWing},
    Deserializable, Kem as KemTrait, Serializable,
};
use zeroize::{Zeroize, Zeroizing};

pub(crate) const SUITE_X25519: u16 = 0x0001;
pub(crate) const SUITE_XWING: u16 = 0x0002;
pub(crate) const SUITE_ID: u16 = SUITE_XWING;
pub(crate) const PREKEY_LIFETIME_MS: u64 = 24 * 60 * 60 * 1000;
pub(crate) const QUEUE_TTL_MS: u64 = 7 * PREKEY_LIFETIME_MS;
pub(crate) const CLOCK_SKEW_MS: u64 = identity::SKEW_MS;
const LEGACY_DECLARATION_VERSION: u8 = 1;
const DECLARATION_VERSION: u8 = 2;
const ANNOUNCEMENT_VERSION: u8 = 1;
const LEGACY_SECRET_STATE_VERSION: u8 = 1;
const SECRET_STATE_VERSION: u8 = 2;
const PREKEY_DOMAIN: &[u8] = b"pi-famulus prekey v1";
const PREKEY_ID_DOMAIN: &[u8] = b"pi-famulus prekey id v1";
const SECRET_MAGIC: &[u8; 4] = b"PPK1";
const ID_LEN: usize = 32;
const PRIVATE_KEY_LEN: usize = 32;
const X25519_PUBLIC_KEY_LEN: usize = 32;
const XWING_PUBLIC_KEY_LEN: usize = 1216;
const SIGNATURE_LEN: usize = 64;
const SECRET_STATE_HEADER_LEN: usize = SECRET_MAGIC.len() + 1 + 8 + 2;
const SECRET_STATE_ENTRY_FIXED_LEN: usize = 1 + 2 + ID_LEN + PRIVATE_KEY_LEN + 3 * 8 + 4;
const SECRET_STATE_ENTRY_MIN_LEN: usize = SECRET_STATE_ENTRY_FIXED_LEN + X25519_PUBLIC_KEY_LEN;

pub(crate) enum KemPrivateKey {
    X25519(<X25519HkdfSha256 as KemTrait>::PrivateKey),
    XWing(<XWing as KemTrait>::PrivateKey),
}

impl KemPrivateKey {
    pub(crate) fn suite(&self) -> u16 {
        match self {
            Self::X25519(_) => SUITE_X25519,
            Self::XWing(_) => SUITE_XWING,
        }
    }

    fn from_bytes(suite: u16, bytes: &[u8]) -> Result<Self, PrekeyError> {
        match suite {
            SUITE_X25519 => <X25519HkdfSha256 as KemTrait>::PrivateKey::from_bytes(bytes)
                .map(Self::X25519)
                .map_err(|_| PrekeyError::Malformed),
            SUITE_XWING => <XWing as KemTrait>::PrivateKey::from_bytes(bytes)
                .map(Self::XWing)
                .map_err(|_| PrekeyError::Malformed),
            _ => Err(PrekeyError::UnsupportedSuite),
        }
    }

    fn to_bytes(&self) -> Zeroizing<[u8; PRIVATE_KEY_LEN]> {
        let mut out = Zeroizing::new([0u8; PRIVATE_KEY_LEN]);
        match self {
            Self::X25519(sk) => sk.write_exact(out.as_mut()),
            Self::XWing(sk) => sk.write_exact(out.as_mut()),
        }
        out
    }

    fn public_key_bytes(&self) -> Vec<u8> {
        match self {
            Self::X25519(sk) => X25519HkdfSha256::sk_to_pk(sk).to_bytes().to_vec(),
            Self::XWing(sk) => XWing::sk_to_pk(sk).to_bytes().to_vec(),
        }
    }
}

fn public_key_len(suite: u16) -> Result<usize, PrekeyError> {
    match suite {
        SUITE_X25519 => Ok(X25519_PUBLIC_KEY_LEN),
        SUITE_XWING => Ok(XWING_PUBLIC_KEY_LEN),
        _ => Err(PrekeyError::UnsupportedSuite),
    }
}

fn validate_public_key(suite: u16, bytes: &[u8]) -> Result<(), PrekeyError> {
    match suite {
        SUITE_X25519 => <X25519HkdfSha256 as KemTrait>::PublicKey::from_bytes(bytes)
            .map(|_| ())
            .map_err(|_| PrekeyError::Malformed),
        SUITE_XWING => <XWing as KemTrait>::PublicKey::from_bytes(bytes)
            .map(|_| ())
            .map_err(|_| PrekeyError::Malformed),
        _ => Err(PrekeyError::UnsupportedSuite),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrekeyError {
    Malformed,
    UnsupportedVersion,
    UnsupportedSuite,
    InvalidCredential,
    InvalidSignature,
    PrekeyNotYetValid,
    PrekeyExpired,
    PrekeyMismatch,
    PrekeyUnavailable,
    RetentionExpired,
    InvalidValidity,
    Crypto,
}

impl std::fmt::Display for PrekeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Malformed => "prekey data is malformed",
            Self::UnsupportedVersion => "prekey version is unsupported",
            Self::UnsupportedSuite => "prekey suite is unsupported",
            Self::InvalidCredential => "prekey credential is invalid",
            Self::InvalidSignature => "prekey signature is invalid",
            Self::PrekeyNotYetValid => "prekey is not yet valid",
            Self::PrekeyExpired => "prekey has expired",
            Self::PrekeyMismatch => "prekey binding does not match",
            Self::PrekeyUnavailable => "prekey private key is unavailable",
            Self::RetentionExpired => "prekey retention has expired",
            Self::InvalidValidity => "prekey validity interval is invalid",
            Self::Crypto => "prekey cryptography failed",
        })
    }
}

impl std::error::Error for PrekeyError {}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct VerifiedPrekey {
    suite: u16,
    device_id: [u8; ID_LEN],
    prekey_id: [u8; ID_LEN],
    public_key: Vec<u8>,
    credential_digest: [u8; ID_LEN],
    not_before_ms: u64,
    not_after_ms: u64,
    credential_not_before_ms: u64,
    credential_not_after_ms: u64,
}

impl VerifiedPrekey {
    pub(crate) fn suite(&self) -> u16 {
        self.suite
    }

    pub(crate) fn device_id(&self) -> [u8; ID_LEN] {
        self.device_id
    }

    pub(crate) fn prekey_id(&self) -> [u8; ID_LEN] {
        self.prekey_id
    }

    pub(crate) fn public_key(&self) -> &[u8] {
        &self.public_key
    }

    pub(crate) fn not_before_ms(&self) -> u64 {
        self.not_before_ms
    }

    pub(crate) fn not_after_ms(&self) -> u64 {
        self.not_after_ms
    }

    pub(crate) fn validate_at(&self, now_ms: u64) -> Result<(), PrekeyError> {
        if now_ms < self.not_before_ms.saturating_sub(CLOCK_SKEW_MS) {
            return Err(PrekeyError::PrekeyNotYetValid);
        }
        if now_ms >= self.not_after_ms.saturating_add(CLOCK_SKEW_MS) {
            return Err(PrekeyError::PrekeyExpired);
        }
        if now_ms < self.credential_not_before_ms.saturating_sub(CLOCK_SKEW_MS)
            || now_ms >= self.credential_not_after_ms.saturating_add(CLOCK_SKEW_MS)
        {
            return Err(PrekeyError::InvalidCredential);
        }
        Ok(())
    }
}

impl std::fmt::Debug for VerifiedPrekey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedPrekey")
            .field("suite", &self.suite)
            .field("device_id", &"<redacted>")
            .field("prekey_id", &"<redacted>")
            .field("public_key", &"<redacted>")
            .field("not_before_ms", &self.not_before_ms)
            .field("not_after_ms", &self.not_after_ms)
            .field("credential_not_before_ms", &self.credential_not_before_ms)
            .field("credential_not_after_ms", &self.credential_not_after_ms)
            .finish()
    }
}

// The HPKE private key is boxed so ring growth and compaction move only a
// pointer. X25519's typed private key zeroizes its stable heap allocation on
// drop; X-Wing's decapsulation key is stored as a 32-byte seed wrapper. CPU
// registers and compiler-created temporaries remain outside Rust's reliable
// erasure guarantees.
struct PrivatePrekey {
    suite: u16,
    prekey_id: [u8; ID_LEN],
    private_key: Box<KemPrivateKey>,
    public_key: Vec<u8>,
    not_before_ms: u64,
    not_after_ms: u64,
    retain_until_ms: u64,
    current: bool,
    announcement: Vec<u8>,
}

/// Serialized retained-key state. Debug is deliberately redacted and the owned
/// bytes are zeroized on drop, including decode errors. This cannot erase
/// copies made by filesystems, allocators, crash dumps, or caller I/O buffers.
struct ZeroizingSerialized<T: AsMut<[u8]>>(T);

impl<T: AsMut<[u8]>> ZeroizingSerialized<T> {
    fn new(bytes: T) -> Self {
        Self(bytes)
    }

    fn as_bytes(&self) -> &[u8]
    where
        T: AsRef<[u8]>,
    {
        self.0.as_ref()
    }
}

impl<T: AsMut<[u8]>> Drop for ZeroizingSerialized<T> {
    fn drop(&mut self) {
        self.0.as_mut().zeroize();
    }
}

pub(crate) struct SecretStateBytes(Zeroizing<Vec<u8>>);

impl SecretStateBytes {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl std::fmt::Debug for SecretStateBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretStateBytes(<redacted>)")
    }
}

#[derive(Default)]
pub(crate) struct PrekeyRing {
    entries: Vec<PrivatePrekey>,
    greatest_observed_ms: u64,
}

impl std::fmt::Debug for PrekeyRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrekeyRing")
            .field("entries", &self.entries.len())
            .field("greatest_observed_ms", &self.greatest_observed_ms)
            .finish()
    }
}

impl PrekeyRing {
    pub(crate) fn current_or_rotate(
        &mut self,
        device: &DeviceIdentity,
        credential: &[u8],
        trusted_root_spki: &[u8],
        now_ms: u64,
    ) -> Result<Vec<u8>, PrekeyError> {
        let effective_now = self.observe_and_prune(now_ms);
        let credential_validity =
            verify_local_credential(device, credential, trusted_root_spki, effective_now)?;
        if let Some(current) =
            self.reusable_current(device, trusted_root_spki, Some(credential), effective_now)
        {
            return Ok(current.announcement.clone());
        }
        self.rotate_new(
            device,
            credential,
            effective_now,
            credential_validity.not_after_ms,
        )
    }

    pub(crate) fn rotate_for_credential_renewal(
        &mut self,
        device: &DeviceIdentity,
        credential: &[u8],
        trusted_root_spki: &[u8],
        now_ms: u64,
    ) -> Result<Vec<u8>, PrekeyError> {
        let effective_now = self.observe_and_prune(now_ms);
        let credential_validity =
            verify_local_credential(device, credential, trusted_root_spki, effective_now)?;
        let desired_not_after = effective_now
            .checked_add(PREKEY_LIFETIME_MS)
            .ok_or(PrekeyError::InvalidValidity)?
            .min(credential_validity.not_after_ms);
        if let Some(current) =
            self.reusable_current(device, trusted_root_spki, Some(credential), effective_now)
        {
            if current_covers(current, desired_not_after) {
                return Ok(current.announcement.clone());
            }
        }
        self.rotate_new(
            device,
            credential,
            effective_now,
            credential_validity.not_after_ms,
        )
    }

    fn reusable_current(
        &self,
        device: &DeviceIdentity,
        trusted_root_spki: &[u8],
        expected_credential: Option<&[u8]>,
        effective_now: u64,
    ) -> Option<&PrivatePrekey> {
        let current = self
            .entries
            .iter()
            .rev()
            .find(|entry| {
                entry.current && entry.suite == SUITE_ID && effective_now < entry.not_after_ms
            })?;
        let (embedded_credential, _) = parse_announcement(&current.announcement).ok()?;
        if expected_credential.is_some_and(|expected| expected != embedded_credential) {
            return None;
        }
        let verified =
            verify_announcement(trusted_root_spki, &current.announcement, effective_now).ok()?;
        if verified.device_id() != device_id(device.spki())
            || verified.suite() != current.suite
            || verified.prekey_id() != current.prekey_id
            || verified.public_key() != current.public_key.as_slice()
        {
            return None;
        }
        Some(current)
    }

    fn rotate_new(
        &mut self,
        device: &DeviceIdentity,
        credential: &[u8],
        effective_now: u64,
        credential_not_after_ms: u64,
    ) -> Result<Vec<u8>, PrekeyError> {
        let not_after_ms = effective_now
            .checked_add(PREKEY_LIFETIME_MS)
            .ok_or(PrekeyError::InvalidValidity)?
            .min(credential_not_after_ms);
        if not_after_ms <= effective_now {
            return Err(PrekeyError::InvalidValidity);
        }

        let (private_key, public_key) = XWing::gen_keypair();
        let private_key = Box::new(KemPrivateKey::XWing(private_key));
        let public_key = public_key.to_bytes().to_vec();
        let device_id = device_id(device.spki());
        let credential_digest = credential_digest(credential);
        let prekey_id = calculate_prekey_id(
            DECLARATION_VERSION,
            SUITE_ID,
            &device_id,
            &credential_digest,
            &public_key,
            effective_now,
            not_after_ms,
        );
        let core = encode_declaration_core(
            SUITE_ID,
            &device_id,
            &credential_digest,
            &prekey_id,
            &public_key,
            effective_now,
            not_after_ms,
        );
        let signature = device
            .sign(&signed_message(PREKEY_DOMAIN, &core))
            .map_err(|_| PrekeyError::Crypto)?;
        let mut declaration = core;
        declaration.extend_from_slice(&signature);
        let announcement = encode_announcement(credential, &declaration)?;

        for entry in &mut self.entries {
            entry.current = false;
        }
        self.entries.push(PrivatePrekey {
            suite: SUITE_ID,
            prekey_id,
            private_key,
            public_key,
            not_before_ms: effective_now,
            not_after_ms,
            retain_until_ms: retention_deadline(not_after_ms),
            current: true,
            announcement: announcement.clone(),
        });
        Ok(announcement)
    }

    #[cfg(test)]
    pub(crate) fn rotate_x25519_for_test(
        &mut self,
        device: &DeviceIdentity,
        credential: &[u8],
        effective_now: u64,
        credential_not_after_ms: u64,
    ) -> Result<Vec<u8>, PrekeyError> {
        let not_after_ms = effective_now
            .checked_add(PREKEY_LIFETIME_MS)
            .ok_or(PrekeyError::InvalidValidity)?
            .min(credential_not_after_ms);
        if not_after_ms <= effective_now {
            return Err(PrekeyError::InvalidValidity);
        }
        let (private_key, public_key) = X25519HkdfSha256::gen_keypair();
        let private_key = Box::new(KemPrivateKey::X25519(private_key));
        let public_key = public_key.to_bytes().to_vec();
        let device_id = device_id(device.spki());
        let credential_digest = credential_digest(credential);
        let prekey_id = calculate_prekey_id(
            DECLARATION_VERSION,
            SUITE_X25519,
            &device_id,
            &credential_digest,
            &public_key,
            effective_now,
            not_after_ms,
        );
        let core = encode_declaration_core(
            SUITE_X25519,
            &device_id,
            &credential_digest,
            &prekey_id,
            &public_key,
            effective_now,
            not_after_ms,
        );
        let signature = device
            .sign(&signed_message(PREKEY_DOMAIN, &core))
            .map_err(|_| PrekeyError::Crypto)?;
        let mut declaration = core;
        declaration.extend_from_slice(&signature);
        let announcement = encode_announcement(credential, &declaration)?;
        for entry in &mut self.entries {
            entry.current = false;
        }
        self.entries.push(PrivatePrekey {
            suite: SUITE_X25519,
            prekey_id,
            private_key,
            public_key,
            not_before_ms: effective_now,
            not_after_ms,
            retain_until_ms: retention_deadline(not_after_ms),
            current: true,
            announcement: announcement.clone(),
        });
        Ok(announcement)
    }

    #[cfg(test)]
    fn current_announcement(&mut self, now_ms: u64) -> Option<&[u8]> {
        let effective_now = self.observe_and_prune(now_ms);
        self.entries
            .iter()
            .rev()
            .find(|entry| entry.current && effective_now < entry.not_after_ms)
            .map(|entry| entry.announcement.as_slice())
    }

    pub(crate) fn key_for_open(
        &mut self,
        suite: u16,
        prekey_id: &[u8; ID_LEN],
        now_ms: u64,
    ) -> Result<&KemPrivateKey, PrekeyError> {
        self.select_for_open(suite, prekey_id, now_ms)
            .map(|(entry, _)| entry.private_key.as_ref())
    }

    pub(crate) fn key_for_open_at(
        &mut self,
        suite: u16,
        prekey_id: &[u8; ID_LEN],
        created_at_ms: u64,
        now_ms: u64,
    ) -> Result<(&KemPrivateKey, u64), PrekeyError> {
        let (entry, effective_now) = self.select_for_open(suite, prekey_id, now_ms)?;
        if created_at_ms < entry.not_before_ms.saturating_sub(CLOCK_SKEW_MS) {
            return Err(PrekeyError::PrekeyNotYetValid);
        }
        if created_at_ms >= entry.not_after_ms.saturating_add(CLOCK_SKEW_MS) {
            return Err(PrekeyError::PrekeyExpired);
        }
        Ok((entry.private_key.as_ref(), effective_now))
    }

    fn select_for_open(
        &mut self,
        suite: u16,
        prekey_id: &[u8; ID_LEN],
        now_ms: u64,
    ) -> Result<(&PrivatePrekey, u64), PrekeyError> {
        let effective_now = self.advance_time(now_ms);
        let selected_expired = self.entries.iter().any(|entry| {
            entry.suite == suite
                && &entry.prekey_id == prekey_id
                && effective_now >= entry.retain_until_ms
        });
        self.prune(effective_now);
        if selected_expired {
            return Err(PrekeyError::RetentionExpired);
        }
        let Some(entry) = self
            .entries
            .iter()
            .find(|entry| entry.suite == suite && &entry.prekey_id == prekey_id)
        else {
            return Err(PrekeyError::PrekeyUnavailable);
        };
        Ok((entry, effective_now))
    }

    pub(crate) fn observe_and_prune(&mut self, now_ms: u64) -> u64 {
        let effective_now = self.advance_time(now_ms);
        self.prune(effective_now);
        effective_now
    }

    pub(crate) fn encode_secret_state(&self) -> Result<SecretStateBytes, PrekeyError> {
        let count = u16::try_from(self.entries.len()).map_err(|_| PrekeyError::Malformed)?;
        let capacity = self
            .entries
            .iter()
            .try_fold(SECRET_STATE_HEADER_LEN, |total, entry| {
                total
                    .checked_add(SECRET_STATE_ENTRY_FIXED_LEN)
                    .and_then(|total| total.checked_add(entry.public_key.len()))
                    .and_then(|total| total.checked_add(entry.announcement.len()))
            })
            .ok_or(PrekeyError::Malformed)?;
        let mut out = Zeroizing::new(Vec::with_capacity(capacity));
        out.extend_from_slice(SECRET_MAGIC);
        out.push(SECRET_STATE_VERSION);
        out.extend_from_slice(&self.greatest_observed_ms.to_be_bytes());
        out.extend_from_slice(&count.to_be_bytes());
        for entry in &self.entries {
            out.push(u8::from(entry.current));
            out.extend_from_slice(&entry.suite.to_be_bytes());
            out.extend_from_slice(&entry.prekey_id);
            let private_key_bytes = entry.private_key.to_bytes();
            out.extend_from_slice(private_key_bytes.as_ref());
            out.extend_from_slice(&entry.public_key);
            out.extend_from_slice(&entry.not_before_ms.to_be_bytes());
            out.extend_from_slice(&entry.not_after_ms.to_be_bytes());
            out.extend_from_slice(&entry.retain_until_ms.to_be_bytes());
            put_u32_bytes(&mut out, &entry.announcement)?;
        }
        debug_assert_eq!(out.len(), capacity);
        Ok(SecretStateBytes(out))
    }

    pub(crate) fn decode_secret_state(
        bytes: SecretStateBytes,
        trusted_root_spki: &[u8],
    ) -> Result<Self, PrekeyError> {
        let mut input = bytes.as_bytes();
        if take_exact(&mut input, SECRET_MAGIC.len())? != SECRET_MAGIC {
            return Err(PrekeyError::Malformed);
        }
        let state_version = take_u8(&mut input)?;
        if !matches!(
            state_version,
            LEGACY_SECRET_STATE_VERSION | SECRET_STATE_VERSION
        ) {
            return Err(PrekeyError::UnsupportedVersion);
        }
        let greatest_observed_ms = take_u64(&mut input)?;
        let count = take_u16(&mut input)? as usize;
        if count > input.len() / SECRET_STATE_ENTRY_MIN_LEN {
            return Err(PrekeyError::Malformed);
        }
        let mut entries = Vec::with_capacity(count);
        let mut current_count = 0usize;
        for _ in 0..count {
            let current = match take_u8(&mut input)? {
                0 => false,
                1 => true,
                _ => return Err(PrekeyError::Malformed),
            };
            current_count += usize::from(current);
            let suite = take_u16(&mut input)?;
            let expected_pk_len = public_key_len(suite)?;
            let prekey_id = take_array(&mut input)?;
            let private_key_bytes = take_exact(&mut input, PRIVATE_KEY_LEN)?;
            let private_key = Box::new(KemPrivateKey::from_bytes(suite, private_key_bytes)?);
            let public_key = take_exact(&mut input, expected_pk_len)?.to_vec();
            let not_before_ms = take_u64(&mut input)?;
            let not_after_ms = take_u64(&mut input)?;
            let retain_until_ms = take_u64(&mut input)?;
            let announcement = take_u32_bytes(&mut input)?.to_vec();
            if not_before_ms >= not_after_ms || retain_until_ms != retention_deadline(not_after_ms)
            {
                return Err(PrekeyError::Malformed);
            }
            let verified = verify_persisted_announcement(
                state_version,
                trusted_root_spki,
                &announcement,
                not_before_ms,
            )?;
            if verified.suite != suite
                || verified.prekey_id != prekey_id
                || verified.public_key != public_key
                || verified.not_before_ms != not_before_ms
                || verified.not_after_ms != not_after_ms
            {
                return Err(PrekeyError::PrekeyMismatch);
            }
            let derived_public = private_key.public_key_bytes();
            if derived_public != public_key {
                return Err(PrekeyError::PrekeyMismatch);
            }
            entries.push(PrivatePrekey {
                suite,
                prekey_id,
                private_key,
                public_key,
                not_before_ms,
                not_after_ms,
                retain_until_ms,
                current,
                announcement,
            });
        }
        if !input.is_empty() || current_count > 1 {
            return Err(PrekeyError::Malformed);
        }
        let mut ids = std::collections::HashSet::new();
        if entries
            .iter()
            .any(|entry| !ids.insert((entry.suite, entry.prekey_id)))
        {
            return Err(PrekeyError::Malformed);
        }
        Ok(Self {
            entries,
            greatest_observed_ms,
        })
    }

    fn advance_time(&mut self, now_ms: u64) -> u64 {
        self.greatest_observed_ms = self.greatest_observed_ms.max(now_ms);
        self.greatest_observed_ms
    }

    fn prune(&mut self, effective_now: u64) {
        self.entries
            .retain(|entry| effective_now < entry.retain_until_ms);
    }
}

fn retention_deadline(prekey_not_after_ms: u64) -> u64 {
    prekey_not_after_ms
        .saturating_add(QUEUE_TTL_MS)
        .saturating_add(CLOCK_SKEW_MS)
        .saturating_add(CLOCK_SKEW_MS)
}

fn current_covers(entry: &PrivatePrekey, desired_not_after: u64) -> bool {
    entry.not_after_ms >= desired_not_after
}

struct CredentialValidity {
    not_after_ms: u64,
}

fn verify_local_credential(
    device: &DeviceIdentity,
    credential: &[u8],
    trusted_root_spki: &[u8],
    now_ms: u64,
) -> Result<CredentialValidity, PrekeyError> {
    let verified = identity::verify_anywhere_with_validity(trusted_root_spki, credential, now_ms)
        .map_err(|_| PrekeyError::InvalidCredential)?;
    if verified.spki() != device.spki() {
        return Err(PrekeyError::PrekeyMismatch);
    }
    Ok(CredentialValidity {
        not_after_ms: verified.not_after(),
    })
}

pub(crate) fn announcement_uses(announcement: &[u8], credential: &[u8]) -> bool {
    parse_announcement(announcement).is_ok_and(|(embedded, _)| embedded == credential)
}

pub(crate) fn verify_announcement(
    trusted_root_spki: &[u8],
    announcement: &[u8],
    now_ms: u64,
) -> Result<VerifiedPrekey, PrekeyError> {
    let (credential, declaration) = parse_announcement(announcement)?;
    let verified = identity::verify_anywhere_with_validity(trusted_root_spki, credential, now_ms)
        .map_err(|_| PrekeyError::InvalidCredential)?;
    if declaration.len() < SIGNATURE_LEN {
        return Err(PrekeyError::Malformed);
    }
    let (core, signature) = declaration.split_at(declaration.len() - SIGNATURE_LEN);
    let parsed = parse_declaration_core(core)?;
    if device_id(verified.spki()) != parsed.device_id
        || credential_digest(credential) != parsed.credential_digest
    {
        return Err(PrekeyError::PrekeyMismatch);
    }
    identity::verify_device_signature(
        verified.spki(),
        &signed_message(PREKEY_DOMAIN, core),
        signature,
    )
    .map_err(|_| PrekeyError::InvalidSignature)?;
    if parsed.prekey_id
        != calculate_prekey_id(
            DECLARATION_VERSION,
            parsed.suite,
            &parsed.device_id,
            &parsed.credential_digest,
            &parsed.public_key,
            parsed.not_before_ms,
            parsed.not_after_ms,
        )
    {
        return Err(PrekeyError::PrekeyMismatch);
    }
    if parsed.not_before_ms >= parsed.not_after_ms
        || parsed.not_after_ms - parsed.not_before_ms > PREKEY_LIFETIME_MS
        || parsed.not_after_ms > verified.not_after()
    {
        return Err(PrekeyError::InvalidValidity);
    }
    if now_ms < parsed.not_before_ms.saturating_sub(CLOCK_SKEW_MS) {
        return Err(PrekeyError::PrekeyNotYetValid);
    }
    if now_ms >= parsed.not_after_ms.saturating_add(CLOCK_SKEW_MS) {
        return Err(PrekeyError::PrekeyExpired);
    }
    validate_public_key(parsed.suite, &parsed.public_key)?;
    Ok(VerifiedPrekey {
        credential_not_before_ms: verified.not_before(),
        credential_not_after_ms: verified.not_after(),
        ..parsed
    })
}

fn verify_persisted_announcement(
    state_version: u8,
    trusted_root_spki: &[u8],
    announcement: &[u8],
    now_ms: u64,
) -> Result<VerifiedPrekey, PrekeyError> {
    let (_, declaration) = parse_announcement(announcement)?;
    let declaration_version = declaration.first().copied().ok_or(PrekeyError::Malformed)?;
    match (state_version, declaration_version) {
        (LEGACY_SECRET_STATE_VERSION, LEGACY_DECLARATION_VERSION)
        | (SECRET_STATE_VERSION, LEGACY_DECLARATION_VERSION) => {
            verify_legacy_announcement(trusted_root_spki, announcement, now_ms)
        }
        (SECRET_STATE_VERSION, DECLARATION_VERSION) => {
            verify_announcement(trusted_root_spki, announcement, now_ms)
        }
        _ => Err(PrekeyError::UnsupportedVersion),
    }
}

fn verify_legacy_announcement(
    trusted_root_spki: &[u8],
    announcement: &[u8],
    now_ms: u64,
) -> Result<VerifiedPrekey, PrekeyError> {
    let (credential, declaration) = parse_announcement(announcement)?;
    let verified = identity::verify_anywhere_with_validity(trusted_root_spki, credential, now_ms)
        .map_err(|_| PrekeyError::InvalidCredential)?;
    if declaration.len() < SIGNATURE_LEN {
        return Err(PrekeyError::Malformed);
    }
    let (core, signature) = declaration.split_at(declaration.len() - SIGNATURE_LEN);
    let mut parsed = parse_legacy_declaration_core(core)?;
    if device_id(verified.spki()) != parsed.device_id {
        return Err(PrekeyError::PrekeyMismatch);
    }
    identity::verify_device_signature(
        verified.spki(),
        &signed_message(PREKEY_DOMAIN, core),
        signature,
    )
    .map_err(|_| PrekeyError::InvalidSignature)?;
    if parsed.prekey_id
        != calculate_legacy_prekey_id(
            parsed.suite,
            &parsed.device_id,
            &parsed.public_key,
            parsed.not_before_ms,
            parsed.not_after_ms,
        )
    {
        return Err(PrekeyError::PrekeyMismatch);
    }
    if parsed.not_before_ms >= parsed.not_after_ms
        || parsed.not_after_ms - parsed.not_before_ms > PREKEY_LIFETIME_MS
        || parsed.not_after_ms > verified.not_after()
    {
        return Err(PrekeyError::InvalidValidity);
    }
    if now_ms < parsed.not_before_ms.saturating_sub(CLOCK_SKEW_MS) {
        return Err(PrekeyError::PrekeyNotYetValid);
    }
    if now_ms >= parsed.not_after_ms.saturating_add(CLOCK_SKEW_MS) {
        return Err(PrekeyError::PrekeyExpired);
    }
    validate_public_key(parsed.suite, &parsed.public_key)?;
    parsed.credential_digest = credential_digest(credential);
    parsed.credential_not_before_ms = verified.not_before();
    parsed.credential_not_after_ms = verified.not_after();
    Ok(parsed)
}

pub(crate) fn device_id(spki: &[u8]) -> [u8; ID_LEN] {
    identity::mesh_id(spki)
}

fn signed_message(domain: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(domain.len() + 1 + payload.len());
    out.extend_from_slice(domain);
    out.push(0);
    out.extend_from_slice(payload);
    out
}

fn credential_digest(credential: &[u8]) -> [u8; ID_LEN] {
    ring::digest::digest(&ring::digest::SHA256, credential)
        .as_ref()
        .try_into()
        .expect("sha256 length")
}

fn calculate_legacy_prekey_id(
    suite: u16,
    device_id: &[u8; ID_LEN],
    public_key: &[u8],
    not_before_ms: u64,
    not_after_ms: u64,
) -> [u8; ID_LEN] {
    let mut input = Vec::new();
    input.extend_from_slice(PREKEY_ID_DOMAIN);
    input.push(0);
    input.push(LEGACY_DECLARATION_VERSION);
    input.extend_from_slice(&suite.to_be_bytes());
    input.extend_from_slice(device_id);
    put_u16_bytes(&mut input, public_key).expect("fixed public key length");
    input.extend_from_slice(&not_before_ms.to_be_bytes());
    input.extend_from_slice(&not_after_ms.to_be_bytes());
    let digest = ring::digest::digest(&ring::digest::SHA256, &input);
    digest.as_ref().try_into().expect("sha256 length")
}

fn calculate_prekey_id(
    version: u8,
    suite: u16,
    device_id: &[u8; ID_LEN],
    credential_digest: &[u8; ID_LEN],
    public_key: &[u8],
    not_before_ms: u64,
    not_after_ms: u64,
) -> [u8; ID_LEN] {
    let mut input = Vec::new();
    input.extend_from_slice(PREKEY_ID_DOMAIN);
    input.push(0);
    input.push(version);
    input.extend_from_slice(&suite.to_be_bytes());
    input.extend_from_slice(device_id);
    input.extend_from_slice(credential_digest);
    put_u16_bytes(&mut input, public_key).expect("fixed public key length");
    input.extend_from_slice(&not_before_ms.to_be_bytes());
    input.extend_from_slice(&not_after_ms.to_be_bytes());
    let digest = ring::digest::digest(&ring::digest::SHA256, &input);
    digest.as_ref().try_into().expect("sha256 length")
}

fn encode_declaration_core(
    suite: u16,
    device_id: &[u8; ID_LEN],
    credential_digest: &[u8; ID_LEN],
    prekey_id: &[u8; ID_LEN],
    public_key: &[u8],
    not_before_ms: u64,
    not_after_ms: u64,
) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(DECLARATION_VERSION);
    out.extend_from_slice(&suite.to_be_bytes());
    out.extend_from_slice(device_id);
    out.extend_from_slice(credential_digest);
    out.extend_from_slice(prekey_id);
    put_u16_bytes(&mut out, public_key).expect("fixed public key length");
    out.extend_from_slice(&not_before_ms.to_be_bytes());
    out.extend_from_slice(&not_after_ms.to_be_bytes());
    out
}

fn parse_declaration_core(bytes: &[u8]) -> Result<VerifiedPrekey, PrekeyError> {
    let mut input = bytes;
    if take_u8(&mut input)? != DECLARATION_VERSION {
        return Err(PrekeyError::UnsupportedVersion);
    }
    let suite = take_u16(&mut input)?;
    let expected_pk_len = public_key_len(suite)?;
    let device_id = take_array(&mut input)?;
    let credential_digest = take_array(&mut input)?;
    let prekey_id = take_array(&mut input)?;
    let public_key = take_u16_bytes(&mut input)?;
    if public_key.len() != expected_pk_len {
        return Err(PrekeyError::Malformed);
    }
    let public_key = public_key.to_vec();
    let not_before_ms = take_u64(&mut input)?;
    let not_after_ms = take_u64(&mut input)?;
    if !input.is_empty() {
        return Err(PrekeyError::Malformed);
    }
    Ok(VerifiedPrekey {
        suite,
        device_id,
        prekey_id,
        public_key,
        credential_digest,
        not_before_ms,
        not_after_ms,
        credential_not_before_ms: 0,
        credential_not_after_ms: u64::MAX,
    })
}

fn parse_legacy_declaration_core(bytes: &[u8]) -> Result<VerifiedPrekey, PrekeyError> {
    let mut input = bytes;
    if take_u8(&mut input)? != LEGACY_DECLARATION_VERSION {
        return Err(PrekeyError::UnsupportedVersion);
    }
    let suite = take_u16(&mut input)?;
    let expected_pk_len = public_key_len(suite)?;
    let device_id = take_array(&mut input)?;
    let prekey_id = take_array(&mut input)?;
    let public_key = take_u16_bytes(&mut input)?;
    if public_key.len() != expected_pk_len {
        return Err(PrekeyError::Malformed);
    }
    let public_key = public_key.to_vec();
    let not_before_ms = take_u64(&mut input)?;
    let not_after_ms = take_u64(&mut input)?;
    if !input.is_empty() {
        return Err(PrekeyError::Malformed);
    }
    Ok(VerifiedPrekey {
        suite,
        device_id,
        prekey_id,
        public_key,
        credential_digest: [0; ID_LEN],
        not_before_ms,
        not_after_ms,
        credential_not_before_ms: 0,
        credential_not_after_ms: u64::MAX,
    })
}

fn encode_announcement(credential: &[u8], declaration: &[u8]) -> Result<Vec<u8>, PrekeyError> {
    let mut out = vec![ANNOUNCEMENT_VERSION];
    put_u32_bytes(&mut out, credential)?;
    put_u32_bytes(&mut out, declaration)?;
    Ok(out)
}

fn parse_announcement(bytes: &[u8]) -> Result<(&[u8], &[u8]), PrekeyError> {
    let mut input = bytes;
    if take_u8(&mut input)? != ANNOUNCEMENT_VERSION {
        return Err(PrekeyError::UnsupportedVersion);
    }
    let credential = take_u32_bytes(&mut input)?;
    let declaration = take_u32_bytes(&mut input)?;
    if !input.is_empty() {
        return Err(PrekeyError::Malformed);
    }
    Ok((credential, declaration))
}

fn put_u16_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), PrekeyError> {
    let len = u16::try_from(bytes.len()).map_err(|_| PrekeyError::Malformed)?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn put_u32_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), PrekeyError> {
    let len = u32::try_from(bytes.len()).map_err(|_| PrekeyError::Malformed)?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn take_u8(input: &mut &[u8]) -> Result<u8, PrekeyError> {
    Ok(take_exact(input, 1)?[0])
}

fn take_u16(input: &mut &[u8]) -> Result<u16, PrekeyError> {
    Ok(u16::from_be_bytes(
        take_exact(input, 2)?
            .try_into()
            .map_err(|_| PrekeyError::Malformed)?,
    ))
}

fn take_u64(input: &mut &[u8]) -> Result<u64, PrekeyError> {
    Ok(u64::from_be_bytes(
        take_exact(input, 8)?
            .try_into()
            .map_err(|_| PrekeyError::Malformed)?,
    ))
}

fn take_array(input: &mut &[u8]) -> Result<[u8; ID_LEN], PrekeyError> {
    take_exact(input, ID_LEN)?
        .try_into()
        .map_err(|_| PrekeyError::Malformed)
}

fn take_u16_bytes<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], PrekeyError> {
    let len = take_u16(input)? as usize;
    take_exact(input, len)
}

fn take_u32_bytes<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], PrekeyError> {
    let len = u32::from_be_bytes(
        take_exact(input, 4)?
            .try_into()
            .map_err(|_| PrekeyError::Malformed)?,
    ) as usize;
    take_exact(input, len)
}

fn take_exact<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8], PrekeyError> {
    if input.len() < len {
        return Err(PrekeyError::Malformed);
    }
    let (head, tail) = input.split_at(len);
    *input = tail;
    Ok(head)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intercom::mesh::identity::{join_local, RootAuthority};

    fn temp_dir(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "pi-famulus-prekey-{label}-{}",
            uuid::Uuid::new_v4()
        ))
    }

    fn signed_entry_announcement(
        entry: &PrivatePrekey,
        device: &DeviceIdentity,
        credential: &[u8],
    ) -> Vec<u8> {
        let digest = credential_digest(credential);
        let mut declaration = encode_declaration_core(
            entry.suite,
            &device_id(device.spki()),
            &digest,
            &entry.prekey_id,
            &entry.public_key,
            entry.not_before_ms,
            entry.not_after_ms,
        );
        declaration.extend_from_slice(
            &device.sign(&signed_message(PREKEY_DOMAIN, &declaration)).unwrap(),
        );
        encode_announcement(credential, &declaration).unwrap()
    }

    fn legacy_signed_entry_announcement(
        entry: &PrivatePrekey,
        device: &DeviceIdentity,
        credential: &[u8],
    ) -> Vec<u8> {
        let device_id = device_id(device.spki());
        let mut core = Vec::new();
        core.push(LEGACY_DECLARATION_VERSION);
        core.extend_from_slice(&entry.suite.to_be_bytes());
        core.extend_from_slice(&device_id);
        core.extend_from_slice(&entry.prekey_id);
        put_u16_bytes(&mut core, &entry.public_key).unwrap();
        core.extend_from_slice(&entry.not_before_ms.to_be_bytes());
        core.extend_from_slice(&entry.not_after_ms.to_be_bytes());
        let signature = device.sign(&signed_message(PREKEY_DOMAIN, &core)).unwrap();
        core.extend_from_slice(&signature);
        encode_announcement(credential, &core).unwrap()
    }

    fn hand_signed_announcement(
        device: &DeviceIdentity,
        credential: &[u8],
        not_before_ms: u64,
        not_after_ms: u64,
    ) -> Vec<u8> {
        let (_, public_key) = XWing::gen_keypair();
        let public_key = public_key.to_bytes().to_vec();
        let device_id = device_id(device.spki());
        let credential_digest = credential_digest(credential);
        let prekey_id = calculate_prekey_id(
            DECLARATION_VERSION,
            SUITE_ID,
            &device_id,
            &credential_digest,
            &public_key,
            not_before_ms,
            not_after_ms,
        );
        let mut declaration = encode_declaration_core(
            SUITE_ID,
            &device_id,
            &credential_digest,
            &prekey_id,
            &public_key,
            not_before_ms,
            not_after_ms,
        );
        declaration.extend_from_slice(
            &device
                .sign(&signed_message(PREKEY_DOMAIN, &declaration))
                .unwrap(),
        );
        encode_announcement(credential, &declaration).unwrap()
    }

    #[test]
    fn hand_signed_declaration_over_24_hours_is_rejected() {
        let now = 1_000_000;
        let dir = temp_dir("declaration-over-24h");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let announcement = hand_signed_announcement(
            &initialized.device,
            initialized.credential.as_bytes(),
            now,
            now + PREKEY_LIFETIME_MS + 1,
        );

        assert_eq!(
            verify_announcement(initialized.authority.root_spki(), &announcement, now),
            Err(PrekeyError::InvalidValidity)
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hand_signed_declaration_beyond_credential_expiry_is_rejected() {
        let now = 1_000_000;
        let credential_lifetime = PREKEY_LIFETIME_MS / 2;
        let dir = temp_dir("declaration-beyond-credential");
        let initialized = RootAuthority::init(&dir, "recipient", now, credential_lifetime).unwrap();
        let announcement = hand_signed_announcement(
            &initialized.device,
            initialized.credential.as_bytes(),
            now,
            now + credential_lifetime + 1,
        );

        assert_eq!(
            verify_announcement(initialized.authority.root_spki(), &announcement, now),
            Err(PrekeyError::InvalidValidity)
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn signed_prekey_announcement_is_bound_to_mesh_credential() {
        let now = 1_000_000;
        let dir = temp_dir("announcement");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();

        let announcement = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now,
            )
            .unwrap();
        let verified =
            verify_announcement(initialized.authority.root_spki(), &announcement, now).unwrap();

        assert_eq!(verified.device_id, device_id(initialized.device.spki()));
        assert_eq!(verified.suite, SUITE_ID);
        assert_eq!(verified.not_before_ms, now);
        assert_eq!(verified.not_after_ms, now + PREKEY_LIFETIME_MS);
        assert_eq!(verified.credential_not_before_ms, now);
        assert_eq!(
            verified.credential_not_after_ms,
            now + 14 * PREKEY_LIFETIME_MS
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prekey_unsigned_swapped_or_wrong_credential_is_refused() {
        let now = 1_000_000;
        let root_dir = temp_dir("prekey-tamper-root");
        let other_dir = temp_dir("prekey-tamper-other");
        let mut root =
            RootAuthority::init(&root_dir, "root", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let invite = root
            .authority
            .create_invite(now, 7 * PREKEY_LIFETIME_MS, Vec::new())
            .unwrap();
        let other = join_local(&other_dir, invite.expose_secret(), "other", now).unwrap();
        let mut ring = PrekeyRing::default();
        let announcement = ring
            .current_or_rotate(
                &root.device,
                root.credential.as_bytes(),
                root.authority.root_spki(),
                now,
            )
            .unwrap();

        let mut unsigned = announcement.clone();
        *unsigned.last_mut().unwrap() ^= 1;
        assert_eq!(
            verify_announcement(root.authority.root_spki(), &unsigned, now),
            Err(PrekeyError::InvalidSignature)
        );

        let (credential, declaration) = parse_announcement(&announcement).unwrap();
        let mut swapped_declaration = declaration.to_vec();
        let public_key_offset = 1 + 2 + ID_LEN + ID_LEN + ID_LEN + 2;
        swapped_declaration[public_key_offset] ^= 1;
        let swapped = encode_announcement(credential, &swapped_declaration).unwrap();
        assert_eq!(
            verify_announcement(root.authority.root_spki(), &swapped, now),
            Err(PrekeyError::InvalidSignature)
        );

        let wrong_credential =
            encode_announcement(other.credential.as_bytes(), declaration).unwrap();
        assert_eq!(
            verify_announcement(root.authority.root_spki(), &wrong_credential, now),
            Err(PrekeyError::PrekeyMismatch)
        );

        std::fs::remove_dir_all(root_dir).unwrap();
        std::fs::remove_dir_all(other_dir).unwrap();
    }

    #[test]
    fn prekey_announcement_rejects_same_device_credential_swap() {
        let now = 1_000_000;
        let dir = temp_dir("prekey-same-device-credential-swap");
        let mut initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let announcement = PrekeyRing::default()
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now,
            )
            .unwrap();
        let renewed = initialized.authority
            .issue_for(initialized.device.spki(), now, 14 * PREKEY_LIFETIME_MS)
            .unwrap();
        let (_, declaration) = parse_announcement(&announcement).unwrap();
        let swapped = encode_announcement(renewed.as_bytes(), declaration).unwrap();

        assert_eq!(
            verify_announcement(initialized.authority.root_spki(), &swapped, now),
            Err(PrekeyError::PrekeyMismatch)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prekey_expiry_and_not_before_use_exact_skew_boundaries() {
        let now = 1_000_000;
        let dir = temp_dir("prekey-time");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();
        let issued_at = now + 2 * CLOCK_SKEW_MS;
        let announcement = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                issued_at,
            )
            .unwrap();

        verify_announcement(
            initialized.authority.root_spki(),
            &announcement,
            issued_at - CLOCK_SKEW_MS,
        )
        .unwrap();
        assert_eq!(
            verify_announcement(
                initialized.authority.root_spki(),
                &announcement,
                issued_at - CLOCK_SKEW_MS - 1,
            ),
            Err(PrekeyError::PrekeyNotYetValid)
        );
        verify_announcement(
            initialized.authority.root_spki(),
            &announcement,
            issued_at + PREKEY_LIFETIME_MS + CLOCK_SKEW_MS - 1,
        )
        .unwrap();
        assert_eq!(
            verify_announcement(
                initialized.authority.root_spki(),
                &announcement,
                issued_at + PREKEY_LIFETIME_MS + CLOCK_SKEW_MS,
            ),
            Err(PrekeyError::PrekeyExpired)
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn expired_credential_cannot_validate_its_prekey_announcement() {
        let now = 1_000_000;
        let dir = temp_dir("expired-credential");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 2 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();
        let announcement = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now,
            )
            .unwrap();

        assert_eq!(
            verify_announcement(
                initialized.authority.root_spki(),
                &announcement,
                now + 2 * PREKEY_LIFETIME_MS + CLOCK_SKEW_MS,
            ),
            Err(PrekeyError::InvalidCredential)
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn first_credential_can_publish_a_bound_prekey() {
        let now = 1_000_000;
        let root_dir = temp_dir("first-root");
        let member_dir = temp_dir("first-member");
        let mut root =
            RootAuthority::init(&root_dir, "root", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let invite = root
            .authority
            .create_invite(now, 2 * PREKEY_LIFETIME_MS, Vec::new())
            .unwrap();
        let member = join_local(&member_dir, invite.expose_secret(), "member", now).unwrap();
        let mut ring = PrekeyRing::default();
        let announcement = ring
            .current_or_rotate(
                &member.device,
                member.credential.as_bytes(),
                root.authority.root_spki(),
                now,
            )
            .unwrap();
        let verified = verify_announcement(root.authority.root_spki(), &announcement, now).unwrap();
        assert_eq!(verified.device_id, device_id(member.device.spki()));
        assert_eq!(verified.not_after_ms, now + PREKEY_LIFETIME_MS);

        std::fs::remove_dir_all(root_dir).unwrap();
        std::fs::remove_dir_all(member_dir).unwrap();
    }

    #[test]
    fn retained_key_expires_once_and_clock_rollback_does_not_revive_it() {
        let now = 1_000_000;
        let dir = temp_dir("retention");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();
        let first_announcement = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now,
            )
            .unwrap();
        let first =
            verify_announcement(initialized.authority.root_spki(), &first_announcement, now)
                .unwrap();
        ring.current_or_rotate(
            &initialized.device,
            initialized.credential.as_bytes(),
            initialized.authority.root_spki(),
            now + PREKEY_LIFETIME_MS,
        )
        .unwrap();
        let retain_until = first.not_after_ms + QUEUE_TTL_MS + 2 * CLOCK_SKEW_MS;

        ring.key_for_open(SUITE_ID, &first.prekey_id, retain_until - 1)
            .unwrap();
        assert!(matches!(
            ring.key_for_open(SUITE_ID, &first.prekey_id, retain_until),
            Err(PrekeyError::RetentionExpired)
        ));
        assert!(matches!(
            ring.key_for_open(SUITE_ID, &first.prekey_id, now),
            Err(PrekeyError::PrekeyUnavailable)
        ));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restored_cached_current_is_never_reused_for_another_device() {
        let now = 1_000_000;
        let a_dir = temp_dir("cached-current-a");
        let b_dir = temp_dir("cached-current-b");
        let a = RootAuthority::init(&a_dir, "a", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let b = RootAuthority::init(&b_dir, "b", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut b_ring = PrekeyRing::default();
        let b_announcement = b_ring
            .current_or_rotate(
                &b.device,
                b.credential.as_bytes(),
                b.authority.root_spki(),
                now,
            )
            .unwrap();
        let state = b_ring.encode_secret_state().unwrap();
        let mut restored =
            PrekeyRing::decode_secret_state(state, b.authority.root_spki()).unwrap();

        let returned = restored
            .current_or_rotate(
                &a.device,
                a.credential.as_bytes(),
                a.authority.root_spki(),
                now,
            )
            .unwrap();
        let verified = verify_announcement(a.authority.root_spki(), &returned, now).unwrap();

        assert_ne!(returned, b_announcement);
        assert_eq!(verified.device_id(), device_id(a.device.spki()));

        std::fs::remove_dir_all(a_dir).unwrap();
        std::fs::remove_dir_all(b_dir).unwrap();
    }

    #[test]
    fn current_or_rotate_reuses_until_expiry_then_rotates() {
        let now = 1_000_000;
        let dir = temp_dir("rotation-policy");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();
        let first = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now,
            )
            .unwrap();
        let reused = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now + PREKEY_LIFETIME_MS - 1,
            )
            .unwrap();
        let rotated = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now + PREKEY_LIFETIME_MS,
            )
            .unwrap();

        assert_eq!(reused, first);
        assert_ne!(rotated, first);
        let current = verify_announcement(
            initialized.authority.root_spki(),
            &rotated,
            now + PREKEY_LIFETIME_MS,
        )
        .unwrap();
        assert_eq!(current.not_before_ms, now + PREKEY_LIFETIME_MS);
        assert!(current.not_after_ms > current.not_before_ms);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn credential_renewal_rotates_early_for_a_full_declaration() {
        let now = 1_000_000;
        let dir = temp_dir("renewal-rotation");
        let mut initialized =
            RootAuthority::init(&dir, "recipient", now, PREKEY_LIFETIME_MS / 2).unwrap();
        let mut ring = PrekeyRing::default();
        let first = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now,
            )
            .unwrap();
        let renewal_at = now + PREKEY_LIFETIME_MS / 4;
        let renewed = initialized
            .authority
            .issue_for(
                initialized.device.spki(),
                renewal_at,
                14 * PREKEY_LIFETIME_MS,
            )
            .unwrap();
        let rotated = ring
            .rotate_for_credential_renewal(
                &initialized.device,
                renewed.as_bytes(),
                initialized.authority.root_spki(),
                renewal_at,
            )
            .unwrap();
        let verified =
            verify_announcement(initialized.authority.root_spki(), &rotated, renewal_at).unwrap();

        assert_ne!(rotated, first);
        assert_eq!(verified.not_before_ms, renewal_at);
        assert_eq!(verified.not_after_ms, renewal_at + PREKEY_LIFETIME_MS);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn credential_renewal_never_reuses_an_announcement_with_old_credential() {
        let now = 1_000_000;
        let dir = temp_dir("renewal-credential-binding");
        let mut initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();
        let first = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now,
            )
            .unwrap();
        let renewed = initialized
            .authority
            .issue_for(initialized.device.spki(), now, PREKEY_LIFETIME_MS / 2)
            .unwrap();
        let returned = ring
            .rotate_for_credential_renewal(
                &initialized.device,
                renewed.as_bytes(),
                initialized.authority.root_spki(),
                now,
            )
            .unwrap();

        assert_ne!(returned, first);
        assert!(announcement_uses(&returned, renewed.as_bytes()));
        assert!(!announcement_uses(&returned, initialized.credential.as_bytes()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn observing_one_key_prunes_every_key_past_retention() {
        let now = 1_000_000;
        let dir = temp_dir("prune-all");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();
        let first_announcement = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now,
            )
            .unwrap();
        let first =
            verify_announcement(initialized.authority.root_spki(), &first_announcement, now)
                .unwrap();
        let second_announcement = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now + PREKEY_LIFETIME_MS,
            )
            .unwrap();
        let second = verify_announcement(
            initialized.authority.root_spki(),
            &second_announcement,
            now + PREKEY_LIFETIME_MS,
        )
        .unwrap();
        let first_retain_until = first.not_after_ms + QUEUE_TTL_MS + 2 * CLOCK_SKEW_MS;

        ring.key_for_open(SUITE_ID, &second.prekey_id, first_retain_until)
            .unwrap();
        assert!(matches!(
            ring.key_for_open(SUITE_ID, &first.prekey_id, first_retain_until),
            Err(PrekeyError::PrekeyUnavailable)
        ));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn clock_rollback_does_not_backdate_a_new_declaration() {
        let now = 1_000_000;
        let dir = temp_dir("rollback-rotation");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();
        ring.current_or_rotate(
            &initialized.device,
            initialized.credential.as_bytes(),
            initialized.authority.root_spki(),
            now + PREKEY_LIFETIME_MS,
        )
        .unwrap();
        let announcement = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now,
            )
            .unwrap();
        let verified = verify_announcement(
            initialized.authority.root_spki(),
            &announcement,
            now + PREKEY_LIFETIME_MS,
        )
        .unwrap();
        assert_eq!(verified.not_before_ms, now + PREKEY_LIFETIME_MS);

        std::fs::remove_dir_all(dir).unwrap();
    }

    // migration safety: bytes emitted by the v1 encoder at 9f9da83, not a
    // current-state blob with only its version byte rewritten.
    #[test]
    fn authentic_v1_secret_state_loads_and_migrates_without_losing_retained_keys() {
        let root_spki = include_bytes!("testdata/prekey-root-spki-v1.bin");
        let first_id: [u8; ID_LEN] = include_bytes!("testdata/prekey-first-id-v1.bin")
            .as_slice()
            .try_into()
            .unwrap();
        let bytes = include_bytes!("testdata/prekey-secret-state-v1.bin").to_vec();

        let mut restored =
            PrekeyRing::decode_secret_state(SecretStateBytes::new(bytes), root_spki).unwrap();

        assert_eq!(restored.greatest_observed_ms, 173_800_000);
        assert_eq!(restored.entries.len(), 2);
        restored
            .key_for_open(SUITE_X25519, &first_id, 173_800_000)
            .unwrap();
        let migrated = restored.encode_secret_state().unwrap();
        assert_eq!(
            migrated.as_bytes()[SECRET_MAGIC.len()],
            SECRET_STATE_VERSION
        );
        let migrated = PrekeyRing::decode_secret_state(migrated, root_spki).unwrap();
        assert_eq!(migrated.entries.len(), 2);
    }

    // invariant: compatibility retains every current secret-state validation.
    #[test]
    fn v1_secret_state_revalidates_credentials_signatures_keys_and_lifetimes() {
        let root_spki = include_bytes!("testdata/prekey-root-spki-v1.bin");
        let fixture = include_bytes!("testdata/prekey-secret-state-v1.bin");

        assert!(matches!(
            PrekeyRing::decode_secret_state(
                SecretStateBytes::new(fixture.to_vec()),
                b"not the fixture root",
            ),
            Err(PrekeyError::InvalidCredential)
        ));

        let mut bad_signature = fixture.to_vec();
        *bad_signature.last_mut().unwrap() ^= 1;
        assert!(matches!(
            PrekeyRing::decode_secret_state(SecretStateBytes::new(bad_signature), root_spki),
            Err(PrekeyError::InvalidSignature)
        ));

        let mut wrong_private_key = fixture.to_vec();
        let private_key_offset = SECRET_STATE_HEADER_LEN + 1 + 2 + ID_LEN;
        wrong_private_key[private_key_offset + 10] ^= 1;
        assert!(matches!(
            PrekeyRing::decode_secret_state(SecretStateBytes::new(wrong_private_key), root_spki),
            Err(PrekeyError::Malformed | PrekeyError::PrekeyMismatch)
        ));

        let now = 1_000_000;
        let dir = temp_dir("v1-secret-overlong-lifetime");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();
        ring.current_or_rotate(
            &initialized.device,
            initialized.credential.as_bytes(),
            initialized.authority.root_spki(),
            now,
        )
        .unwrap();
        let entry = &mut ring.entries[0];
        entry.not_after_ms = now + PREKEY_LIFETIME_MS + 1;
        entry.retain_until_ms = retention_deadline(entry.not_after_ms);
        entry.prekey_id = calculate_legacy_prekey_id(
            entry.suite,
            &device_id(initialized.device.spki()),
            &entry.public_key,
            entry.not_before_ms,
            entry.not_after_ms,
        );
        entry.announcement = legacy_signed_entry_announcement(
            entry,
            &initialized.device,
            initialized.credential.as_bytes(),
        );
        let mut overlong = ring.encode_secret_state().unwrap();
        overlong.0[SECRET_MAGIC.len()] = LEGACY_SECRET_STATE_VERSION;
        assert!(matches!(
            PrekeyRing::decode_secret_state(overlong, initialized.authority.root_spki()),
            Err(PrekeyError::InvalidValidity)
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn secret_state_rejects_impossible_entry_count() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(SECRET_MAGIC);
        bytes.push(SECRET_STATE_VERSION);
        bytes.extend_from_slice(&0_u64.to_be_bytes());
        bytes.extend_from_slice(&u16::MAX.to_be_bytes());
        assert!(matches!(
            PrekeyRing::decode_secret_state(SecretStateBytes::new(bytes), b"unused"),
            Err(PrekeyError::Malformed)
        ));
    }

    #[test]
    fn secret_state_revalidates_announcement_signature_id_and_lifetime() {
        let now = 1_000_000;
        let dir = temp_dir("secret-state-revalidation");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let make_ring = || {
            let mut ring = PrekeyRing::default();
            ring.current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now,
            ).unwrap();
            ring
        };

        let mut bad_signature = make_ring().encode_secret_state().unwrap();
        *bad_signature.0.last_mut().unwrap() ^= 1;
        assert!(matches!(
            PrekeyRing::decode_secret_state(bad_signature, initialized.authority.root_spki()),
            Err(PrekeyError::InvalidSignature)
        ));

        let mut bad_id = make_ring();
        bad_id.entries[0].prekey_id = [7; ID_LEN];
        bad_id.entries[0].announcement = signed_entry_announcement(
            &bad_id.entries[0], &initialized.device, initialized.credential.as_bytes(),
        );
        assert!(matches!(
            PrekeyRing::decode_secret_state(
                bad_id.encode_secret_state().unwrap(), initialized.authority.root_spki(),
            ),
            Err(PrekeyError::PrekeyMismatch)
        ));

        let mut overlong = make_ring();
        overlong.entries[0].not_after_ms = now + PREKEY_LIFETIME_MS + 1;
        overlong.entries[0].retain_until_ms = retention_deadline(overlong.entries[0].not_after_ms);
        let digest = credential_digest(initialized.credential.as_bytes());
        overlong.entries[0].prekey_id = calculate_prekey_id(
            DECLARATION_VERSION,
            overlong.entries[0].suite,
            &device_id(initialized.device.spki()),
            &digest,
            &overlong.entries[0].public_key,
            overlong.entries[0].not_before_ms,
            overlong.entries[0].not_after_ms,
        );
        overlong.entries[0].announcement = signed_entry_announcement(
            &overlong.entries[0], &initialized.device, initialized.credential.as_bytes(),
        );
        assert!(matches!(
            PrekeyRing::decode_secret_state(
                overlong.encode_secret_state().unwrap(), initialized.authority.root_spki(),
            ),
            Err(PrekeyError::InvalidValidity)
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn secret_state_rejects_a_retention_deadline_missing_the_second_skew() {
        let now = 1_000_000;
        let dir = temp_dir("secret-retention-deadline");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();
        let announcement = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now,
            )
            .unwrap();
        let verified =
            verify_announcement(initialized.authority.root_spki(), &announcement, now).unwrap();
        let mut encoded = ring.encode_secret_state().unwrap();
        let retain_until_offset =
            SECRET_STATE_HEADER_LEN + 1 + 2 + ID_LEN + PRIVATE_KEY_LEN + verified.public_key().len() + 2 * 8;
        let stale_deadline = verified.not_after_ms + QUEUE_TTL_MS + CLOCK_SKEW_MS;
        encoded.0[retain_until_offset..retain_until_offset + 8]
            .copy_from_slice(&stale_deadline.to_be_bytes());

        assert!(matches!(
            PrekeyRing::decode_secret_state(encoded, initialized.authority.root_spki()),
            Err(PrekeyError::Malformed)
        ));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn secret_state_bytes_redact_debug_and_support_explicit_zeroization() {
        use zeroize::Zeroize;

        let mut bytes = SecretStateBytes::new(vec![0x42; 32]);
        assert_eq!(format!("{bytes:?}"), "SecretStateBytes(<redacted>)");
        bytes.0.zeroize();
        assert!(bytes.as_bytes().iter().all(|byte| *byte == 0));
    }

    #[test]
    fn secret_ring_round_trip_preserves_current_and_retained_keys() {
        let now = 1_000_000;
        let dir = temp_dir("secret-state");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();
        let first_announcement = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now,
            )
            .unwrap();
        let first =
            verify_announcement(initialized.authority.root_spki(), &first_announcement, now)
                .unwrap();
        let current = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now + PREKEY_LIFETIME_MS,
            )
            .unwrap();

        let persisted_floor = now + 2 * PREKEY_LIFETIME_MS;
        ring.key_for_open(SUITE_ID, &first.prekey_id, persisted_floor)
            .unwrap();
        let encoded = ring.encode_secret_state().unwrap();
        assert_eq!(encoded.0.capacity(), encoded.as_bytes().len());
        let mut restored = PrekeyRing::decode_secret_state(
            encoded,
            initialized.authority.root_spki(),
        )
        .unwrap();
        assert_eq!(restored.current_announcement(now), None);

        let rotated = restored
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now,
            )
            .unwrap();
        assert_ne!(rotated, current);
        let verified =
            verify_announcement(initialized.authority.root_spki(), &rotated, persisted_floor)
                .unwrap();
        assert_eq!(verified.not_before_ms, persisted_floor);

        let retain_until = first.not_after_ms + QUEUE_TTL_MS + 2 * CLOCK_SKEW_MS;
        restored
            .key_for_open(SUITE_ID, &first.prekey_id, retain_until - 1)
            .unwrap();
        assert!(matches!(
            restored.key_for_open(SUITE_ID, &first.prekey_id, retain_until),
            Err(PrekeyError::RetentionExpired)
        ));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn xwing_prekey_generates_signs_verifies_and_persists() {
        let now = 1_000_000;
        let dir = temp_dir("xwing-prekey");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();

        let announcement = ring
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now,
            )
            .unwrap();
        let verified =
            verify_announcement(initialized.authority.root_spki(), &announcement, now).unwrap();

        assert_eq!(verified.suite(), SUITE_XWING);
        assert_eq!(verified.public_key().len(), XWING_PUBLIC_KEY_LEN);

        let encoded = ring.encode_secret_state().unwrap();
        let mut restored =
            PrekeyRing::decode_secret_state(encoded, initialized.authority.root_spki()).unwrap();
        let key = restored
            .key_for_open(SUITE_XWING, &verified.prekey_id(), now)
            .unwrap();
        assert_eq!(key.suite(), SUITE_XWING);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn x25519_prekey_announcement_and_state_remain_verifiable() {
        let now = 1_000_000;
        let dir = temp_dir("x25519-compat");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();

        let announcement = ring
            .rotate_x25519_for_test(
                &initialized.device,
                initialized.credential.as_bytes(),
                now,
                now + 14 * PREKEY_LIFETIME_MS,
            )
            .unwrap();
        let verified =
            verify_announcement(initialized.authority.root_spki(), &announcement, now).unwrap();

        assert_eq!(verified.suite(), SUITE_X25519);
        assert_eq!(verified.public_key().len(), X25519_PUBLIC_KEY_LEN);

        let encoded = ring.encode_secret_state().unwrap();
        let mut restored =
            PrekeyRing::decode_secret_state(encoded, initialized.authority.root_spki()).unwrap();
        let upgraded = restored
            .current_or_rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now + 1,
            )
            .unwrap();
        let upgraded_verified =
            verify_announcement(initialized.authority.root_spki(), &upgraded, now + 1).unwrap();
        assert_eq!(upgraded_verified.suite(), SUITE_XWING);
        let key = restored
            .key_for_open(SUITE_X25519, &verified.prekey_id(), now + 1)
            .unwrap();
        assert_eq!(key.suite(), SUITE_X25519);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unsupported_suite_and_wrong_public_key_length_are_rejected() {
        let now = 1_000_000;
        let dir = temp_dir("suite-rejection");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let credential = initialized.credential.as_bytes();
        let dev_id = device_id(initialized.device.spki());
        let cred_digest = credential_digest(credential);

        let sign_with = |suite: u16, pk: &[u8]| -> Vec<u8> {
            let prekey_id = calculate_prekey_id(
                DECLARATION_VERSION,
                suite,
                &dev_id,
                &cred_digest,
                pk,
                now,
                now + PREKEY_LIFETIME_MS,
            );
            let mut decl = encode_declaration_core(
                suite,
                &dev_id,
                &cred_digest,
                &prekey_id,
                pk,
                now,
                now + PREKEY_LIFETIME_MS,
            );
            let sig = initialized
                .device
                .sign(&signed_message(PREKEY_DOMAIN, &decl))
                .unwrap();
            decl.extend_from_slice(&sig);
            encode_announcement(credential, &decl).unwrap()
        };

        let unknown_suite = sign_with(0x9999, &[0u8; 32]);
        assert_eq!(
            verify_announcement(initialized.authority.root_spki(), &unknown_suite, now),
            Err(PrekeyError::UnsupportedSuite)
        );

        let short_xwing = sign_with(SUITE_XWING, &[0u8; 32]);
        assert_eq!(
            verify_announcement(initialized.authority.root_spki(), &short_xwing, now),
            Err(PrekeyError::Malformed)
        );

        let long_x25519 = sign_with(SUITE_X25519, &[0u8; XWING_PUBLIC_KEY_LEN]);
        assert_eq!(
            verify_announcement(initialized.authority.root_spki(), &long_x25519, now),
            Err(PrekeyError::Malformed)
        );

        std::fs::remove_dir_all(dir).unwrap();
    }
}
