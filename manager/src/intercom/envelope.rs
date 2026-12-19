#![allow(dead_code)] // The relay-path adapter is M2 slice 4b.

use super::{
    frame::MAX_FRAME,
    mesh::identity::{self, DeviceIdentity},
    prekey::{
        device_id, KemPrivateKey, PrekeyError, PrekeyRing, VerifiedPrekey, CLOCK_SKEW_MS,
        QUEUE_TTL_MS, SUITE_X25519, SUITE_XWING,
    },
};
use hpke::{
    aead::ChaCha20Poly1305,
    kdf::HkdfSha256,
    kem::{X25519HkdfSha256, XWing},
    single_shot_open, single_shot_seal, Deserializable, Kem as KemTrait, OpModeR, OpModeS,
    Serializable,
};

const ENVELOPE_VERSION: u8 = 1;
const ENVELOPE_DOMAIN: &[u8] = b"pi-famulus envelope v1";
const ID_LEN: usize = 32;
const SIGNATURE_LEN: usize = 64;
const X25519_ENC_LEN: usize = 32;
const XWING_ENC_LEN: usize = 1120;
const AEAD_TAG_LEN: usize = 16;

type Aead = ChaCha20Poly1305;
type Kdf = HkdfSha256;

fn enc_len(suite: u16) -> Result<usize, EnvelopeError> {
    match suite {
        SUITE_X25519 => Ok(X25519_ENC_LEN),
        SUITE_XWING => Ok(XWING_ENC_LEN),
        _ => Err(EnvelopeError::UnsupportedSuite),
    }
}

fn hpke_seal_for_suite(
    suite: u16,
    public_key: &[u8],
    plaintext: &[u8],
    aad: &[u8],
) -> Result<(Vec<u8>, Vec<u8>), EnvelopeError> {
    match suite {
        SUITE_X25519 => {
            let pk = <X25519HkdfSha256 as KemTrait>::PublicKey::from_bytes(public_key)
                .map_err(|_| EnvelopeError::Malformed)?;
            let (enc, ciphertext) = single_shot_seal::<Aead, Kdf, X25519HkdfSha256>(
                &OpModeS::Base,
                &pk,
                ENVELOPE_DOMAIN,
                plaintext,
                aad,
            )
            .map_err(|_| EnvelopeError::SealFailed)?;
            Ok((enc.to_bytes().to_vec(), ciphertext))
        }
        SUITE_XWING => {
            let pk = <XWing as KemTrait>::PublicKey::from_bytes(public_key)
                .map_err(|_| EnvelopeError::Malformed)?;
            let (enc, ciphertext) = single_shot_seal::<Aead, Kdf, XWing>(
                &OpModeS::Base,
                &pk,
                ENVELOPE_DOMAIN,
                plaintext,
                aad,
            )
            .map_err(|_| EnvelopeError::SealFailed)?;
            Ok((enc.to_bytes().to_vec(), ciphertext))
        }
        _ => Err(EnvelopeError::UnsupportedSuite),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EnvelopeError {
    Malformed,
    UnsupportedVersion,
    UnsupportedSuite,
    InvalidCredential,
    SenderKeyMismatch,
    InvalidSignature,
    WrongRecipient,
    PrekeyNotYetValid,
    PrekeyExpired,
    PrekeyUnavailable,
    RetentionExpired,
    InvalidTimes,
    Expired,
    CreatedInFuture,
    SealFailed,
    OpenFailed,
    TooLarge,
}

impl std::fmt::Display for EnvelopeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Malformed => "envelope is malformed",
            Self::UnsupportedVersion => "envelope version is unsupported",
            Self::UnsupportedSuite => "envelope suite is unsupported",
            Self::InvalidCredential => "sender credential is invalid",
            Self::SenderKeyMismatch => "sender key does not match credential",
            Self::InvalidSignature => "envelope signature is invalid",
            Self::WrongRecipient => "envelope is for another recipient",
            Self::PrekeyNotYetValid => "recipient prekey is not yet valid",
            Self::PrekeyExpired => "recipient prekey has expired",
            Self::PrekeyUnavailable => "recipient prekey is unavailable",
            Self::RetentionExpired => "recipient prekey retention has expired",
            Self::InvalidTimes => "envelope validity interval is invalid",
            Self::Expired => "envelope has expired",
            Self::CreatedInFuture => "envelope creation time is in the future",
            Self::SealFailed => "envelope encryption failed",
            Self::OpenFailed => "envelope decryption failed",
            Self::TooLarge => "envelope exceeds the frame limit",
        })
    }
}

impl std::error::Error for EnvelopeError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifiedDevice {
    spki: Vec<u8>,
    device_id: [u8; ID_LEN],
    credential_not_before_ms: u64,
    credential_not_after_ms: u64,
}

impl VerifiedDevice {
    pub(crate) fn verify(
        trusted_root_spki: &[u8],
        credential: &[u8],
        now_ms: u64,
    ) -> Result<Self, EnvelopeError> {
        let verified =
            identity::verify_anywhere_with_validity(trusted_root_spki, credential, now_ms)
                .map_err(|_| EnvelopeError::InvalidCredential)?;
        Ok(Self {
            device_id: device_id(verified.spki()),
            spki: verified.spki().to_vec(),
            credential_not_before_ms: verified.not_before(),
            credential_not_after_ms: verified.not_after(),
        })
    }

    pub(crate) fn device_id(&self) -> [u8; ID_LEN] {
        self.device_id
    }

    pub(crate) fn not_after_ms(&self) -> u64 {
        self.credential_not_after_ms
    }

