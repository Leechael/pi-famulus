//! Durable relay state; no transport, signature verification, or HPKE opening.
//!
//! Admission, manifest, and receipt verifier implementations may mint the
//! private inputs from child modules; returned evidence is not authority.
//! The wire integration must bound encoded frames separately from the Store's
//! raw directory budget, enforce credential time and recheck delivery deadlines
//! at writer handoff. Dedup's status is informational, not a recipient proof.
//!
//! Later gates: A1 receiver-side time and per-origin replay limits, A6
//! receiver-side origin comparison, and A7 renewal-aware reconnect.

use std::fmt;
use std::time::Duration;

pub(crate) mod recipient_receipt;
pub mod sqlite;

#[cfg(test)]
mod tests;

pub type TenantId = String;
pub type DeviceId = String;
pub type MessageId = String;
pub type SessionId = String;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthenticatedDevice {
    tenant_id: TenantId,
    device_id: DeviceId,
    credential: MemberCredentialEvidence,
}

impl super::admission::VerifiedAdmission {
    pub(super) fn into_device(self, tenant_id: TenantId) -> AuthenticatedDevice {
        let (device_id, credential) = self.into_device_parts();
        AuthenticatedDevice {
            tenant_id,
            device_id,
            credential,
        }
    }
}

/// Exact Member presentation and bounds. Evidence alone does not authenticate
/// a connection; only the admission verifier can make an AuthenticatedDevice.
#[derive(Clone, PartialEq, Eq)]
pub struct MemberCredentialEvidence {
    pub not_before_ms: u64,
    pub not_after_ms: u64,
    pub signed_bytes: Vec<u8>,
}

impl fmt::Debug for MemberCredentialEvidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemberCredentialEvidence")
            .field("not_before_ms", &self.not_before_ms)
            .field("not_after_ms", &self.not_after_ms)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionId(pub String);

#[derive(Clone, PartialEq, Eq)]
pub struct ConnectionLease {
    tenant_id: TenantId,
    device_id: DeviceId,
    credential: MemberCredentialEvidence,
    generation: u64,
    nonce: [u8; 16],
}

impl fmt::Debug for ConnectionLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionLease")
            .field("tenant_id", &self.tenant_id)
            .field("device_id", &self.device_id)
            .field("generation", &self.generation)
            .field("nonce", &"<redacted>")
            .finish()
    }
}

impl ConnectionLease {
    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn credential(&self) -> &MemberCredentialEvidence {
        &self.credential
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionAdvertisement {
    pub id: SessionId,
    pub name: Option<String>,
    pub harness: String,
    pub metadata_json: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub id: SessionId,
    pub owner_device_id: DeviceId,
    pub name: Option<String>,
    pub harness: String,
    pub metadata_json: String,
}

/// A snapshot minted only by the manifest verifier after checking
/// the signature and projecting exact sessions from the signed bytes. The
/// signer credential must byte-equal the lease credential and the signed
/// expiry must not exceed its not_after. Store rechecks both. No raw constructor.
#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedManifest {
    evidence: ManifestEvidence,
    sessions: Vec<SessionAdvertisement>,
    endpoints: Vec<super::endpoint::Advertisement>,
}

impl fmt::Debug for VerifiedManifest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifiedManifest")
            .field("evidence", &self.evidence)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ManifestEvidence {
    pub tenant_id: TenantId,
    pub owner_device_id: DeviceId,
    pub sequence: u64,
    pub signed_expires_at_ms: u64,
    pub signed_bytes: Vec<u8>,
    pub signer_credential: MemberCredentialEvidence,
}

impl fmt::Debug for ManifestEvidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ManifestEvidence")
            .field("sequence", &self.sequence)
            .finish_non_exhaustive()
    }
}

impl super::manifest::Verified {
    pub(super) fn for_tenant(self, tenant: &str) -> VerifiedManifest {
        let endpoints = self
            .rows()
            .iter()
            .filter_map(|row| row.endpoint.clone())
            .collect();
        let (mut evidence, sessions) = self.into_store_parts();
        evidence.tenant_id = tenant.into();
        VerifiedManifest {
            evidence,
            sessions,
            endpoints,
        }
    }
}

/// Exact signed evidence, plus the Store's advisory online rows. Conflict rows
/// are excluded from sessions, not edited out of the signed manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectorySnapshot {
    pub sessions: Vec<DirectoryEntry>,
    pub manifests: Vec<ManifestEvidence>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotResult {
    pub applied: Vec<SessionId>,
    pub conflicts: Vec<SessionId>,
}

/// The outer proof verifier mints this evidence only after verifying the exact
/// envelope credential against the tenant root and envelope signer device.
/// It is not derived from the currently admitted lease credential.
#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedEnvelopeSender {
    tenant_id: TenantId,
    device_id: DeviceId,
    credential: MemberCredentialEvidence,
}

