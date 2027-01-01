use super::store::{
    ConnectionLease, DeliveryAttempt, DirectorySnapshot, MessageStatus, ReceiptAttempt, StoreError,
};
use super::{
    endpoint,
    submission::{Routing, Submission},
};
use crate::intercom::mesh::{handshake::base64_encode, identity};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{self, Write};
use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
use tokio_tungstenite::tungstenite::Message;

pub(crate) const VERSION: u8 = 1;

/// Response header on which a relay names what it accepts beyond version 1: on
/// the WebSocket upgrade and on the HTTP v2 `open` response. Older relays send
/// none, and older clients ignore it. Nothing else may carry an extension: the
/// relay closes the connection on a request it cannot decode, and clients refuse
/// unknown fields in what they parse.
pub(crate) const FEATURES_HEADER: &str = "x-relay-features";
pub(crate) const FEATURES: &str = "directory-revision,directory-push,session-pause";
/// The revision pushed while the directory is too large to list.
pub(crate) const OVERFLOW_REVISION: &str = "overflow";

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Features {
    pub directory_revision: bool,
    /// The relay tells a connection that asks for it what the revision is.
    pub directory_push: bool,
    /// `flow` requests on a WebSocket. HTTP receives always carried the same.
    pub session_pause: bool,
}

impl Features {
    pub(crate) fn parse(header: Option<&str>) -> Self {
        let has = |name| header.is_some_and(|value| value.split(',').any(|it| it.trim() == name));
        Self {
            directory_revision: has("directory-revision"),
            directory_push: has("directory-push"),
            session_pause: has("session-pause"),
        }
    }
}
const MAX_REQUEST_ID_BYTES: usize = 128;
const MAX_FRAME: usize = 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    List {
        v: u8,
        id: String,
        /// The revision the client holds, empty for none. Only for relays that
        /// advertise `directory-revision`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<String>,
        /// From now on, push the revision when it changes and now and then.
        /// Only for relays that advertise `directory-push`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        watch: bool,
    },
    Snapshot {
        v: u8,
        id: String,
        member: String,
        manifest: String,
    },
    Send {
        v: u8,
        id: String,
        submission: Submission,
    },
    PlaintextEndpointSubmit {
        v: u8,
        id: String,
        submission: endpoint::Submission,
    },
    EndpointClaim {
        v: u8,
        id: String,
    },
    EndpointFinish {
        v: u8,
        id: String,
        claim: endpoint::Claim,
        receipt: Option<endpoint::Receipt>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unknown: bool,
    },
    EndpointStatus {
        v: u8,
        id: String,
        message_id: String,
    },
    Receipt {
        v: u8,
        id: String,
        origin_device_id: String,
        message_id: String,
        status: String,
        proof: String,
    },
    AuthorityReply {
        v: u8,
        id: String,
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        member: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    RenewMember {
        v: u8,
        id: String,
    },
    /// What this WebSocket connection may be sent, replacing what it said
    /// before. Only for relays that advertise `session-pause`.
    Flow {
        v: u8,
        id: String,
        /// Sessions whose deliveries stay at the relay for now.
        paused: Vec<String>,
        /// Deliveries, and bytes of their frames, that may be sent since the
        /// connection began. The relay may pass `bytes` by one delivery.
        deliveries: u64,
        bytes: u64,
    },
}

impl Request {
    pub(crate) fn id(&self) -> &str {
        match self {
            Self::List { id, .. }
            | Self::Snapshot { id, .. }
            | Self::Send { id, .. }
            | Self::PlaintextEndpointSubmit { id, .. }
            | Self::EndpointClaim { id, .. }
            | Self::EndpointFinish { id, .. }
            | Self::EndpointStatus { id, .. }
            | Self::Receipt { id, .. }
            | Self::AuthorityReply { id, .. }
            | Self::RenewMember { id, .. }
            | Self::Flow { id, .. } => id,
        }
    }

    /// Uses something an older relay does not know.
    #[cfg(test)]
    pub(crate) fn is_extension(&self) -> bool {
        matches!(self, Self::List { revision: Some(_), .. } | Self::Flow { .. })
    }

    pub(crate) fn decode(frame: Message) -> Option<Self> {
        let Message::Text(text) = frame else {
            return None;
        };
        let request: Self = serde_json::from_str(&text).ok()?;
        let v = match &request {
            Self::List { v, .. }
            | Self::Snapshot { v, .. }
            | Self::Send { v, .. }
            | Self::PlaintextEndpointSubmit { v, .. }
            | Self::EndpointClaim { v, .. }
            | Self::EndpointFinish { v, .. }
            | Self::EndpointStatus { v, .. }
            | Self::Receipt { v, .. }
            | Self::AuthorityReply { v, .. }
            | Self::RenewMember { v, .. }
            | Self::Flow { v, .. } => *v,
        };
        let id = request.id();
        (v == VERSION && Self::valid_id(id)).then_some(request)
    }