    fn validate_at(&self, now_ms: u64) -> Result<(), EnvelopeError> {
        if now_ms < self.credential_not_before_ms.saturating_sub(CLOCK_SKEW_MS) {
            return Err(EnvelopeError::InvalidCredential);
        }
        if now_ms >= self.credential_not_after_ms.saturating_add(CLOCK_SKEW_MS) {
            return Err(EnvelopeError::InvalidCredential);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Routing {
    pub(crate) to: String,
    pub(crate) from: String,
    pub(crate) reply_to: String,
    pub(crate) from_mode: String,
    pub(crate) message_id: String,
    pub(crate) created_at_ms: u64,
    pub(crate) expires_at_ms: u64,
}

impl Routing {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        to: impl Into<String>,
        from: impl Into<String>,
        reply_to: impl Into<String>,
        from_mode: impl Into<String>,
        message_id: impl Into<String>,
        created_at_ms: u64,
        sender_credential_not_after_ms: u64,
    ) -> Result<Self, EnvelopeError> {
        let expires_at_ms = created_at_ms
            .checked_add(QUEUE_TTL_MS)
            .ok_or(EnvelopeError::InvalidTimes)?
            .min(sender_credential_not_after_ms);
        if expires_at_ms < created_at_ms {
            return Err(EnvelopeError::InvalidTimes);
        }
        let routing = Self {
            to: to.into(),
            from: from.into(),
            reply_to: reply_to.into(),
            from_mode: from_mode.into(),
            message_id: message_id.into(),
            created_at_ms,
            expires_at_ms,
        };
        if routing.to.is_empty() || routing.message_id.is_empty() {
            return Err(EnvelopeError::Malformed);
        }
        Ok(routing)
    }

    fn validate_for_seal(&self, sender_not_after_ms: u64) -> Result<(), EnvelopeError> {
        let expected = self
            .created_at_ms
            .checked_add(QUEUE_TTL_MS)
            .ok_or(EnvelopeError::InvalidTimes)?
            .min(sender_not_after_ms);
        if self.expires_at_ms != expected {
            return Err(EnvelopeError::InvalidTimes);
        }
        self.validate_for_open(sender_not_after_ms)
    }

    fn validate_for_open(&self, sender_not_after_ms: u64) -> Result<(), EnvelopeError> {
        let ttl_limit = self
            .created_at_ms
            .checked_add(QUEUE_TTL_MS)
            .ok_or(EnvelopeError::InvalidTimes)?;
        if self.expires_at_ms < self.created_at_ms
            || self.expires_at_ms > ttl_limit
            || self.expires_at_ms > sender_not_after_ms
        {
            return Err(EnvelopeError::InvalidTimes);
        }
        if self.to.is_empty() || self.message_id.is_empty() {
            return Err(EnvelopeError::Malformed);
        }
        Ok(())
    }
}

pub(crate) struct EnvelopeBytes(Vec<u8>);

impl EnvelopeBytes {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for EnvelopeBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EnvelopeBytes(<redacted>)")
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct OpenedEnvelope {
    pub(crate) routing: Routing,
    pub(crate) plaintext: zeroize::Zeroizing<Vec<u8>>,
}

impl std::fmt::Debug for OpenedEnvelope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenedEnvelope")
            .field("routing", &self.routing)
            .field("plaintext", &"<redacted>")
            .finish()
    }
}

pub(crate) fn seal(
    sender_identity: &DeviceIdentity,
    sender: &VerifiedDevice,
    expected_recipient_device_id: [u8; ID_LEN],
    recipient: &VerifiedPrekey,
    now_ms: u64,
    routing: Routing,
    plaintext: &[u8],
) -> Result<EnvelopeBytes, EnvelopeError> {
    if sender.device_id != device_id(sender_identity.spki()) {
        return Err(EnvelopeError::SenderKeyMismatch);
    }
    if recipient.device_id() != expected_recipient_device_id {
        return Err(EnvelopeError::WrongRecipient);
    }
    let expected_enc_len = enc_len(recipient.suite())?;
    recipient.validate_at(now_ms).map_err(map_prekey_error)?;
    sender.validate_at(now_ms)?;
    routing.validate_for_seal(sender.credential_not_after_ms)?;
    if routing.created_at_ms > now_ms {
        return Err(EnvelopeError::CreatedInFuture);
    }
    if now_ms > routing.expires_at_ms.saturating_add(CLOCK_SKEW_MS) {
        return Err(EnvelopeError::Expired);
    }
    let aad = encode_routing(
        recipient.suite(),
        &sender.device_id,
        &recipient.device_id(),
        &recipient.prekey_id(),
        &routing,
    )?;
    let predicted_len = aad
        .len()
        .checked_add(2 + expected_enc_len)
        .and_then(|len| len.checked_add(4))
        .and_then(|len| len.checked_add(plaintext.len()))
        .and_then(|len| len.checked_add(AEAD_TAG_LEN + SIGNATURE_LEN))
        .ok_or(EnvelopeError::TooLarge)?;
    if predicted_len > MAX_FRAME {
        return Err(EnvelopeError::TooLarge);
    }
    let (enc, ciphertext) =
        hpke_seal_for_suite(recipient.suite(), recipient.public_key(), plaintext, &aad)?;
    let mut unsigned = aad;
    put_u16_bytes(&mut unsigned, &enc)?;
    put_u32_bytes(&mut unsigned, &ciphertext)?;
    let signature = sender_identity
        .sign(&signed_message(&unsigned))
        .map_err(|_| EnvelopeError::SealFailed)?;
    unsigned.extend_from_slice(&signature);
    debug_assert_eq!(unsigned.len(), predicted_len);
    Ok(EnvelopeBytes(unsigned))
}

#[cfg(test)]
fn open(
    envelope: &[u8],
    expected_recipient: [u8; ID_LEN],
    sender: &VerifiedDevice,
    prekeys: &mut PrekeyRing,
    now_ms: u64,
) -> Result<OpenedEnvelope, EnvelopeError> {
    open_with_gate(envelope, expected_recipient, sender, prekeys, now_ms, || true)
}

pub(crate) fn open_with_gate(
    envelope: &[u8],
    expected_recipient: [u8; ID_LEN],
    sender: &VerifiedDevice,
    prekeys: &mut PrekeyRing,
    now_ms: u64,
    reserve: impl FnOnce() -> bool,
) -> Result<OpenedEnvelope, EnvelopeError> {
    let parsed = match parse_envelope(envelope).and_then(|parsed| {
        verify_signature(&parsed, expected_recipient, sender)?;
        parsed
            .routing
            .validate_for_open(sender.credential_not_after_ms)?;
        Ok(parsed)
    }) {
        Ok(parsed) => parsed,
        Err(error) => {
            prekeys.observe_and_prune(now_ms);
            return Err(error);
        }
    };
    let (private_key, effective_now) = prekeys
        .key_for_open_at(
            parsed.suite,
            &parsed.prekey_id,
            parsed.routing.created_at_ms,
            now_ms,
        )
        .map_err(map_prekey_error)?;
    sender.validate_at(effective_now)?;
    if parsed.routing.created_at_ms > effective_now.saturating_add(CLOCK_SKEW_MS) {
        return Err(EnvelopeError::CreatedInFuture);
    }
    if effective_now > parsed.routing.expires_at_ms.saturating_add(CLOCK_SKEW_MS) {
        return Err(EnvelopeError::Expired);
    }
    open_ciphertext_with_gate(parsed, private_key, reserve)
}

fn open_ciphertext_with_gate(
    parsed: ParsedEnvelope<'_>,
    private_key: &KemPrivateKey,
    reserve: impl FnOnce() -> bool,
) -> Result<OpenedEnvelope, EnvelopeError> {
    let aad = encode_routing(
        parsed.suite,
        &parsed.sender_device_key_id,
        &parsed.recipient_device_id,
        &parsed.prekey_id,
        &parsed.routing,
    )?;
    let plaintext = match (parsed.suite, private_key) {
        (SUITE_X25519, KemPrivateKey::X25519(sk)) => {
            let enc = <X25519HkdfSha256 as KemTrait>::EncappedKey::from_bytes(parsed.enc)
                .map_err(|_| EnvelopeError::Malformed)?;
            if !reserve() {
                return Err(EnvelopeError::OpenFailed);
            }
            single_shot_open::<Aead, Kdf, X25519HkdfSha256>(
                &OpModeR::Base,
                sk,
                &enc,
                ENVELOPE_DOMAIN,
                parsed.ciphertext,
                &aad,
            )
            .map_err(|_| EnvelopeError::OpenFailed)?
        }
        (SUITE_XWING, KemPrivateKey::XWing(sk)) => {
            let enc = <XWing as KemTrait>::EncappedKey::from_bytes(parsed.enc)
                .map_err(|_| EnvelopeError::Malformed)?;
            if !reserve() {
                return Err(EnvelopeError::OpenFailed);
            }
            single_shot_open::<Aead, Kdf, XWing>(
                &OpModeR::Base,
                sk,
                &enc,
                ENVELOPE_DOMAIN,
                parsed.ciphertext,
                &aad,
            )
            .map_err(|_| EnvelopeError::OpenFailed)?
        }
        _ => return Err(EnvelopeError::UnsupportedSuite),
    };
    Ok(OpenedEnvelope {
        routing: parsed.routing,
        plaintext: zeroize::Zeroizing::new(plaintext),
    })
}

// Only authenticated routing is exposed to the durable pre-open gate.
pub(crate) fn authenticate(
    bytes: &[u8],
    recipient: [u8; ID_LEN],
    sender: &VerifiedDevice,
) -> Result<Routing, EnvelopeError> {
    let parsed = parse_envelope(bytes)?;
    verify_signature(&parsed, recipient, sender)?;
    Ok(parsed.routing)
}

fn verify_signature(
    parsed: &ParsedEnvelope<'_>,
    expected_recipient: [u8; ID_LEN],
    sender: &VerifiedDevice,
) -> Result<(), EnvelopeError> {
    if parsed.recipient_device_id != expected_recipient {
        return Err(EnvelopeError::WrongRecipient);
    }
    if parsed.sender_device_key_id != sender.device_id {
        return Err(EnvelopeError::SenderKeyMismatch);
    }
    identity::verify_device_signature(&sender.spki, &signed_message(parsed.unsigned), parsed.signature)
        .map_err(|_| EnvelopeError::InvalidSignature)
}

fn map_prekey_error(error: PrekeyError) -> EnvelopeError {
    match error {
        PrekeyError::RetentionExpired => EnvelopeError::RetentionExpired,
        PrekeyError::UnsupportedSuite => EnvelopeError::UnsupportedSuite,
        PrekeyError::PrekeyNotYetValid => EnvelopeError::PrekeyNotYetValid,
        PrekeyError::PrekeyExpired => EnvelopeError::PrekeyExpired,
        PrekeyError::InvalidCredential => EnvelopeError::InvalidCredential,
        _ => EnvelopeError::PrekeyUnavailable,
    }
}

struct ParsedEnvelope<'a> {
    suite: u16,
    sender_device_key_id: [u8; ID_LEN],
    recipient_device_id: [u8; ID_LEN],
    prekey_id: [u8; ID_LEN],
    routing: Routing,
    enc: &'a [u8],
    ciphertext: &'a [u8],
    signature: &'a [u8],
    unsigned: &'a [u8],
}

