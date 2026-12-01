#![allow(dead_code)] // The relay-path adapter is M2 slice 4b.

use super::mesh::identity::{self, DeviceIdentity};
use hpke::{kem::X25519HkdfSha256, Deserializable, Kem as KemTrait, Serializable};

pub(crate) const SUITE_ID: u16 = 0x0001;
pub(crate) const PREKEY_LIFETIME_MS: u64 = 24 * 60 * 60 * 1000;
pub(crate) const QUEUE_TTL_MS: u64 = 7 * PREKEY_LIFETIME_MS;
pub(crate) const CLOCK_SKEW_MS: u64 = identity::SKEW_MS;
const DECLARATION_VERSION: u8 = 1;
const ANNOUNCEMENT_VERSION: u8 = 1;
const SECRET_STATE_VERSION: u8 = 1;
const PREKEY_DOMAIN: &[u8] = b"pi-famulus prekey v1";
const PREKEY_ID_DOMAIN: &[u8] = b"pi-famulus prekey id v1";
const SECRET_MAGIC: &[u8; 4] = b"PPK1";
const ID_LEN: usize = 32;
const SIGNATURE_LEN: usize = 64;

type Kem = X25519HkdfSha256;
pub(crate) type KemPrivateKey = <Kem as KemTrait>::PrivateKey;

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
    pub(crate) suite: u16,
    pub(crate) device_id: [u8; ID_LEN],
    pub(crate) prekey_id: [u8; ID_LEN],
    pub(crate) public_key: [u8; ID_LEN],
    pub(crate) not_before_ms: u64,
    pub(crate) not_after_ms: u64,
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
            .finish()
    }
}

struct PrivatePrekey {
    suite: u16,
    prekey_id: [u8; ID_LEN],
    private_key: [u8; ID_LEN],
    public_key: [u8; ID_LEN],
    not_before_ms: u64,
    not_after_ms: u64,
    retain_until_ms: u64,
    current: bool,
    announcement: Vec<u8>,
}

impl Drop for PrivatePrekey {
    fn drop(&mut self) {
        self.private_key.fill(0);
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
    pub(crate) fn rotate(
        &mut self,
        device: &DeviceIdentity,
        credential: &[u8],
        trusted_root_spki: &[u8],
        now_ms: u64,
    ) -> Result<Vec<u8>, PrekeyError> {
        let effective_now = self.observe(now_ms);
        let verified = identity::verify_anywhere(trusted_root_spki, credential, effective_now)
            .map_err(|_| PrekeyError::InvalidCredential)?;
        if verified.spki != device.spki() {
            return Err(PrekeyError::PrekeyMismatch);
        }
        let not_after_ms = effective_now
            .checked_add(PREKEY_LIFETIME_MS)
            .ok_or(PrekeyError::InvalidValidity)?
            .min(verified.not_after);
        if not_after_ms <= effective_now {
            return Err(PrekeyError::InvalidValidity);
        }

        let (private_key, public_key) = Kem::gen_keypair();
        let private_key: [u8; ID_LEN] = private_key
            .to_bytes()
            .as_slice()
            .try_into()
            .map_err(|_| PrekeyError::Crypto)?;
        let public_key: [u8; ID_LEN] = public_key
            .to_bytes()
            .as_slice()
            .try_into()
            .map_err(|_| PrekeyError::Crypto)?;
        let device_id = device_id(device.spki());
        let prekey_id = calculate_prekey_id(
            DECLARATION_VERSION,
            SUITE_ID,
            &device_id,
            &public_key,
            effective_now,
            not_after_ms,
        );
        let core = encode_declaration_core(
            SUITE_ID,
            &device_id,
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

        self.entries
            .retain(|entry| effective_now < entry.retain_until_ms);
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
            retain_until_ms: not_after_ms
                .saturating_add(QUEUE_TTL_MS)
                .saturating_add(CLOCK_SKEW_MS),
            current: true,
            announcement: announcement.clone(),
        });
        Ok(announcement)
    }

    pub(crate) fn current_announcement(&self) -> Option<&[u8]> {
        self.entries
            .iter()
            .rev()
            .find(|entry| entry.current)
            .map(|entry| entry.announcement.as_slice())
    }