    pub(crate) fn valid_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= MAX_REQUEST_ID_BYTES
            && id.bytes().all(|byte| byte.is_ascii_graphic())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Listed {
    pub manifest: String,
    pub member: String,
    // Advisory negative filter; never confers authority to an unsigned row.
    pub online: Vec<String>,
}

pub(crate) fn list(
    snapshot: DirectorySnapshot,
    visible: impl Fn(&super::store::ManifestEvidence) -> bool,
) -> Vec<Listed> {
    let mut online: HashMap<_, Vec<_>> = HashMap::new();
    for row in snapshot.sessions {
        online.entry(row.owner_device_id).or_default().push(row.id);
    }
    snapshot
        .manifests
        .into_iter()
        .filter(visible)
        .map(|evidence| Listed {
            manifest: base64_encode(&evidence.signed_bytes),
            member: base64_encode(&evidence.signer_credential.signed_bytes),
            online: online.remove(&evidence.owner_device_id).unwrap_or_default(),
        })
        .collect()
}

/// A token for exactly what a `list` reply would carry. `epoch` is new in every
/// relay process.
pub(crate) fn revision(epoch: &str, manifests: &[Listed]) -> String {
    let mut sent = epoch.as_bytes().to_vec();
    sent.push(0);
    // Strings and vectors of them always serialize.
    serde_json::to_writer(&mut sent, manifests).expect("a directory serializes");
    identity::fingerprint(&sent)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Outcome {
    List {
        manifests: Vec<Listed>,
        /// Present when the request named a revision.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<String>,
    },
    /// What the client holds is still exactly what `list` would send.
    ListUnchanged {},
    FlowAck {},
    Snapshot {
        applied: Vec<String>,
        conflicts: Vec<String>,
    },
    Accepted {
        message_id: String,
        status: String,
        deduplicated: bool,
    },
    EndpointQueued {
        message_id: String,
        deduplicated: bool,
    },
    EndpointClaimed {
        item: Option<Box<endpoint::Item>>,
    },
    EndpointFinished {},
    EndpointState {
        live: bool,
        receipt: Option<endpoint::Receipt>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unknown: bool,
    },
    ReceiptAck {
        message_id: String,
        status: String,
    },
    AuthorityAck {},
    Renewed {
        member: String,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Names the refusal of a directory too large to list. A client keeps its link
/// and its last directory on it, so the text is part of the protocol.
pub(crate) const LIST_OVERFLOW: &str = "directory too large";

pub(crate) fn error(error: StoreError, invalid: &'static str) -> Option<Outcome> {
    use StoreError::*;
    let (code, message) = match error {
        StaleConnection | CredentialExpired | Corrupt | SchemaTooNew | Migration => return None,
        NotFound => ("not_found", "unknown session"),
        InvalidInput | MessageConflict | InvalidTransition | ManifestConflict => {
            ("invalid_argument", invalid)
        }
        Capacity => ("unavailable", "session message capacity reached"),
        ListOverflow => ("unavailable", LIST_OVERFLOW),
        Busy | Unavailable => ("unavailable", "operation unavailable"),
    };
    Some(Outcome::Error {
        code: code.into(),
        message: message.into(),
    })
}

#[derive(Serialize)]
pub(crate) struct Reply<'a> {
    pub id: &'a str,
    pub rpc_reply: bool,
    #[serde(flatten)]
    pub outcome: Outcome,
}

// No serialize-then-truncate; only complete reply documents cross the wire.
pub(crate) fn frame(value: &impl Serialize) -> Option<Message> {
    struct Bounded(Vec<u8>);
    impl Write for Bounded {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.len() > MAX_FRAME - self.0.len() {
                return Err(io::Error::other("relay frame exceeds encoded limit"));
            }
            self.0.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut encoded = Bounded(Vec::new());
    serde_json::to_writer(&mut encoded, value).ok()?;
    Some(Message::Text(String::from_utf8(encoded.0).ok()?.into()))
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Push {
    Deliver(Deliver),
    Receipt(ReceiptPush),
    AuthorityRequest(AuthorityRequest),
    /// The revision a `list` would carry now, for a connection that watches.
    Directory(DirectoryPush),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DirectoryPush {
    pub revision: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AuthorityRequest {
    pub request_id: String,
    pub kind: String,
    pub device_spki: String,
    pub presentation: String,
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(test, derive(Clone))]
#[serde(deny_unknown_fields)]
pub(crate) struct Deliver {
    pub origin_device_id: String,
    pub member: String,
    pub dispatch_deadline_ms: u64,
    pub routing: Routing,
    pub opaque: String,
}

impl From<&DeliveryAttempt> for Push {
    fn from(attempt: &DeliveryAttempt) -> Self {
        Self::Deliver(Deliver {
            origin_device_id: attempt.origin_device_id.clone(),
            member: base64_encode(&attempt.sender_credential.signed_bytes),
            dispatch_deadline_ms: attempt.dispatch_deadline_ms,
            routing: Routing {
                message_id: attempt.message_id.clone(),
                expected_recipient_device_id: attempt.recipient_device_id.clone(),
                to_session: attempt.to_session.clone(),
                from_session: attempt.from_session.clone(),
                reply_to: attempt.reply_to.clone(),
                from_mode: attempt.from_mode.clone(),
                created_at_ms: attempt.signed_created_at_ms,
                expires_at_ms: attempt.signed_expires_at_ms,
            },
            opaque: base64_encode(&attempt.payload),
        })
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Authority {
    Relay,
    Recipient,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReceiptPush {
    pub message_id: String,
    pub status: String,
    pub authority: Authority,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof: Option<String>,
}

impl TryFrom<&ReceiptAttempt> for Push {
    type Error = StoreError;

    fn try_from(attempt: &ReceiptAttempt) -> Result<Self, Self::Error> {
        let (authority, proof) = match (attempt.status, &attempt.proof) {
            (
                MessageStatus::Delivered | MessageStatus::Read | MessageStatus::Refused,
                Some(proof),
            ) => (
                Authority::Recipient,
                Some(base64_encode(&proof.signed_bytes)),
            ),
            (MessageStatus::Queued | MessageStatus::Held | MessageStatus::Expired, None) => {
                (Authority::Relay, None)
            }
            _ => return Err(StoreError::Corrupt),
        };
        Ok(Self::Receipt(ReceiptPush {
            message_id: attempt.message_id.clone(),
            status: attempt.status.as_str().into(),
            authority,
            proof,
        }))
    }
}

pub(crate) fn unauthenticated_close() -> Message {
    Message::Close(Some(CloseFrame {
        code: CloseCode::Policy,
        reason: "unauthenticated".into(),
    }))
}

pub(crate) fn protocol_close() -> Message {
    Message::Close(Some(CloseFrame {
        code: CloseCode::Protocol,
        reason: "protocol error".into(),
    }))
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Hello {
    #[serde(rename = "type")]
    kind: HelloKind,
    v: u8,
    pub(crate) root: String,
    pub(crate) member: String,
    #[serde(default)]
    pub(crate) presentation_kind: Option<String>,
    #[serde(default)]
    pub(crate) authority: bool,
    #[serde(default)]
    pub(crate) auth_sig: Option<String>,
}

#[derive(Clone, Deserialize)]
enum HelloKind {
    #[serde(rename = "relay_hello")]
    RelayHello,
}

impl Hello {
    pub(crate) fn decode(frame: Message) -> Option<Self> {
        let Message::Text(text) = frame else {
            return None;
        };
        let hello: Self = serde_json::from_str(&text).ok()?;
        match hello.kind {
            HelloKind::RelayHello if hello.v == VERSION => Some(hello),
            _ => None,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Ready<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    v: u8,
    root: &'a str,
    device: &'a str,
}

impl Ready<'_> {
    pub(crate) fn frame(root: &str, lease: &ConnectionLease) -> Option<Message> {
        frame(&Ready {
            kind: "relay_ready",
            v: VERSION,
            root,
            device: lease.device_id(),
        })
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Init {
    #[serde(rename = "type")]
    kind: InitKind,
    v: u8,
    pub(crate) client_nonce: String,
    pub(crate) authority: String,
}

#[derive(Clone, Deserialize)]
enum InitKind {
    #[serde(rename = "relay_init")]
    RelayInit,
}

impl Init {
    pub(crate) fn decode(frame: Message) -> Option<Self> {
        let Message::Text(text) = frame else {
            return None;
        };
        let init: Self = serde_json::from_str(&text).ok()?;
        match init.kind {
            InitKind::RelayInit
                if init.v == VERSION
                    && !init.authority.is_empty()
                    && init.authority.len() <= 256 =>
            {
                Some(init)
            }
            _ => None,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Challenge<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    v: u8,
    server_nonce: &'a str,
    relay_spki: &'a str,
    sig: &'a str,
}

impl Challenge<'_> {
    pub(crate) fn frame(server_nonce: &str, relay_spki: &str, sig: &str) -> Option<Message> {
        frame(&Challenge {
            kind: "relay_challenge",
            v: VERSION,
            server_nonce,
            relay_spki,
            sig,
        })
    }
}