fn parse_envelope(bytes: &[u8]) -> Result<ParsedEnvelope<'_>, EnvelopeError> {
    if bytes.len() > MAX_FRAME || bytes.len() < SIGNATURE_LEN {
        return Err(if bytes.len() > MAX_FRAME {
            EnvelopeError::TooLarge
        } else {
            EnvelopeError::Malformed
        });
    }
    let unsigned_len = bytes.len() - SIGNATURE_LEN;
    let (unsigned, signature) = bytes.split_at(unsigned_len);
    let mut input = unsigned;
    if take_u8(&mut input)? != ENVELOPE_VERSION {
        return Err(EnvelopeError::UnsupportedVersion);
    }
    let suite = take_u16(&mut input)?;
    let expected_enc_len = enc_len(suite)?;
    let sender_device_key_id = take_array(&mut input)?;
    let recipient_device_id = take_array(&mut input)?;
    let prekey_id = take_array(&mut input)?;
    let routing = Routing {
        to: take_string(&mut input)?,
        from: take_string(&mut input)?,
        reply_to: take_string(&mut input)?,
        from_mode: take_string(&mut input)?,
        message_id: take_string(&mut input)?,
        created_at_ms: take_u64(&mut input)?,
        expires_at_ms: take_u64(&mut input)?,
    };
    if routing.to.is_empty() || routing.message_id.is_empty() {
        return Err(EnvelopeError::Malformed);
    }
    let enc = take_u16_bytes(&mut input)?;
    if enc.len() != expected_enc_len {
        return Err(EnvelopeError::Malformed);
    }
    let ciphertext = take_u32_bytes(&mut input)?;
    if !input.is_empty() {
        return Err(EnvelopeError::Malformed);
    }
    Ok(ParsedEnvelope {
        suite,
        sender_device_key_id,
        recipient_device_id,
        prekey_id,
        routing,
        enc,
        ciphertext,
        signature,
        unsigned,
    })
}

fn encode_routing(
    suite: u16,
    sender_device_key_id: &[u8; ID_LEN],
    recipient_device_id: &[u8; ID_LEN],
    prekey_id: &[u8; ID_LEN],
    routing: &Routing,
) -> Result<Vec<u8>, EnvelopeError> {
    let mut out = Vec::new();
    out.push(ENVELOPE_VERSION);
    out.extend_from_slice(&suite.to_be_bytes());
    out.extend_from_slice(sender_device_key_id);
    out.extend_from_slice(recipient_device_id);
    out.extend_from_slice(prekey_id);
    put_string(&mut out, &routing.to)?;
    put_string(&mut out, &routing.from)?;
    put_string(&mut out, &routing.reply_to)?;
    put_string(&mut out, &routing.from_mode)?;
    put_string(&mut out, &routing.message_id)?;
    out.extend_from_slice(&routing.created_at_ms.to_be_bytes());
    out.extend_from_slice(&routing.expires_at_ms.to_be_bytes());
    Ok(out)
}

fn signed_message(unsigned: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(ENVELOPE_DOMAIN.len() + 1 + unsigned.len());
    message.extend_from_slice(ENVELOPE_DOMAIN);
    message.push(0);
    message.extend_from_slice(unsigned);
    message
}

fn put_string(out: &mut Vec<u8>, value: &str) -> Result<(), EnvelopeError> {
    put_u32_bytes(out, value.as_bytes())
}

fn put_u16_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), EnvelopeError> {
    let len = u16::try_from(bytes.len()).map_err(|_| EnvelopeError::TooLarge)?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn put_u32_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), EnvelopeError> {
    let len = u32::try_from(bytes.len()).map_err(|_| EnvelopeError::TooLarge)?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn take_u8(input: &mut &[u8]) -> Result<u8, EnvelopeError> {
    Ok(take_exact(input, 1)?[0])
}

fn take_u16(input: &mut &[u8]) -> Result<u16, EnvelopeError> {
    Ok(u16::from_be_bytes(
        take_exact(input, 2)?
            .try_into()
            .map_err(|_| EnvelopeError::Malformed)?,
    ))
}

fn take_u64(input: &mut &[u8]) -> Result<u64, EnvelopeError> {
    Ok(u64::from_be_bytes(
        take_exact(input, 8)?
            .try_into()
            .map_err(|_| EnvelopeError::Malformed)?,
    ))
}

fn take_array(input: &mut &[u8]) -> Result<[u8; ID_LEN], EnvelopeError> {
    take_exact(input, ID_LEN)?
        .try_into()
        .map_err(|_| EnvelopeError::Malformed)
}

fn take_string(input: &mut &[u8]) -> Result<String, EnvelopeError> {
    std::str::from_utf8(take_u32_bytes(input)?)
        .map(str::to_owned)
        .map_err(|_| EnvelopeError::Malformed)
}

fn take_u16_bytes<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], EnvelopeError> {
    let len = take_u16(input)? as usize;
    take_exact(input, len)
}

