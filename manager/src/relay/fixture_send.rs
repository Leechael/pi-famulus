//! Test-build-only signed public routing + opaque fixture bytes. This is not
//! an encryption codec and cannot be negotiated or used by a shipped binary.
use super::manifest::{self, Invalid};
use super::store::{ConnectionLease, MemberCredentialEvidence, NewMessage};
use crate::intercom::{
    mesh::{
        handshake::base64_encode,
        identity::{self, DeviceIdentity},
    },
    prekey::{CLOCK_SKEW_MS, QUEUE_TTL_MS},
};
use serde::{Deserialize, Serialize};

const DOMAIN: &[u8] = b"pi-famulus/relay/test-only-send/v1\0";
// Leave headroom under the 1 MiB framed message cap for encoding and routing.
const MAX_OPAQUE: usize = 640 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Routing {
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

pub(super) struct VerifiedSender {
    root: String,
    device: String,
    member: MemberCredentialEvidence,
}

impl VerifiedSender {
    pub(super) fn into_store_parts(self) -> (String, String, MemberCredentialEvidence) {
        (self.root, self.device, self.member)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Submission {
    pub member: String,
    pub proof: String,
    pub opaque: String,
}

impl Submission {
    pub(super) fn sign(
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
        Ok(Self {
            member: base64_encode(member),
            proof: base64_encode(&manifest::sign(DOMAIN, &doc, device)?),
            opaque: base64_encode(opaque),
        })
    }

    pub(super) fn verify(
        self,
        root: &[u8],
        lease: &ConnectionLease,
        now: u64,
    ) -> Result<NewMessage, Invalid> {
        let member = manifest::member(root, manifest::strict_base64(&self.member)?, now)?;
        let sender = identity::fingerprint(&member.spki);
        if sender != lease.device_id() {
            return Err(Invalid);
        }
        let doc: Document =
            manifest::open(DOMAIN, &manifest::strict_base64(&self.proof)?, &member.spki)?;
        let r = doc.routing;
        let payload = manifest::strict_base64(&self.opaque)?;
        if doc.root != lease.tenant_id()
            || doc.sender != sender
            || doc.credential_hash != manifest::digest(&member.evidence.signed_bytes)
            || doc.payload_hash != manifest::digest(&payload)
            || payload.is_empty()
            || payload.len() > MAX_OPAQUE
            || r.message_id.is_empty()
            || r.message_id.len() > 128
            || !r.message_id.bytes().all(|b| b.is_ascii_graphic())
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
        Ok(NewMessage {
            id: r.message_id,
            signed_sender_device_id: sender.clone(),
            envelope_sender: VerifiedSender {
                root: doc.root,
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
            && r.expires_at_ms > now
            && r.created_at_ms <= now.checked_add(CLOCK_SKEW_MS)?
            && r.created_at_ms >= member.not_before_ms.saturating_sub(CLOCK_SKEW_MS)
            && r.created_at_ms < credential_cap,
    )
}
