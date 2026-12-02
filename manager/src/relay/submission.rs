//! Relay admission metadata and commitment to the exact opaque device envelope.

use super::manifest::{self, Invalid};
use super::store::MemberCredentialEvidence;
#[cfg(any(test, feature = "test-clock"))]
use super::store::{ConnectionLease, NewMessage};
use crate::intercom::{
    mesh::{
        handshake::base64_encode,
        identity::{self, DeviceIdentity},
    },
    prekey::{CLOCK_SKEW_MS, QUEUE_TTL_MS},
};
use serde::{Deserialize, Serialize};

const DOMAIN: &[u8] = b"pi-famulus/relay/device-send/v1\0";
// Leave headroom under the 1 MiB framed message cap for the delivery projection
// (including base64 Member evidence, duplicated routing, and both deadlines).
const MAX_OPAQUE: usize = 640 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Routing {
    pub message_id: String,
    pub expected_recipient_device_id: String,
    pub to_session: String,
    pub from_session: Option<String>,
    pub reply_to: Option<String>,
    pub from_mode: String,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    root: String,
    sender: String,
    credential_hash: [u8; 32],
    routing: Routing,
    payload_hash: [u8; 32],
}

#[cfg(any(test, feature = "test-clock"))]
pub(crate) struct VerifiedSender {
    root: String,
    device: String,
    member: MemberCredentialEvidence,
}

#[cfg(any(test, feature = "test-clock"))]
impl VerifiedSender {
    pub(crate) fn into_store_parts(self) -> (String, String, MemberCredentialEvidence) {
        (self.root, self.device, self.member)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Submission {
    pub member: String,
    pub opaque: String,
}

// Preserve the original signed relay submission byte-for-byte in Store.
fn unpack(opaque: &[u8]) -> Result<(&[u8], &[u8]), Invalid> {
    let (size, rest) = opaque.split_first_chunk::<4>().ok_or(Invalid)?;
    let (proof, body) = rest
        .split_at_checked(u32::from_be_bytes(*size) as usize)
        .ok_or(Invalid)?;
    if body.is_empty() || opaque.len() > MAX_OPAQUE {
        return Err(Invalid);
    }
    Ok((proof, body))
}

impl Submission {
    pub(crate) fn sign(
        root: &[u8],
        device: &DeviceIdentity,
        member: &[u8],
        routing: Routing,
        opaque: &[u8],
    ) -> Result<Self, Invalid> {
        let doc = Document {
            root: identity::fingerprint(root),
            sender: identity::fingerprint(device.spki()),
            credential_hash: manifest::digest(member),
            routing,
            payload_hash: manifest::digest(opaque),
        };
        let proof = manifest::sign(DOMAIN, &doc, device)?;
        let len = u32::try_from(proof.len()).map_err(|_| Invalid)?;
        let mut envelope = len.to_be_bytes().to_vec();
        envelope.extend_from_slice(&proof);
        envelope.extend_from_slice(opaque);
        unpack(&envelope)?;
        Ok(Self {
            member: base64_encode(member),
            opaque: base64_encode(&envelope),
        })
    }

    #[cfg(any(test, feature = "test-clock"))]
    pub(crate) fn verify(
        self,
        root: &[u8],
        lease: &ConnectionLease,
        now: u64,
    ) -> Result<NewMessage, Invalid> {
        let member = manifest::member(root, manifest::strict_base64(&self.member)?, now)?;
        let sender = identity::fingerprint(&member.spki);
        if sender != lease.device_id() || identity::fingerprint(root) != lease.tenant_id() {
            return Err(Invalid);
        }
        let payload = manifest::strict_base64(&self.opaque)?;
        let (r, _) = open(root, &member, &payload, now)?;
        if now >= r.expires_at_ms {
            return Err(Invalid);
        }
        Ok(NewMessage {
            id: r.message_id,
            signed_sender_device_id: sender.clone(),
            envelope_sender: VerifiedSender {
                root: lease.tenant_id().into(),
                device: sender,
                member: member.evidence,
            }
            .into(),
            expected_recipient_device_id: r.expected_recipient_device_id,
            to_session: r.to_session,
            from_session: r.from_session,
            reply_to: r.reply_to,
            from_mode: r.from_mode,
            signed_created_at_ms: r.created_at_ms,
            signed_expires_at_ms: r.expires_at_ms,
            payload,
        })
    }
}

pub(crate) fn open<'a>(
    root: &[u8],
    member: &manifest::Member,
    opaque: &'a [u8],
    now: u64,
) -> Result<(Routing, &'a [u8]), Invalid> {
    let (proof, body) = unpack(opaque)?;
    let doc: Document = manifest::open(DOMAIN, proof, &member.spki)?;
    let r = doc.routing;
    if doc.root != identity::fingerprint(root)
        || doc.sender != identity::fingerprint(&member.spki)
        || doc.credential_hash != manifest::digest(&member.evidence.signed_bytes)
        || doc.payload_hash != manifest::digest(body)
        || !message_id(&r.message_id)
        || !manifest::fingerprint(&r.expected_recipient_device_id)
        || !manifest::session_id(&r.to_session)
        || r.from_session
            .as_deref()
            .is_some_and(|id| !manifest::session_id(id))
        || r.reply_to
            .as_deref()
            .is_some_and(|id| !manifest::session_id(id))
        || !matches!(r.from_mode.as_str(), "prompting" | "bypass")
        || !valid_times(&r, &member.evidence, now).unwrap_or(false)
    {
        return Err(Invalid);
    }
    Ok((r, body))
}

pub(crate) fn message_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_graphic())
}

fn valid_times(r: &Routing, member: &MemberCredentialEvidence, now: u64) -> Option<bool> {
    let credential_cap = member.not_after_ms.checked_add(CLOCK_SKEW_MS)?;
    let lifetime_cap = r
        .created_at_ms
        .checked_add(QUEUE_TTL_MS)?
        .checked_add(CLOCK_SKEW_MS)?;
    let proof_cap = r.expires_at_ms.checked_add(CLOCK_SKEW_MS)?;
    // Store uses signed SQLite integers, including for arithmetic bounds.
    i64::try_from(proof_cap.max(lifetime_cap).max(credential_cap)).ok()?;
    Some(
        r.created_at_ms <= r.expires_at_ms
            && r.expires_at_ms <= lifetime_cap
            && r.expires_at_ms <= credential_cap
            && now <= proof_cap
            && r.created_at_ms <= now.checked_add(CLOCK_SKEW_MS)?
            && r.created_at_ms >= member.not_before_ms.saturating_sub(CLOCK_SKEW_MS)
            && r.created_at_ms < credential_cap,
    )
}