fn take_u32_bytes<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], EnvelopeError> {
    let len = u32::from_be_bytes(
        take_exact(input, 4)?
            .try_into()
            .map_err(|_| EnvelopeError::Malformed)?,
    ) as usize;
    take_exact(input, len)
}

fn take_exact<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8], EnvelopeError> {
    if input.len() < len {
        return Err(EnvelopeError::Malformed);
    }
    let (head, tail) = input.split_at(len);
    *input = tail;
    Ok(head)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intercom::{
        mesh::identity::{join_local, InitializedMesh, JoinedMesh, RootAuthority},
        prekey::{verify_announcement, PrekeyRing, PREKEY_LIFETIME_MS},
    };

    fn temp_dir(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "pi-famulus-envelope-{label}-{}",
            uuid::Uuid::new_v4()
        ))
    }

    struct Fixture {
        now: u64,
        recipient_dir: std::path::PathBuf,
        sender_dir: std::path::PathBuf,
        recipient: InitializedMesh,
        sender: JoinedMesh,
        sender_device: VerifiedDevice,
        ring: PrekeyRing,
        prekey: VerifiedPrekey,
    }

    impl Fixture {
        fn new(sender_validity_ms: u64) -> Self {
            let now = 1_000_000;
            let recipient_dir = temp_dir("recipient");
            let sender_dir = temp_dir("sender");
            let mut recipient =
                RootAuthority::init(&recipient_dir, "recipient", now, 14 * PREKEY_LIFETIME_MS)
                    .unwrap();
            let invite = recipient
                .authority
                .create_invite(now, sender_validity_ms, Vec::new())
                .unwrap();
            let sender = join_local(&sender_dir, invite.expose_secret(), "sender", now).unwrap();
            let sender_device = VerifiedDevice::verify(
                recipient.authority.root_spki(),
                sender.credential.as_bytes(),
                now,
            )
            .unwrap();
            let mut ring = PrekeyRing::default();
            let announcement = ring
                .current_or_rotate(
                    &recipient.device,
                    recipient.credential.as_bytes(),
                    recipient.authority.root_spki(),
                    now,
                )
                .unwrap();
            let prekey =
                verify_announcement(recipient.authority.root_spki(), &announcement, now).unwrap();
            Self {
                now,
                recipient_dir,
                sender_dir,
                recipient,
                sender,
                sender_device,
                ring,
                prekey,
            }
        }

        fn routing_at(&self, created_at_ms: u64) -> Routing {
            Routing::new(
                "pi/target",
                "pi/sender",
                "pi/reply",
                "delegate",
                "message-1",
                created_at_ms,
                self.sender_device.not_after_ms(),
            )
            .unwrap()
        }

        fn seal(&self, routing: Routing) -> EnvelopeBytes {
            self.seal_at(routing, self.now)
        }

        fn seal_at(&self, routing: Routing, now_ms: u64) -> EnvelopeBytes {
            seal(
                &self.sender.device,
                &self.sender_device,
                self.prekey.device_id(),
                &self.prekey,
                now_ms,
                routing,
                b"secret payload",
            )
            .unwrap()
        }

        fn seal_without_prekey_time_check(&self, routing: Routing) -> EnvelopeBytes {
            let aad = encode_routing(
                self.prekey.suite(),
                &self.sender_device.device_id(),
                &self.prekey.device_id(),
                &self.prekey.prekey_id(),
                &routing,
            )
            .unwrap();
            let (enc, ciphertext) = hpke_seal_for_suite(
                self.prekey.suite(),
                self.prekey.public_key(),
                b"secret payload",
                &aad,
            )
            .unwrap();
            let mut unsigned = aad;
            put_u16_bytes(&mut unsigned, &enc).unwrap();
            put_u32_bytes(&mut unsigned, &ciphertext).unwrap();
            let signature = self.sender.device.sign(&signed_message(&unsigned)).unwrap();
            unsigned.extend_from_slice(&signature);
            EnvelopeBytes(unsigned)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.recipient_dir);
            let _ = std::fs::remove_dir_all(&self.sender_dir);
        }
    }

    struct Offsets {
        strings: [usize; 5],
        created_at: usize,
        expires_at: usize,
        enc: usize,
        ciphertext: usize,
        signature: usize,
    }

    fn offsets(bytes: &[u8]) -> Offsets {
        let mut cursor = 1 + 2 + 3 * ID_LEN;
        let mut strings = [0usize; 5];
        for offset in &mut strings {
            let len = u32::from_be_bytes(bytes[cursor..cursor + 4].try_into().unwrap()) as usize;
            cursor += 4;
            *offset = cursor;
            assert!(len > 0);
            cursor += len;
        }
        let created_at = cursor;
        cursor += 8;
        let expires_at = cursor;
        cursor += 8;
        let enc_len = u16::from_be_bytes(bytes[cursor..cursor + 2].try_into().unwrap()) as usize;
        cursor += 2;
        let enc = cursor;
        cursor += enc_len;
        let ciphertext_len =
            u32::from_be_bytes(bytes[cursor..cursor + 4].try_into().unwrap()) as usize;
        cursor += 4;
        let ciphertext = cursor;
        cursor += ciphertext_len;
        assert_eq!(cursor + SIGNATURE_LEN, bytes.len());
        Offsets {
            strings,
            created_at,
            expires_at,
            enc,
            ciphertext,
            signature: cursor,
        }
    }

    #[test]
    fn envelope_v1_round_trips_with_exact_routing_and_payload() {
        let mut fixture = Fixture::new(7 * PREKEY_LIFETIME_MS);
        let routing = fixture.routing_at(fixture.now);
        let envelope = fixture.seal(routing.clone());
        let opened = open(
            envelope.as_bytes(),
            fixture.prekey.device_id(),
            &fixture.sender_device,
            &mut fixture.ring,
            fixture.now,
        )
        .unwrap();

        assert_eq!(opened.routing, routing);
        assert_eq!(opened.plaintext.as_slice(), b"secret payload");
        assert_eq!(opened.routing.created_at_ms, fixture.now);
        assert_eq!(
            opened.routing.expires_at_ms,
            fixture.sender_device.not_after_ms()
        );
    }

    #[test]
    fn envelope_rejects_each_tampered_routing_field_and_signed_time() {
        let mut fixture = Fixture::new(7 * PREKEY_LIFETIME_MS);
        let envelope = fixture.seal(fixture.routing_at(fixture.now));
        let positions = offsets(envelope.as_bytes());
        for offset in positions
            .strings
            .into_iter()
            .chain([positions.created_at, positions.expires_at])
        {
            let mut mutated = envelope.as_bytes().to_vec();
            mutated[offset] ^= 1;
            assert_eq!(
                open(
                    &mutated,
                    fixture.prekey.device_id(),
                    &fixture.sender_device,
                    &mut fixture.ring,
                    fixture.now,
                ),
                Err(EnvelopeError::InvalidSignature),
                "mutation at byte {offset} was accepted"
            );
        }
    }

    #[test]
    fn hpke_aad_rejects_each_modified_routing_field_without_signature_check() {
        let mut fixture = Fixture::new(7 * PREKEY_LIFETIME_MS);
        let envelope = fixture.seal(fixture.routing_at(fixture.now));
        for case in 0..7 {
            let mut parsed = parse_envelope(envelope.as_bytes()).unwrap();
            match case {
                0 => parsed.routing.to.push('x'),
                1 => parsed.routing.from.push('x'),
                2 => parsed.routing.reply_to.push('x'),
                3 => parsed.routing.from_mode.push('x'),
                4 => parsed.routing.message_id.push('x'),
                5 => parsed.routing.created_at_ms += 1,
                6 => parsed.routing.expires_at_ms += 1,
                _ => unreachable!(),
            }
            let private_key = fixture
                .ring
                .key_for_open(parsed.suite, &parsed.prekey_id, fixture.now)
                .unwrap();
            assert_eq!(
                open_ciphertext_with_gate(parsed, private_key, || true),
                Err(EnvelopeError::OpenFailed),
                "routing case {case} was not bound as HPKE AAD"
            );
        }
    }

    #[test]
    fn signature_transcript_independently_covers_version_suite_and_all_ids() {
        let fixture = Fixture::new(7 * PREKEY_LIFETIME_MS);
        let envelope = fixture.seal(fixture.routing_at(fixture.now));
        let positions = offsets(envelope.as_bytes());
        let signature = &envelope.as_bytes()[positions.signature..];
        let canonical_wire = &envelope.as_bytes()[..positions.signature];
        let mut literal_transcript = b"pi-famulus envelope v1".to_vec();
        literal_transcript.push(0);
        literal_transcript.extend_from_slice(canonical_wire);
        identity::verify_device_signature(
            &fixture.sender_device.spki,
            &literal_transcript,
            signature,
        )
        .unwrap();

        let covered_offsets = [0, 1, 3, 3 + ID_LEN, 3 + 2 * ID_LEN];
        for offset in covered_offsets {
            let mut mutated_wire = canonical_wire.to_vec();
            mutated_wire[offset] ^= 1;
            let mut mutated_transcript = b"pi-famulus envelope v1".to_vec();
            mutated_transcript.push(0);
            mutated_transcript.extend_from_slice(&mutated_wire);
            assert!(identity::verify_device_signature(
                &fixture.sender_device.spki,
                &mutated_transcript,
                signature,
            )
            .is_err());
        }
    }

    #[test]
    fn malformed_lengths_utf8_and_trailing_bytes_are_rejected() {
        let mut fixture = Fixture::new(7 * PREKEY_LIFETIME_MS);
        let envelope = fixture.seal(fixture.routing_at(fixture.now));
        let positions = offsets(envelope.as_bytes());

        let mut malformed_length = envelope.as_bytes().to_vec();
        malformed_length[positions.strings[0] - 4..positions.strings[0]]
            .copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(
            open(
                &malformed_length,
                fixture.prekey.device_id(),
                &fixture.sender_device,
                &mut fixture.ring,
                fixture.now,
            ),
            Err(EnvelopeError::Malformed)
        );

        let mut invalid_utf8 = envelope.as_bytes().to_vec();
        invalid_utf8[positions.strings[0]] = 0xff;
        assert_eq!(
            open(
                &invalid_utf8,
                fixture.prekey.device_id(),
                &fixture.sender_device,
                &mut fixture.ring,
                fixture.now,
            ),
            Err(EnvelopeError::Malformed)
        );

        let mut trailing = envelope.as_bytes().to_vec();
        trailing.push(0);
        assert_eq!(
            open(
                &trailing,
                fixture.prekey.device_id(),
                &fixture.sender_device,
                &mut fixture.ring,
                fixture.now,
            ),
            Err(EnvelopeError::Malformed)
        );
    }

    #[test]
    fn envelope_rejects_mutated_prekey_enc_ciphertext_and_signature() {
        let mut fixture = Fixture::new(7 * PREKEY_LIFETIME_MS);
        let envelope = fixture.seal(fixture.routing_at(fixture.now));
        let positions = offsets(envelope.as_bytes());
        for offset in [
            1 + 2 + 2 * ID_LEN,
            positions.enc,
            positions.ciphertext,
            positions.signature,
        ] {
            let mut mutated = envelope.as_bytes().to_vec();
            mutated[offset] ^= 1;
            assert_eq!(
                open(
                    &mutated,
                    fixture.prekey.device_id(),
                    &fixture.sender_device,
                    &mut fixture.ring,
                    fixture.now,
                ),
                Err(EnvelopeError::InvalidSignature),
                "mutation at byte {offset} was accepted"
            );
        }
    }

    #[test]
    fn envelope_rejects_mutated_version_suite_sender_and_recipient_ids() {
        let mut fixture = Fixture::new(7 * PREKEY_LIFETIME_MS);
        let envelope = fixture.seal(fixture.routing_at(fixture.now));
        let cases = [
            (0usize, EnvelopeError::UnsupportedVersion),
            (1usize, EnvelopeError::UnsupportedSuite),
            (3usize, EnvelopeError::SenderKeyMismatch),
            (3 + ID_LEN, EnvelopeError::WrongRecipient),
        ];
        for (offset, expected) in cases {
            let mut mutated = envelope.as_bytes().to_vec();
            mutated[offset] ^= 1;
            assert_eq!(
                open(
                    &mutated,
                    fixture.prekey.device_id(),
                    &fixture.sender_device,
                    &mut fixture.ring,
                    fixture.now,
                ),
                Err(expected)
            );
        }
    }

    #[test]
    fn seal_and_open_reject_before_sender_credential_lower_skew_boundary() {
        let now = 1_000_000;
        let sender_not_before = now + 2 * CLOCK_SKEW_MS;
        let rejected_now = sender_not_before - CLOCK_SKEW_MS - 1;
        let recipient_dir = temp_dir("sender-lower-recipient");
        let sender_dir = temp_dir("sender-lower-sender");
        let mut recipient =
            RootAuthority::init(&recipient_dir, "recipient", now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let invite = recipient
            .authority
            .create_invite(now, 14 * PREKEY_LIFETIME_MS, Vec::new())
            .unwrap();
        let sender = join_local(
            &sender_dir,
            invite.expose_secret(),
            "sender",
            sender_not_before,
        )
        .unwrap();
        let sender_device = VerifiedDevice::verify(
            recipient.authority.root_spki(),
            sender.credential.as_bytes(),
            sender_not_before,
        )
        .unwrap();
        let mut ring = PrekeyRing::default();
        let announcement = ring
            .current_or_rotate(
                &recipient.device,
                recipient.credential.as_bytes(),
                recipient.authority.root_spki(),
                now,
            )
            .unwrap();
        let prekey = verify_announcement(
            recipient.authority.root_spki(),
            &announcement,
            sender_not_before,
        )
        .unwrap();
        let routing = Routing::new(
            "pi/target",
            "pi/sender",
            "pi/reply",
            "delegate",
            "message-lower-bound",
            sender_not_before,
            sender_device.not_after_ms(),
        )
        .unwrap();

        assert!(matches!(
            seal(
                &sender.device,
                &sender_device,
                prekey.device_id(),
                &prekey,
                rejected_now,
                routing.clone(),
                b"secret payload",
            ),
            Err(EnvelopeError::InvalidCredential)
        ));
        let envelope = seal(
            &sender.device,
            &sender_device,
            prekey.device_id(),
            &prekey,
            sender_not_before,
            routing,
            b"secret payload",
        )
        .unwrap();
        assert_eq!(
            open(
                envelope.as_bytes(),
                prekey.device_id(),
                &sender_device,
                &mut ring,
                rejected_now,
            ),
            Err(EnvelopeError::InvalidCredential)
        );

        std::fs::remove_dir_all(recipient_dir).unwrap();
        std::fs::remove_dir_all(sender_dir).unwrap();
    }

    #[test]
    fn open_rechecks_sender_credential_at_monotonic_effective_time() {
        let mut fixture = Fixture::new(2 * PREKEY_LIFETIME_MS);
        let routing = fixture.routing_at(fixture.now);
        let envelope = fixture.seal(routing.clone());

        assert_eq!(
            open(
                envelope.as_bytes(),
                fixture.prekey.device_id(),
                &fixture.sender_device,
                &mut fixture.ring,
                fixture.sender_device.not_after_ms() + CLOCK_SKEW_MS,
            ),
            Err(EnvelopeError::InvalidCredential)
        );
    }

    #[test]
    fn sender_credential_renewal_accepts_an_earlier_shorter_signed_expiry() {
        let mut fixture = Fixture::new(2 * PREKEY_LIFETIME_MS);
        let routing = fixture.routing_at(fixture.now);
        let envelope = fixture.seal(routing.clone());
        let renewed = fixture
            .recipient
            .authority
            .admit_first(
                fixture.sender.credential.as_bytes(),
                fixture.sender.device.spki(),
                fixture.now,
                14 * PREKEY_LIFETIME_MS,
            )
            .unwrap();
        let renewed_sender = VerifiedDevice::verify(
            fixture.recipient.authority.root_spki(),
            renewed.as_bytes(),
            fixture.now,
        )
        .unwrap();

        assert!(renewed_sender.not_after_ms() > routing.expires_at_ms);
        let opened = open(
            envelope.as_bytes(),
            fixture.prekey.device_id(),
            &renewed_sender,
            &mut fixture.ring,
            fixture.now,
        )
        .unwrap();
        assert_eq!(opened.routing.expires_at_ms, routing.expires_at_ms);
    }

    #[test]
    fn seal_rejects_a_stale_verified_prekey() {
        let fixture = Fixture::new(14 * PREKEY_LIFETIME_MS);
        let stale_at = fixture.prekey.not_after_ms() + CLOCK_SKEW_MS;
        let routing = fixture.routing_at(stale_at);

        assert!(matches!(
            seal(
                &fixture.sender.device,
                &fixture.sender_device,
                fixture.prekey.device_id(),
                &fixture.prekey,
                stale_at,
                routing,
                b"secret payload",
            ),
            Err(EnvelopeError::PrekeyExpired)
        ));
    }

    #[test]
    fn open_rejects_envelope_created_after_prekey_validity() {
        let mut fixture = Fixture::new(14 * PREKEY_LIFETIME_MS);
        let created_at = fixture.prekey.not_after_ms() + CLOCK_SKEW_MS;
        let envelope = fixture.seal_without_prekey_time_check(fixture.routing_at(created_at));

        assert_eq!(
            open(
                envelope.as_bytes(),
                fixture.prekey.device_id(),
                &fixture.sender_device,
                &mut fixture.ring,
                created_at,
            ),
            Err(EnvelopeError::PrekeyExpired)
        );
    }

    #[test]
    fn seal_accepts_exact_maximum_wire_size_and_rejects_one_byte_more() {
        let fixture = Fixture::new(14 * PREKEY_LIFETIME_MS);
        let routing = fixture.routing_at(fixture.now);
        let empty = seal(
            &fixture.sender.device,
            &fixture.sender_device,
            fixture.prekey.device_id(),
            &fixture.prekey,
            fixture.now,
            routing.clone(),
            b"",
        )
        .unwrap();
        let maximum_plaintext_len = MAX_FRAME - empty.as_bytes().len();
        let maximum = vec![0x42; maximum_plaintext_len];
        let exact = seal(
            &fixture.sender.device,
            &fixture.sender_device,
            fixture.prekey.device_id(),
            &fixture.prekey,
            fixture.now,
            routing.clone(),
            &maximum,
        )
        .unwrap();
        assert_eq!(exact.as_bytes().len(), MAX_FRAME);

        let oversized = vec![0x42; maximum_plaintext_len + 1];
        assert!(matches!(
            seal(
                &fixture.sender.device,
                &fixture.sender_device,
                fixture.prekey.device_id(),
                &fixture.prekey,
                fixture.now,
                routing,
                &oversized,
            ),
            Err(EnvelopeError::TooLarge)
        ));
    }

    #[test]
    fn envelope_replay_to_different_recipient_is_wrong_recipient() {
        let mut fixture = Fixture::new(7 * PREKEY_LIFETIME_MS);
        let envelope = fixture.seal(fixture.routing_at(fixture.now));
        let mut other_recipient = fixture.prekey.device_id();
        other_recipient[0] ^= 1;
        assert_eq!(
            open(
                envelope.as_bytes(),
                other_recipient,
                &fixture.sender_device,
                &mut fixture.ring,
                fixture.now,
            ),
            Err(EnvelopeError::WrongRecipient)
        );
    }

    #[test]
    fn seal_rejects_sender_chosen_future_creation_times() {
        let fixture = Fixture::new(14 * PREKEY_LIFETIME_MS);

        fixture.seal_at(fixture.routing_at(fixture.now), fixture.now);
        for delta in [1, CLOCK_SKEW_MS] {
            assert!(matches!(
                seal(
                    &fixture.sender.device,
                    &fixture.sender_device,
                    fixture.prekey.device_id(),
                    &fixture.prekey,
                    fixture.now,
                    fixture.routing_at(fixture.now + delta),
                    b"secret payload",
                ),
                Err(EnvelopeError::CreatedInFuture)
            ));
        }
    }

    #[test]
    fn envelope_signed_times_cap_replay_and_reject_future_creation() {
        let mut fixture = Fixture::new(14 * PREKEY_LIFETIME_MS);
        let routing = fixture.routing_at(fixture.now);
        assert_eq!(routing.expires_at_ms, fixture.now + QUEUE_TTL_MS);
        let envelope = fixture.seal(routing.clone());

        open(
            envelope.as_bytes(),
            fixture.prekey.device_id(),
            &fixture.sender_device,
            &mut fixture.ring,
            routing.expires_at_ms + CLOCK_SKEW_MS,
        )
        .unwrap();
        assert_eq!(
            open(
                envelope.as_bytes(),
                fixture.prekey.device_id(),
                &fixture.sender_device,
                &mut fixture.ring,
                routing.expires_at_ms + CLOCK_SKEW_MS + 1,
            ),
            Err(EnvelopeError::Expired)
        );

        let mut future_fixture = Fixture::new(14 * PREKEY_LIFETIME_MS);
        let future_created_at = future_fixture.now + CLOCK_SKEW_MS + 1;
        let future = future_fixture.routing_at(future_created_at);
        let future_envelope = future_fixture.seal_at(future, future_created_at);
        assert_eq!(
            open(
                future_envelope.as_bytes(),
                future_fixture.prekey.device_id(),
                &future_fixture.sender_device,
                &mut future_fixture.ring,
                future_fixture.now,
            ),
            Err(EnvelopeError::CreatedInFuture)
        );
    }

    #[test]
    fn open_accepts_a_legitimate_sender_clock_at_the_positive_skew_edge() {
        let mut fixture = Fixture::new(14 * PREKEY_LIFETIME_MS);
        let created_at = fixture.now + CLOCK_SKEW_MS;
        let envelope = fixture.seal_at(fixture.routing_at(created_at), created_at);

        open(
            envelope.as_bytes(),
            fixture.prekey.device_id(),
            &fixture.sender_device,
            &mut fixture.ring,
            fixture.now,
        )
        .unwrap();
    }

    #[test]
    fn ttl_limits_expiry_before_a_long_sender_credential() {
        let fixture = Fixture::new(14 * PREKEY_LIFETIME_MS);
        let routing = fixture.routing_at(fixture.now);

        assert_eq!(routing.expires_at_ms, fixture.now + QUEUE_TTL_MS);
        assert!(routing.expires_at_ms < fixture.sender_device.not_after_ms());
    }

    #[test]
    fn monotonic_ring_time_refuses_expired_replay_after_raw_clock_rollback() {
        let mut fixture = Fixture::new(14 * PREKEY_LIFETIME_MS);
        let routing = fixture.routing_at(fixture.now);
        let envelope = fixture.seal(routing.clone());
        let after_expiry = routing.expires_at_ms + CLOCK_SKEW_MS + 1;
        fixture
            .ring
            .key_for_open(
                fixture.prekey.suite(),
                &fixture.prekey.prekey_id(),
                after_expiry,
            )
            .unwrap();

        assert_eq!(
            open(
                envelope.as_bytes(),
                fixture.prekey.device_id(),
                &fixture.sender_device,
                &mut fixture.ring,
                fixture.now,
            ),
            Err(EnvelopeError::Expired)
        );
    }

    #[test]
    fn worst_case_accepted_open_is_strictly_inside_prekey_retention() {
        let mut fixture = Fixture::new(14 * PREKEY_LIFETIME_MS);
        let last_seal_time = fixture.prekey.not_after_ms() + CLOCK_SKEW_MS - 1;
        let routing = fixture.routing_at(last_seal_time);
        let envelope = fixture.seal_at(routing.clone(), last_seal_time);
        let last_open_time = routing.expires_at_ms + CLOCK_SKEW_MS;
        let retain_until = fixture.prekey.not_after_ms() + QUEUE_TTL_MS + 2 * CLOCK_SKEW_MS;

        assert_eq!(last_open_time + 1, retain_until);
        assert!(last_open_time < retain_until);
        open(
            envelope.as_bytes(),
            fixture.prekey.device_id(),
            &fixture.sender_device,
            &mut fixture.ring,
            last_open_time,
        )
        .unwrap();
    }

    #[test]
    fn envelope_reports_selected_prekey_retention_expiry() {
        let mut fixture = Fixture::new(14 * PREKEY_LIFETIME_MS);
        let last_seal_time = fixture.prekey.not_after_ms() + CLOCK_SKEW_MS - 1;
        let envelope = fixture.seal_at(fixture.routing_at(last_seal_time), last_seal_time);
        let retain_until = fixture.prekey.not_after_ms() + QUEUE_TTL_MS + 2 * CLOCK_SKEW_MS;

        assert_eq!(
            open(
                envelope.as_bytes(),
                fixture.prekey.device_id(),
                &fixture.sender_device,
                &mut fixture.ring,
                retain_until,
            ),
            Err(EnvelopeError::RetentionExpired)
        );
    }

    #[test]
    fn every_open_attempt_prunes_all_keys_past_retention() {
        for case in ["parse", "signature", "routing"] {
            let mut fixture = Fixture::new(14 * PREKEY_LIFETIME_MS);
            fixture
                .ring
                .current_or_rotate(
                    &fixture.recipient.device,
                    fixture.recipient.credential.as_bytes(),
                    fixture.recipient.authority.root_spki(),
                    fixture.now + PREKEY_LIFETIME_MS,
                )
                .unwrap();
            let retain_until = fixture.prekey.not_after_ms() + QUEUE_TTL_MS + 2 * CLOCK_SKEW_MS;
            let (envelope, expected) = match case {
                "parse" => (b"malformed".to_vec(), EnvelopeError::Malformed),
                "signature" => {
                    let mut envelope = fixture
                        .seal(fixture.routing_at(fixture.now))
                        .as_bytes()
                        .to_vec();
                    let signature = offsets(&envelope).signature;
                    envelope[signature] ^= 1;
                    (envelope, EnvelopeError::InvalidSignature)
                }
                "routing" => {
                    let mut routing = fixture.routing_at(fixture.now);
                    routing.expires_at_ms = routing.created_at_ms - 1;
                    (
                        fixture
                            .seal_without_prekey_time_check(routing)
                            .as_bytes()
                            .to_vec(),
                        EnvelopeError::InvalidTimes,
                    )
                }
                _ => unreachable!(),
            };

            assert_eq!(
                open(
                    &envelope,
                    fixture.prekey.device_id(),
                    &fixture.sender_device,
                    &mut fixture.ring,
                    retain_until,
                ),
                Err(expected),
                "wrong {case} failure",
            );
            assert!(
                matches!(
                    fixture.ring.key_for_open(
                        fixture.prekey.suite(),
                        &fixture.prekey.prekey_id(),
                        fixture.now,
                    ),
                    Err(PrekeyError::PrekeyUnavailable)
                ),
                "{case} failure did not prune retained keys",
            );
        }
    }

    #[test]
    fn rotation_decrypts_an_old_envelope_inside_retention_window() {
        let mut fixture = Fixture::new(7 * PREKEY_LIFETIME_MS);
        let envelope = fixture.seal(fixture.routing_at(fixture.now));
        fixture
            .ring
            .current_or_rotate(
                &fixture.recipient.device,
                fixture.recipient.credential.as_bytes(),
                fixture.recipient.authority.root_spki(),
                fixture.now + PREKEY_LIFETIME_MS,
            )
            .unwrap();

        let opened = open(
            envelope.as_bytes(),
            fixture.prekey.device_id(),
            &fixture.sender_device,
            &mut fixture.ring,
            fixture.now + PREKEY_LIFETIME_MS,
        )
        .unwrap();
        assert_eq!(opened.plaintext.as_slice(), b"secret payload");
    }

    fn hex(text: &str) -> Vec<u8> {
        text.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let digit = |byte| match byte {
                    b'0'..=b'9' => byte - b'0',
                    b'a'..=b'f' => byte - b'a' + 10,
                    _ => panic!("invalid hex fixture"),
                };
                (digit(pair[0]) << 4) | digit(pair[1])
            })
            .collect()
    }

    struct FixedRng {
        bytes: Vec<u8>,
        offset: usize,
    }

    impl hpke::rand_core::TryRng for FixedRng {
        type Error = std::convert::Infallible;

        fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
            let mut bytes = [0; 4];
            self.try_fill_bytes(&mut bytes)?;
            Ok(u32::from_le_bytes(bytes))
        }

        fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
            let mut bytes = [0; 8];
            self.try_fill_bytes(&mut bytes)?;
            Ok(u64::from_le_bytes(bytes))
        }

        fn try_fill_bytes(&mut self, destination: &mut [u8]) -> Result<(), Self::Error> {
            let end = self.offset + destination.len();
            destination.copy_from_slice(&self.bytes[self.offset..end]);
            self.offset = end;
            Ok(())
        }
    }

    impl hpke::rand_core::TryCryptoRng for FixedRng {}

    #[test]
    fn rfc_9180_x25519_sha256_chacha20poly1305_vector_matches() {
        let ikm_recipient = hex("1ac01f181fdf9f352797655161c58b75c656a6cc2716dcb66372da835542e1df");
        let ikm_ephemeral = hex("909a9b35d3dc4713a5e72a4da274b55d3d3821a37e5d099e74a647db583a904b");
        let (_, recipient_public) = X25519HkdfSha256::derive_keypair(&ikm_recipient);
        let mut rng = FixedRng {
            bytes: ikm_ephemeral,
            offset: 0,
        };
        let (enc, mut context) = hpke::setup_sender_with_rng::<Aead, Kdf, X25519HkdfSha256>(
            &OpModeS::Base,
            &recipient_public,
            b"Ode on a Grecian Urn",
            &mut rng,
        )
        .unwrap();
        let ciphertext = context
            .seal(b"Beauty is truth, truth beauty", b"Count-0")
            .unwrap();

        assert_eq!(
            enc.to_bytes().as_slice(),
            hex("1afa08d3dec047a643885163f1180476fa7ddb54c6a8029ea33f95796bf2ac4a")
        );
        assert_eq!(
            ciphertext,
            hex("1c5250d8034ec2b784ba2cfd69dbdb8af406cfe3ff938e131f0def8c8b60b4db21993c62ce81883d2dd1b51a28")
        );
        assert_eq!(<X25519HkdfSha256 as KemTrait>::KEM_ID, 0x0020);
        assert_eq!(<Kdf as hpke::kdf::Kdf>::KDF_ID, 0x0001);
        assert_eq!(<Aead as hpke::aead::Aead>::AEAD_ID, 0x0003);
    }

    #[test]
    fn relay_swapped_valid_prekey_is_refused_before_encryption() {
        let fixture = Fixture::new(7 * PREKEY_LIFETIME_MS);
        let other_dir = temp_dir("swapped-recipient");
        let other =
            RootAuthority::init(&other_dir, "other", fixture.now, 14 * PREKEY_LIFETIME_MS).unwrap();
        let mut other_ring = PrekeyRing::default();
        let announcement = other_ring
            .current_or_rotate(
                &other.device,
                other.credential.as_bytes(),
                other.authority.root_spki(),
                fixture.now,
            )
            .unwrap();
        let other_prekey =
            verify_announcement(other.authority.root_spki(), &announcement, fixture.now).unwrap();
        assert!(matches!(
            seal(
                &fixture.sender.device,
                &fixture.sender_device,
                fixture.prekey.device_id(),
                &other_prekey,
                fixture.now,
                fixture.routing_at(fixture.now),
                b"secret payload",
            ),
            Err(EnvelopeError::WrongRecipient)
        ));
        std::fs::remove_dir_all(other_dir).unwrap();
    }

    #[test]
    fn xwing_envelope_roundtrips_with_1120_byte_encapped_key() {
        let mut fixture = Fixture::new(7 * PREKEY_LIFETIME_MS);
        assert_eq!(fixture.prekey.suite(), SUITE_XWING);
        assert_eq!(fixture.prekey.public_key().len(), 1216);

        let routing = fixture.routing_at(fixture.now);
        let envelope = fixture.seal(routing.clone());
        let off = offsets(envelope.as_bytes());
        assert_eq!(off.ciphertext - 4 - off.enc, XWING_ENC_LEN);

        let opened = open(
            envelope.as_bytes(),
            fixture.prekey.device_id(),
            &fixture.sender_device,
            &mut fixture.ring,
            fixture.now,
        )
        .unwrap();
        assert_eq!(opened.routing, routing);
        assert_eq!(opened.plaintext.as_slice(), b"secret payload");
    }

    #[test]
    fn x25519_envelope_remains_backward_compatible_for_seal_and_open() {
        let mut fixture = Fixture::new(7 * PREKEY_LIFETIME_MS);
        let x25519_announcement = fixture
            .ring
            .rotate_x25519_for_test(
                &fixture.recipient.device,
                fixture.recipient.credential.as_bytes(),
                fixture.now,
                fixture.now + 7 * PREKEY_LIFETIME_MS,
            )
            .unwrap();
        let x25519_prekey = verify_announcement(
            fixture.recipient.authority.root_spki(),
            &x25519_announcement,
            fixture.now,
        )
        .unwrap();
        assert_eq!(x25519_prekey.suite(), SUITE_X25519);

        let routing = fixture.routing_at(fixture.now);
        let envelope = seal(
            &fixture.sender.device,
            &fixture.sender_device,
            x25519_prekey.device_id(),
            &x25519_prekey,
            fixture.now,
            routing.clone(),
            b"legacy suite payload",
        )
        .unwrap();
        let off = offsets(envelope.as_bytes());
        assert_eq!(off.ciphertext - 4 - off.enc, X25519_ENC_LEN);

        let opened = open(
            envelope.as_bytes(),
            x25519_prekey.device_id(),
            &fixture.sender_device,
            &mut fixture.ring,
            fixture.now,
        )
        .unwrap();
        assert_eq!(opened.routing, routing);
        assert_eq!(opened.plaintext.as_slice(), b"legacy suite payload");
    }

    #[test]
    fn envelope_rejects_mismatched_suite_id_and_truncated_encapped_key() {
        let mut fixture = Fixture::new(7 * PREKEY_LIFETIME_MS);
        let routing = fixture.routing_at(fixture.now);
        let envelope = fixture.seal(routing);

        // Unknown suite ID in header.
        let mut bad_suite = envelope.as_bytes().to_vec();
        bad_suite[1..3].copy_from_slice(&0x9999u16.to_be_bytes());
        assert_eq!(
            open(
                &bad_suite,
                fixture.prekey.device_id(),
                &fixture.sender_device,
                &mut fixture.ring,
                fixture.now,
            ),
            Err(EnvelopeError::UnsupportedSuite)
        );

        // Mismatched suite ID (X25519 header with 1120-byte X-Wing encapped key).
        let mut mismatched_suite = envelope.as_bytes().to_vec();
        mismatched_suite[1..3].copy_from_slice(&SUITE_X25519.to_be_bytes());
        assert_eq!(
            open(
                &mismatched_suite,
                fixture.prekey.device_id(),
                &fixture.sender_device,
                &mut fixture.ring,
                fixture.now,
            ),
            Err(EnvelopeError::Malformed)
        );

        // Truncated encapped key for X-Wing (32 bytes instead of 1120 bytes), re-signed.
        let off = offsets(envelope.as_bytes());
        let mut truncated = Vec::new();
        truncated.extend_from_slice(&envelope.as_bytes()[..off.enc - 2]);
        put_u16_bytes(&mut truncated, &[0u8; 32]).unwrap();
        put_u32_bytes(&mut truncated, b"ciphertext").unwrap();
        let sig = fixture
            .sender
            .device
            .sign(&signed_message(&truncated))
            .unwrap();
        truncated.extend_from_slice(&sig);
        assert_eq!(
            open(
                &truncated,
                fixture.prekey.device_id(),
                &fixture.sender_device,
                &mut fixture.ring,
                fixture.now,
            ),
            Err(EnvelopeError::Malformed)
        );
    }
}