    pub(crate) fn key_for_open(
        &mut self,
        suite: u16,
        prekey_id: &[u8; ID_LEN],
        now_ms: u64,
    ) -> Result<KemPrivateKey, PrekeyError> {
        let effective_now = self.observe(now_ms);
        let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.suite == suite && &entry.prekey_id == prekey_id)
        else {
            return Err(PrekeyError::PrekeyUnavailable);
        };
        if effective_now >= self.entries[index].retain_until_ms {
            self.entries.remove(index);
            return Err(PrekeyError::RetentionExpired);
        }
        KemPrivateKey::from_bytes(&self.entries[index].private_key).map_err(|_| PrekeyError::Crypto)
    }

    pub(crate) fn encode_secret_state(&self) -> Result<Vec<u8>, PrekeyError> {
        let count = u16::try_from(self.entries.len()).map_err(|_| PrekeyError::Malformed)?;
        let mut out = Vec::new();
        out.extend_from_slice(SECRET_MAGIC);
        out.push(SECRET_STATE_VERSION);
        out.extend_from_slice(&self.greatest_observed_ms.to_be_bytes());
        out.extend_from_slice(&count.to_be_bytes());
        for entry in &self.entries {
            out.push(u8::from(entry.current));
            out.extend_from_slice(&entry.suite.to_be_bytes());
            out.extend_from_slice(&entry.prekey_id);
            out.extend_from_slice(&entry.private_key);
            out.extend_from_slice(&entry.public_key);
            out.extend_from_slice(&entry.not_before_ms.to_be_bytes());
            out.extend_from_slice(&entry.not_after_ms.to_be_bytes());
            out.extend_from_slice(&entry.retain_until_ms.to_be_bytes());
            put_u32_bytes(&mut out, &entry.announcement)?;
        }
        Ok(out)
    }

    pub(crate) fn decode_secret_state(bytes: &[u8]) -> Result<Self, PrekeyError> {
        let mut input = bytes;
        if take_exact(&mut input, SECRET_MAGIC.len())? != SECRET_MAGIC {
            return Err(PrekeyError::Malformed);
        }
        if take_u8(&mut input)? != SECRET_STATE_VERSION {
            return Err(PrekeyError::UnsupportedVersion);
        }
        let greatest_observed_ms = take_u64(&mut input)?;
        let count = take_u16(&mut input)? as usize;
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
            if suite != SUITE_ID {
                return Err(PrekeyError::UnsupportedSuite);
            }
            let prekey_id = take_array(&mut input)?;
            let private_key = take_array(&mut input)?;
            let public_key = take_array(&mut input)?;
            let not_before_ms = take_u64(&mut input)?;
            let not_after_ms = take_u64(&mut input)?;
            let retain_until_ms = take_u64(&mut input)?;
            let announcement = take_u32_bytes(&mut input)?.to_vec();
            if not_before_ms >= not_after_ms
                || retain_until_ms
                    != not_after_ms
                        .saturating_add(QUEUE_TTL_MS)
                        .saturating_add(CLOCK_SKEW_MS)
            {
                return Err(PrekeyError::Malformed);
            }
            let (_, declaration) = parse_announcement(&announcement)?;
            if declaration.len() < SIGNATURE_LEN {
                return Err(PrekeyError::Malformed);
            }
            let declaration =
                parse_declaration_core(&declaration[..declaration.len() - SIGNATURE_LEN])?;
            if declaration.suite != suite
                || declaration.prekey_id != prekey_id
                || declaration.public_key != public_key
                || declaration.not_before_ms != not_before_ms
                || declaration.not_after_ms != not_after_ms
            {
                return Err(PrekeyError::PrekeyMismatch);
            }
            let private =
                KemPrivateKey::from_bytes(&private_key).map_err(|_| PrekeyError::Malformed)?;
            let derived_public: [u8; ID_LEN] = Kem::sk_to_pk(&private)
                .to_bytes()
                .as_slice()
                .try_into()
                .map_err(|_| PrekeyError::Malformed)?;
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

    fn observe(&mut self, now_ms: u64) -> u64 {
        self.greatest_observed_ms = self.greatest_observed_ms.max(now_ms);
        self.greatest_observed_ms
    }
}

