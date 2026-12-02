use std::fmt;
use std::time::Duration;

pub mod sqlite;

#[cfg(test)]
mod tests;

pub type TenantId = String;
pub type DeviceId = String;
pub type MessageId = String;
pub type SessionId = String;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthenticatedDevice {
    pub tenant_id: TenantId,
    pub device_id: DeviceId,
    pub credential_not_after_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionId(pub String);

#[derive(Clone, PartialEq, Eq)]
pub struct ConnectionLease {
    tenant_id: TenantId,
    device_id: DeviceId,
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotResult {
    pub applied: Vec<SessionId>,
    pub conflicts: Vec<SessionId>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct NewMessage {
    pub id: MessageId,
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
        !matches!(self, Self::Queued | Self::Accepted | Self::Expired)
    }

    pub(crate) fn permits(self, next: Self) -> bool {
        if self == next {
            return true;
        }
        match (self, next) {
            (Self::Accepted, Self::Held | Self::Unknown | Self::Delivered)
            | (Self::Held | Self::Unknown, Self::Delivered)
            | (Self::Delivered, Self::Read) => true,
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
    pub proof: Option<RecipientProof>,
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryReceipt {
    lease: ConnectionLease,
    proof: RecipientProof,
}

/// Durable evidence for the origin to verify independently. This is not a
/// capability and cannot be converted back into an acknowledgement.
#[derive(Clone, PartialEq, Eq)]
pub struct RecipientProof {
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

impl fmt::Debug for RecipientProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecipientProof").finish_non_exhaustive()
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
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            queue_ttl: Duration::from_secs(7 * 24 * 60 * 60),
            terminal_retention: Duration::from_secs(30 * 24 * 60 * 60),
            per_session_cap: 1000,
            max_payload_bytes: 1024 * 1024,
            max_snapshot_bytes: 1024 * 1024,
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
        sessions: Vec<SessionAdvertisement>,
    ) -> Result<SnapshotResult, StoreError>;
    async fn list_sessions(
        &self,
        connection: &ConnectionLease,
    ) -> Result<Vec<DirectoryEntry>, StoreError>;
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
