//! A sequential, pinned client for real-wire fixtures. No runtime manager
//! callers or reconnect/push handling until the subsequent verticals.
use super::{
    directory::Target,
    fixture_send::{Routing, Submission},
    manifest::Invalid,
    wire::{self, Outcome, Request, VERSION},
};
use crate::intercom::mesh::{
    handshake::{base64_encode, dial_relay_socket, MeshStream},
    identity::{self, DeviceIdentity},
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use std::{net::SocketAddr, time::Duration};
use tokio::{
    net::TcpStream,
    time::{timeout_at, Instant},
};
use tokio_tungstenite::tungstenite::Message;

pub(super) struct Client(MeshStream);

impl Client {
    pub(super) async fn connect(
        addr: SocketAddr,
        pin: [u8; 32],
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
    ) -> Result<Self, Invalid> {
        let deadline = Instant::now() + Duration::from_secs(5);
        timeout_at(deadline, async {
            let tcp = TcpStream::connect(addr).await.map_err(|_| Invalid)?;
            let mut ws = dial_relay_socket(tcp, device, pin, deadline).await.map_err(|_| Invalid)?;
            let root = identity::fingerprint(root);
            ws.send(wire::frame(&serde_json::json!({"type":"relay_hello", "v": VERSION, "root":root, "member":base64_encode(credential)})).ok_or(Invalid)?).await.map_err(|_| Invalid)?;
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Ready { #[serde(rename = "type")] kind: String, v: u8, root: String, device: String }
            let Ready { kind, v, root: admitted_root, device: admitted_device } = read(&mut ws).await?;
            if kind != "relay_ready" || v != VERSION || admitted_root != root || admitted_device != identity::fingerprint(device.spki()) { return Err(Invalid); }
            Ok(Self(ws))
        }).await.map_err(|_| Invalid)?
    }

    pub(super) async fn call(&mut self, request: Request) -> Result<Outcome, Invalid> {
        #[derive(Deserialize)]
        struct Reply {
            id: String,
            rpc_reply: bool,
            #[serde(flatten)]
            outcome: Outcome,
        }
        self.0
            .send(wire::frame(&request).ok_or(Invalid)?)
            .await
            .map_err(|_| Invalid)?;
        let reply: Reply = read(&mut self.0).await?;
        if !reply.rpc_reply
            || reply.id != request.id()
            || !matches!(
                (&request, &reply.outcome),
                (_, Outcome::Error { .. })
                    | (Request::List { .. }, Outcome::List { .. })
                    | (Request::Snapshot { .. }, Outcome::Snapshot { .. })
                    | (Request::Send { .. }, Outcome::Accepted { .. })
            )
            || matches!(&reply.outcome, Outcome::Accepted { status, .. } if !matches!(status.as_str(), "queued" | "accepted"))
        {
            return Err(Invalid);
        }
        Ok(reply.outcome)
    }

    pub(super) async fn send(
        &mut self,
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
        target: &Target,
        routing: Routing,
        opaque: &[u8],
    ) -> Result<Outcome, Invalid> {
        if routing.to_session != target.session()
            || routing.expected_recipient_device_id != target.device()
            || !target.belongs_to(root)
        {
            return Err(Invalid);
        }
        let id = routing.message_id.clone();
        let submission = Submission::sign(root, device, credential, routing, opaque)?;
        let outcome = self
            .call(Request::Send {
                v: VERSION,
                id: uuid::Uuid::new_v4().to_string(),
                submission,
            })
            .await?;
        if matches!(&outcome, Outcome::Accepted { message_id, .. } if message_id != &id) {
            return Err(Invalid);
        }
        Ok(outcome)
    }
}

async fn read<T: serde::de::DeserializeOwned>(ws: &mut MeshStream) -> Result<T, Invalid> {
    let Some(Ok(Message::Text(frame))) = ws.next().await else {
        return Err(Invalid);
    };
    serde_json::from_str(&frame).map_err(|_| Invalid)
}