pub(crate) fn verify_announcement(
    trusted_root_spki: &[u8],
    announcement: &[u8],
    now_ms: u64,
) -> Result<VerifiedPrekey, PrekeyError> {
    let (credential, declaration) = parse_announcement(announcement)?;
    let verified = identity::verify_anywhere(trusted_root_spki, credential, now_ms)
        .map_err(|_| PrekeyError::InvalidCredential)?;
    if declaration.len() < SIGNATURE_LEN {
        return Err(PrekeyError::Malformed);
    }
    let (core, signature) = declaration.split_at(declaration.len() - SIGNATURE_LEN);
    let parsed = parse_declaration_core(core)?;
    if device_id(&verified.spki) != parsed.device_id {
        return Err(PrekeyError::PrekeyMismatch);
    }
    identity::verify_device_signature(
        &verified.spki,
        &signed_message(PREKEY_DOMAIN, core),
        signature,
    )
    .map_err(|_| PrekeyError::InvalidSignature)?;
    if parsed.prekey_id
        != calculate_prekey_id(
            DECLARATION_VERSION,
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
        || parsed.not_after_ms > verified.not_after
    {
        return Err(PrekeyError::InvalidValidity);
    }
    if now_ms < parsed.not_before_ms.saturating_sub(CLOCK_SKEW_MS) {
        return Err(PrekeyError::PrekeyNotYetValid);
    }
    if now_ms >= parsed.not_after_ms.saturating_add(CLOCK_SKEW_MS) {
        return Err(PrekeyError::PrekeyExpired);
    }
    <Kem as KemTrait>::PublicKey::from_bytes(&parsed.public_key)
        .map_err(|_| PrekeyError::Malformed)?;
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

fn calculate_prekey_id(
    version: u8,
    suite: u16,
    device_id: &[u8; ID_LEN],
    public_key: &[u8; ID_LEN],
    not_before_ms: u64,
    not_after_ms: u64,
) -> [u8; ID_LEN] {
    let mut input = Vec::new();
    input.extend_from_slice(PREKEY_ID_DOMAIN);
    input.push(0);
    input.push(version);
    input.extend_from_slice(&suite.to_be_bytes());
    input.extend_from_slice(device_id);
    put_u16_bytes(&mut input, public_key).expect("fixed public key length");
    input.extend_from_slice(&not_before_ms.to_be_bytes());
    input.extend_from_slice(&not_after_ms.to_be_bytes());
    let digest = ring::digest::digest(&ring::digest::SHA256, &input);
    digest.as_ref().try_into().expect("sha256 length")
}

fn encode_declaration_core(
    suite: u16,
    device_id: &[u8; ID_LEN],
    prekey_id: &[u8; ID_LEN],
    public_key: &[u8; ID_LEN],
    not_before_ms: u64,
    not_after_ms: u64,
) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(DECLARATION_VERSION);
    out.extend_from_slice(&suite.to_be_bytes());
    out.extend_from_slice(device_id);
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
    if suite != SUITE_ID {
        return Err(PrekeyError::UnsupportedSuite);
    }
    let device_id = take_array(&mut input)?;
    let prekey_id = take_array(&mut input)?;
    let public_key: [u8; ID_LEN] = take_u16_bytes(&mut input)?
        .try_into()
        .map_err(|_| PrekeyError::Malformed)?;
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
        not_before_ms,
        not_after_ms,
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

    #[test]
    fn signed_prekey_announcement_is_bound_to_mesh_credential() {
        let now = 1_000_000;
        let dir = temp_dir("announcement");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();

        let announcement = ring
            .rotate(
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
            .rotate(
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
        let public_key_offset = 1 + 2 + ID_LEN + ID_LEN + 2;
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
    fn prekey_expiry_and_not_before_use_exact_skew_boundaries() {
        let now = 1_000_000;
        let dir = temp_dir("prekey-time");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();
        let issued_at = now + 2 * CLOCK_SKEW_MS;
        let announcement = ring
            .rotate(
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
            .rotate(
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
            .rotate(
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
            .rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now,
            )
            .unwrap();
        let first =
            verify_announcement(initialized.authority.root_spki(), &first_announcement, now)
                .unwrap();
        ring.rotate(
            &initialized.device,
            initialized.credential.as_bytes(),
            initialized.authority.root_spki(),
            now + PREKEY_LIFETIME_MS,
        )
        .unwrap();
        let retain_until = first.not_after_ms + QUEUE_TTL_MS + CLOCK_SKEW_MS;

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
    fn clock_rollback_does_not_backdate_a_new_declaration() {
        let now = 1_000_000;
        let dir = temp_dir("rollback-rotation");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();
        ring.rotate(
            &initialized.device,
            initialized.credential.as_bytes(),
            initialized.authority.root_spki(),
            now + PREKEY_LIFETIME_MS,
        )
        .unwrap();
        let announcement = ring
            .rotate(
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

    #[test]
    fn secret_ring_round_trip_preserves_current_and_retained_keys() {
        let now = 1_000_000;
        let dir = temp_dir("secret-state");
        let initialized =
            RootAuthority::init(&dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut ring = PrekeyRing::default();
        let first_announcement = ring
            .rotate(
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
            .rotate(
                &initialized.device,
                initialized.credential.as_bytes(),
                initialized.authority.root_spki(),
                now + PREKEY_LIFETIME_MS,
            )
            .unwrap();

        let encoded = ring.encode_secret_state().unwrap();
        let mut restored = PrekeyRing::decode_secret_state(&encoded).unwrap();
        assert_eq!(restored.current_announcement(), Some(current.as_slice()));
        restored
            .key_for_open(SUITE_ID, &first.prekey_id, now + PREKEY_LIFETIME_MS)
            .unwrap();

        std::fs::remove_dir_all(dir).unwrap();
    }
}
