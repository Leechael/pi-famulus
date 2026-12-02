//! Canonical recipient receipt v1. The only path that can mint a Store receipt.
use super::MessageStatus;
#[cfg(any(test, feature = "test-clock"))]
use super::{ConnectionLease, DeliveryReceipt, StoreError, VerifiedRecipientProof};
use crate::intercom::mesh::identity::{self, DeviceIdentity};
use crate::relay::manifest::{self, Invalid};
#[cfg(any(test, feature = "test-clock"))]
use crate::relay::submission::message_id;
use serde::{Deserialize, Serialize};

const DOMAIN: &[u8] = b"pi-famulus/relay/recipient-receipt/v1\0";
const MAX_PROOF: usize = 12 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Delivered,
    Read,
    Refused,
}

impl Status {
    pub(crate) fn as_str(self) -> &'static str {
        MessageStatus::from(self).as_str()
    }
}

impl From<Status> for MessageStatus {
    fn from(status: Status) -> Self {
        match status {
            Status::Delivered => Self::Delivered,
            Status::Read => Self::Read,
            Status::Refused => Self::Refused,
        }
    }
}

/// Lookup by business id and original sender (ids are namespaced by origin).
/// Neither field supplies authority. Store scopes the lookup to the target lease.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg(any(test, feature = "test-clock"))]
pub(crate) struct Route {
    pub origin_device_id: String,
    pub message_id: String,
}

#[cfg(any(test, feature = "test-clock"))]
impl Route {
    pub(crate) fn valid(&self) -> bool {
        manifest::fingerprint(&self.origin_device_id) && message_id(&self.message_id)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    pub root: String,
    pub origin_device_id: String,
    pub recipient_device_id: String,
    pub to_session: String,
    pub message_id: String,
    pub envelope_commitment: [u8; 32],
}

impl Binding {
    pub(crate) fn sign(
        &self,
        device: &DeviceIdentity,
        status: Status,
    ) -> Result<Vec<u8>, Invalid> {
        if identity::fingerprint(device.spki()) != self.recipient_device_id {
            return Err(Invalid);
        }
        manifest::sign(
            DOMAIN,
            &Document {
                binding: self.clone(),
                status,
            },
            device,
        )
    }

    /// Also used by the fixture sender with the original sealed-to SPKI and
    /// original submission binding, not a relay-returned key or directory row.
    pub(crate) fn verify(
        &self,
        spki: &[u8],
        status: &str,
        signed: &[u8],
    ) -> Result<Status, Invalid> {
        if signed.len() > MAX_PROOF || identity::fingerprint(spki) != self.recipient_device_id {
            return Err(Invalid);
        }
        let doc: Document = manifest::open(DOMAIN, signed, spki)?;
        if doc.binding != *self || doc.status.as_str() != status {
            return Err(Invalid);
        }
        Ok(doc.status)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    binding: Binding,
    status: Status,
}

/// A role-scoped lookup, returned only by Store. Its fields don't confer any
/// authority until crypto succeeds and acknowledge rechecks the exact bindings.
#[cfg(any(test, feature = "test-clock"))]
pub(crate) struct Candidate {
    pub(crate) lease: ConnectionLease,
    pub(crate) binding: Binding,
}

#[cfg(any(test, feature = "test-clock"))]
impl Candidate {
    pub(crate) fn verify(
        self,
        root: &[u8],
        status: &str,
        encoded: &str,
        now: u64,
    ) -> Result<DeliveryReceipt, StoreError> {
        if encoded.len() > MAX_PROOF.div_ceil(3) * 4 {
            return Err(StoreError::InvalidInput);
        }
        // Admission already proved TLS possession for this Member's SPKI. Check
        // its role and time again and match that SPKI to the send-time pin.
        let member = manifest::member(root, self.lease.credential.signed_bytes.clone(), now)
            .map_err(|_| StoreError::CredentialExpired)?;
        if self.binding.root != identity::fingerprint(root)
            || self.binding.recipient_device_id != self.lease.device_id
        {
            return Err(StoreError::NotFound);
        }
        let signed_bytes =
            manifest::strict_base64(encoded).map_err(|_| StoreError::InvalidInput)?;
        let status = self
            .binding
            .verify(&member.spki, status, &signed_bytes)
            .map_err(|_| StoreError::InvalidInput)?;
        Ok(DeliveryReceipt {
            lease: self.lease,
            proof: VerifiedRecipientProof {
                tenant_id: self.binding.root,
                origin_device_id: self.binding.origin_device_id,
                recipient_device_id: self.binding.recipient_device_id,
                to_session: self.binding.to_session,
                message_id: self.binding.message_id,
                envelope_commitment: self.binding.envelope_commitment,
                status: status.into(),
                signed_bytes,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::tests::TempDir;

    #[test]
    fn recipient_receipt_transcript_binds_target_status_and_message() {
        let temp = TempDir::new();
        let mesh = identity::RootAuthority::init(&temp.0, "device", 1000, 100_000).unwrap();
        let binding = Binding {
            root: identity::fingerprint(mesh.authority.root_spki()),
            origin_device_id: "a".repeat(64),
            recipient_device_id: identity::fingerprint(mesh.device.spki()),
            to_session: "pi/exact".into(),
            message_id: "message-id".into(),
            envelope_commitment: [7; 32],
        };
        let signed = binding.sign(&mesh.device, Status::Delivered).unwrap();
        assert_eq!(
            binding
                .verify(mesh.device.spki(), "delivered", &signed)
                .unwrap(),
            Status::Delivered
        );
        // Modify the signed transcript while keeping the original signature.
        let (transcript, signature) = signed.split_at(signed.len() - 64);
        let transcript = std::str::from_utf8(transcript).unwrap();
        for (from, to, status, binding) in [
            (
                "pi/exact",
                "pi/other",
                "delivered",
                Binding {
                    to_session: "pi/other".into(),
                    ..binding.clone()
                },
            ),
            ("delivered", "read", "read", binding.clone()),
            (
                "message-id",
                "different!",
                "delivered",
                Binding {
                    message_id: "different!".into(),
                    ..binding.clone()
                },
            ),
        ] {
            let mut tampered = transcript.replace(from, to).into_bytes();
            tampered.extend_from_slice(signature);
            assert!(binding
                .verify(mesh.device.spki(), status, &tampered)
                .is_err());
        }
    }
}
