use super::store::ConnectionLease;
use serde::{Deserialize, Serialize};
use tokio_tungstenite::tungstenite::Message;

const VERSION: u8 = 1;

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
