//! Sequential pinned client for real-wire fixtures only. No manager ingress.
use super::{
    directory::Target,
    fixture_send::{self, Routing, Submission},
    manifest::{self, Invalid},
    store::recipient_receipt::Binding,
    wire::{self, Deliver, Outcome, Push, Request, VERSION},
};
use crate::intercom::mesh::{
    handshake::{base64_encode, dial_relay_socket, MeshStream},
    identity::{self, DeviceIdentity},
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use std::{collections::VecDeque, net::SocketAddr, time::Duration};
use tokio::{
    net::TcpStream,
    time::{timeout_at, Instant},
};
use tokio_tungstenite::tungstenite::Message;

pub(super) struct Client {
    socket: MeshStream,
    pushes: VecDeque<Push>,
}

pub(super) struct ValidatedDelivery {
    pub routing: Routing,
    pub origin: String,
    pub member: Vec<u8>,
    pub dispatch_deadline_ms: u64,
    pub opaque: Vec<u8>,
    pub fixture_bytes: Vec<u8>,
}

impl ValidatedDelivery {
    pub(super) fn binding(&self, root: &[u8]) -> Binding {
        Binding {
            root: identity::fingerprint(root),
            origin_device_id: self.origin.clone(),
            recipient_device_id: self.routing.expected_recipient_device_id.clone(),
            to_session: self.routing.to_session.clone(),
            message_id: self.routing.message_id.clone(),
            envelope_commitment: manifest::digest(&self.opaque),
        }
    }

    pub(super) fn verify(
        delivery: Deliver,
        root: &[u8],
        recipient: &DeviceIdentity,
        session: &str,
        now: u64,
    ) -> Result<Self, Invalid> {
        let member = manifest::member(root, manifest::strict_base64(&delivery.member)?, now)?;
        let opaque = manifest::strict_base64(&delivery.opaque)?;
        let (signed, fixture_bytes) = fixture_send::open(root, &member, &opaque, now)?;
        if delivery.origin_device_id != identity::fingerprint(&member.spki)
            || signed != delivery.routing
            || signed.expected_recipient_device_id != identity::fingerprint(recipient.spki())
            || signed.to_session != session
        {
            return Err(Invalid);
        }
        // Relay deadline is diagnostic, never validation time or signed expiry.
        Ok(Self {
            routing: signed,
            origin: delivery.origin_device_id,
            dispatch_deadline_ms: delivery.dispatch_deadline_ms,
            member: member.evidence.signed_bytes,
            fixture_bytes: fixture_bytes.to_vec(),
            opaque,
        })
    }
}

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
            Ok(Self { socket: ws, pushes: VecDeque::new() })
        }).await.map_err(|_| Invalid)?
    }

    pub(super) async fn next_push(&mut self) -> Result<Push, Invalid> {
        if let Some(push) = self.pushes.pop_front() {
            return Ok(push);
        }
        read(&mut self.socket).await
    }

    pub(super) async fn call(&mut self, request: Request) -> Result<Outcome, Invalid> {
        #[derive(Deserialize)]
        struct Reply {
            id: String,
            rpc_reply: bool,
            #[serde(flatten)]
            outcome: Outcome,
        }
        self.socket
            .send(wire::frame(&request).ok_or(Invalid)?)
            .await
            .map_err(|_| Invalid)?;
        let reply: Reply = loop {
            let raw = text(&mut self.socket).await?;
            if let Ok(reply) = serde_json::from_str::<Reply>(&raw) {
                break reply;
            }
            if self.pushes.len() == 4 {
                return Err(Invalid);
            }
            self.pushes
                .push_back(serde_json::from_str(&raw).map_err(|_| Invalid)?);
        };
        if !reply.rpc_reply
            || reply.id != request.id()
            || !matches!(
                (&request, &reply.outcome),
                (_, Outcome::Error { .. })
                    | (Request::List { .. }, Outcome::List { .. })
                    | (Request::Snapshot { .. }, Outcome::Snapshot { .. })
                    | (Request::Send { .. }, Outcome::Accepted { .. })
                    | (Request::Receipt { .. }, Outcome::ReceiptAck { .. })
            )
            || matches!(&reply.outcome, Outcome::Accepted { status, .. } if !matches!(status.as_str(), "queued" | "accepted"))
        {
            return Err(Invalid);
        }
        if let Outcome::ReceiptAck { message_id, status } = &reply.outcome {
            if !matches!(&request, Request::Receipt { message_id: expected_id, status: expected_status, .. }
                if expected_id == message_id && expected_status == status)
            {
                return Err(Invalid);
            }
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
    serde_json::from_str(&text(ws).await?).map_err(|_| Invalid)
}

async fn text(ws: &mut MeshStream) -> Result<tokio_tungstenite::tungstenite::Utf8Bytes, Invalid> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(text))) => return Ok(text),
            Some(Ok(Message::Ping(_))) => ws.flush().await.map_err(|_| Invalid)?,
            Some(Ok(Message::Pong(_))) => {}
            _ => return Err(Invalid),
        }
    }
}