impl From<super::submission::VerifiedSender> for VerifiedEnvelopeSender {
    fn from(verified: super::submission::VerifiedSender) -> Self {
        let (tenant_id, device_id, credential) = verified.into_store_parts();
        Self {
            tenant_id,
            device_id,
            credential,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct NewMessage {
    pub id: MessageId,
    // The caller verifies these values against the signed outer envelope.
    pub signed_sender_device_id: DeviceId,
    /// Exact verified envelope signer credential, independent of the active lease credential.
    pub envelope_sender: VerifiedEnvelopeSender,
    pub expected_recipient_device_id: DeviceId,
    pub signed_created_at_ms: u64,
    pub signed_expires_at_ms: u64,
    pub to_session: SessionId,
    pub from_session: Option<SessionId>,
    pub reply_to: Option<String>,
    pub from_mode: String,
    pub payload: Vec<u8>,
}

impl fmt::Debug for NewMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewMessage")
            .field("id", &self.id)
            .field("to_session", &self.to_session)
            .field("from_session", &self.from_session)
            .field("reply_to", &self.reply_to)
            .field("from_mode", &self.from_mode)
            .field("payload_len", &self.payload.len())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageStatus {
    Queued,
    Accepted,
    Held,
    Unknown,
    Delivered,
    Read,
    Refused,
    Denied,
    Dropped,
    Expired,
}

impl MessageStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Accepted => "accepted",
            Self::Held => "held",
            Self::Unknown => "unknown",
            Self::Delivered => "delivered",
            Self::Read => "read",
            Self::Refused => "refused",
            Self::Denied => "denied",
            Self::Dropped => "dropped",
            Self::Expired => "expired",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, StoreError> {
        match value {
            "queued" => Ok(Self::Queued),
            "accepted" => Ok(Self::Accepted),
            "held" => Ok(Self::Held),
            "unknown" => Ok(Self::Unknown),
            "delivered" => Ok(Self::Delivered),
            "read" => Ok(Self::Read),
            "refused" => Ok(Self::Refused),
            "denied" => Ok(Self::Denied),
            "dropped" => Ok(Self::Dropped),
            "expired" => Ok(Self::Expired),
            _ => Err(StoreError::Corrupt),
        }
    }

    pub(crate) fn is_undelivered(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Accepted | Self::Held | Self::Unknown
        )
    }

    pub(crate) fn requires_recipient_proof(self) -> bool {
        matches!(self, Self::Delivered | Self::Read | Self::Refused)
    }

    /// A read needs no delivered before it: a recipient that reads a message
    /// before its write is confirmed, or as it is injected, sends the read
    /// receipt alone. A queued message has not been handed to anyone, so no
    /// recipient delivered or read it.
    pub(crate) fn permits(self, next: Self) -> bool {
        if self == next {
            return true;
        }
        match (self, next) {
            (Self::Accepted, Self::Held | Self::Unknown | Self::Delivered)
            | (Self::Held | Self::Unknown, Self::Delivered)
            | (Self::Accepted | Self::Held | Self::Unknown | Self::Delivered, Self::Read) => true,
            (current, Self::Refused | Self::Denied | Self::Dropped) => current.is_undelivered(),
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmitOutcome {
    pub message_id: MessageId,
    pub status: MessageStatus,
    pub deduplicated: bool,
    /// Only for a new submission; dedup never reserves or borrows backfill.
    pub initial_receipt_token: Option<OutboundToken>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct DeliveryAttempt {
    pub message_id: MessageId,
    pub origin_device_id: DeviceId,
    pub recipient_device_id: DeviceId,
    pub sender_credential: MemberCredentialEvidence,
    /// The trusted Store admission time, distinct from signed creation.
    pub store_created_at_ms: u64,
    pub signed_created_at_ms: u64,
    pub signed_expires_at_ms: u64,
    pub dispatch_deadline_ms: u64,
    pub to_session: SessionId,
    pub from_session: Option<SessionId>,
    pub reply_to: Option<String>,
    pub from_mode: String,
    pub payload: Vec<u8>,
    pub token: OutboundToken,
}

impl fmt::Debug for DeliveryAttempt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeliveryAttempt")
            .field("message_id", &self.message_id)
            .field("to_session", &self.to_session)
            .field("from_session", &self.from_session)
            .field("reply_to", &self.reply_to)
            .field("from_mode", &self.from_mode)
            .field("payload_len", &self.payload.len())
            .field("token", &self.token)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiptAttempt {
    pub message_id: MessageId,
    pub status: MessageStatus,
    pub proof: Option<StoredRecipientProof>,
    pub token: OutboundToken,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outbound {
    Delivery(DeliveryAttempt),
    Receipt(ReceiptAttempt),
}

/// Only the receipt verifier may mint this input, after checking the recipient's
/// signature against the sealed-to identity. The verifier belongs in a child
/// module of this interface; there is deliberately no unchecked constructor.
pub struct DeliveryReceipt {
    lease: ConnectionLease,
    proof: VerifiedRecipientProof,
}

impl fmt::Debug for DeliveryReceipt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeliveryReceipt").finish_non_exhaustive()
    }
}

struct VerifiedRecipientProof {
    tenant_id: TenantId,
    message_id: MessageId,
    origin_device_id: DeviceId,
    recipient_device_id: DeviceId,
    to_session: SessionId,
    status: MessageStatus,
    envelope_commitment: [u8; 32],
    signed_bytes: Vec<u8>,
}

/// Durable evidence for the origin to verify independently. This is not a
/// capability and cannot be converted back into an acknowledgement.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredRecipientProof {
    pub tenant_id: TenantId,
    pub message_id: MessageId,
    pub origin_device_id: DeviceId,
    pub recipient_device_id: DeviceId,
    pub to_session: SessionId,
    pub status: MessageStatus,
    /// SHA-256 of the exact submitted opaque envelope bytes.
    pub envelope_commitment: [u8; 32],
    pub signed_bytes: Vec<u8>,
}

impl fmt::Debug for StoredRecipientProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredRecipientProof")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct OutboundToken {
    pub(crate) kind: TokenKind,
    tenant_id: TenantId,
    origin_device_id: DeviceId,
    message_id: MessageId,
    pub(crate) event_id: Option<i64>,
    pub(crate) event_status: Option<MessageStatus>,
    pub(crate) generation: u64,
    pub(crate) nonce: [u8; 16],
}

impl fmt::Debug for OutboundToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutboundToken")
            .field("kind", &self.kind)
            .field("tenant_id", &self.tenant_id)
            .field("message_id", &self.message_id)
            .field("event_id", &self.event_id)
            .field("event_status", &self.event_status)
            .field("generation", &self.generation)
            .field("nonce", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TokenKind {
    Delivery,
    Receipt,
    ReceiptPush,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MaintenanceResult {
    pub expired: usize,
    pub collected: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    pub queue_ttl: Duration,
    pub terminal_retention: Duration,
    pub per_session_cap: usize,
    pub max_payload_bytes: usize,
    pub max_snapshot_bytes: usize,
    pub max_snapshot_rows: usize,
    // deferred: tenant-wide quotas | impact: combined valid device snapshots can exceed the list cap | trigger: M3 hosted quotas
    pub max_list_bytes: usize,
    pub max_list_rows: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            queue_ttl: Duration::from_secs(7 * 24 * 60 * 60),
            terminal_retention: Duration::from_secs(30 * 24 * 60 * 60),
            per_session_cap: 1000,
            max_payload_bytes: 1024 * 1024,
            max_snapshot_bytes: 1024 * 1024,
            max_snapshot_rows: 4096,
            max_list_bytes: 8 * 1024 * 1024,
            max_list_rows: 8 * 4096,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    InvalidInput,
    CredentialExpired,
    StaleConnection,
    NotFound,
    MessageConflict,
    Capacity,
    ListOverflow,
    ManifestConflict,
    InvalidTransition,
    Busy,
    Unavailable,
    Corrupt,
    SchemaTooNew,
    Migration,
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for StoreError {}

#[allow(async_fn_in_trait)]
pub trait Store: Send + Sync {
    async fn connect(
        &self,
        device: AuthenticatedDevice,
        connection_id: ConnectionId,
    ) -> Result<ConnectionLease, StoreError>;
    async fn disconnect(&self, connection: &ConnectionLease) -> Result<(), StoreError>;
    async fn replace_sessions(
        &self,
        connection: &ConnectionLease,
        manifest: VerifiedManifest,
    ) -> Result<SnapshotResult, StoreError>;
    async fn list_sessions(
        &self,
        connection: &ConnectionLease,
    ) -> Result<DirectorySnapshot, StoreError>;
    async fn submit(
        &self,
        connection: &ConnectionLease,
        message: NewMessage,
    ) -> Result<SubmitOutcome, StoreError>;
    async fn claim_outbound(
        &self,
        connection: &ConnectionLease,
        limit: usize,
    ) -> Result<Vec<Outbound>, StoreError>;
    async fn confirm_outbound(
        &self,
        connection: &ConnectionLease,
        token: OutboundToken,
    ) -> Result<(), StoreError>;
    async fn acknowledge(
        &self,
        connection: &ConnectionLease,
        receipt: DeliveryReceipt,
    ) -> Result<(), StoreError>;
    async fn maintain(&self) -> Result<MaintenanceResult, StoreError>;
}
