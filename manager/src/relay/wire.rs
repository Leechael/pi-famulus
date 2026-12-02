use super::store::ConnectionLease;
use serde::{Deserialize, Serialize};
use tokio_tungstenite::tungstenite::{
    Message,
    protocol::{CloseFrame, frame::coding::CloseCode},
};

const VERSION: u8 = 1;
const MAX_REQUEST_ID_BYTES: usize = 128;

/// Until the next vertical, only an unambiguous request header is recognized.
/// No application body is interpreted or dispatched to Store.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    #[serde(rename = "type")]
    _op: Operation,
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    List,
    Snapshot,
    Send,
    Receipt,
}

#[derive(Serialize)]
struct ErrorReply {
    #[serde(rename = "type")]
    kind: &'static str,
    id: String,
    rpc_reply: bool,
    code: &'static str,
    message: &'static str,
}

impl Request {
    pub(super) fn decode(frame: Message) -> Option<Self> {
        let Message::Text(text) = frame else {
            return None;
        };
        let request: Self = serde_json::from_str(&text).ok()?;
        (!request.id.is_empty()
            && request.id.len() <= MAX_REQUEST_ID_BYTES
            && request.id.bytes().all(|byte| byte.is_ascii_graphic()))
        .then_some(request)
    }

    pub(super) fn unavailable(self) -> Message {
        let error = ErrorReply {
            kind: "error",
            id: self.id,
            rpc_reply: true,
            code: "unavailable",
            message: "operation unavailable",
        };
        Message::Text(
            serde_json::to_string(&error)
                .expect("relay error is serializable")
                .into(),
        )
    }
}

pub(super) fn unauthenticated_close() -> Message {
    Message::Close(Some(CloseFrame {
        code: CloseCode::Policy,
        reason: "unauthenticated".into(),
    }))
}

pub(super) fn protocol_close() -> Message {
    Message::Close(Some(CloseFrame {
        code: CloseCode::Protocol,
        reason: "protocol error".into(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Hello {
    #[serde(rename = "type")]
    kind: HelloKind,
    v: u8,
    pub(super) root: String,
    pub(super) member: String,
}

#[derive(Deserialize)]
enum HelloKind {
    #[serde(rename = "relay_hello")]
    RelayHello,
}

impl Hello {
    pub(super) fn decode(frame: Message) -> Option<Self> {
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
pub(super) struct Ready<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    v: u8,
    root: &'a str,
    device: &'a str,
}

impl Ready<'_> {
    pub(super) fn frame(lease: &ConnectionLease) -> Message {
        let ready = Ready {
            kind: "relay_ready",
            v: VERSION,
            root: lease.tenant_id(),
            device: lease.device_id(),
        };
        Message::Text(
            serde_json::to_string(&ready)
                .expect("relay ready is serializable")
                .into(),
        )
    }
}
