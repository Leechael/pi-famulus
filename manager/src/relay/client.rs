//! Sequential, generation-owned pinned relay transport.
#[cfg(test)]
use super::{
    directory::Target,
    store::recipient_receipt::Binding,
    submission::{self, Routing, Submission},
    wire::Deliver,
};
use super::{
    manifest::{self, Invalid},
    wire::{self, Outcome, Push, Request, VERSION},
};
use crate::intercom::mesh::{
    handshake::{base64_encode, dial_pinned_relay_with_kx, HandshakeError, MeshStream},
    identity::{self, DeviceIdentity},
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
#[cfg(test)]
use std::net::SocketAddr;
use std::{collections::VecDeque, time::Duration};
use tokio::{
    net::TcpStream,
    time::{timeout_at, Instant},
};
use tokio_tungstenite::tungstenite::Message;

const PUSH_QUEUE_BYTES: usize = 4 * 1024 * 1024;

type BufferedPush = (Push, usize);

pub(crate) struct Client {
    socket: MeshStream,
    tls_kx: String,
    pushes: VecDeque<BufferedPush>,
    push_bytes: usize,
    // Set before the request write and cleared only by its correlated reply.
    // Cancelling `call` therefore poisons this sequential stream.
    in_flight: bool,
    inflight_ping: Option<(u64, Instant)>,
    last_rtt_ms: Option<u64>,
}

#[cfg(test)]
pub(crate) struct ValidatedDelivery {
    pub routing: Routing,
    pub origin: String,
    pub member: Vec<u8>,
    pub dispatch_deadline_ms: u64,
    pub opaque: Vec<u8>,
    pub fixture_bytes: Vec<u8>,
}

#[cfg(test)]
impl ValidatedDelivery {
    pub(crate) fn binding(&self, root: &[u8]) -> Binding {
        Binding {
            root: identity::fingerprint(root),
            origin_device_id: self.origin.clone(),
            recipient_device_id: self.routing.expected_recipient_device_id.clone(),
            to_session: self.routing.to_session.clone(),
            message_id: self.routing.message_id.clone(),
            envelope_commitment: manifest::digest(&self.opaque),
        }
    }

    pub(crate) fn verify(
        delivery: Deliver,
        root: &[u8],
        recipient: &DeviceIdentity,
        session: &str,
        now: u64,
    ) -> Result<Self, Invalid> {
        let member = manifest::member(root, manifest::strict_base64(&delivery.member)?, now)?;
        let opaque = manifest::strict_base64(&delivery.opaque)?;
        let (signed, fixture_bytes) = submission::open(root, &member, &opaque, now)?;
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

#[derive(Clone, Copy)]
pub(crate) enum DialError {
    Transport,
    Pin,
    Admission,
}

#[derive(Clone, Debug)]
pub(crate) enum OnboardingError {
    Transport,
    Pin,
    RootOffline,
    Refused(#[allow(dead_code)] String),
}

impl Client {
    #[cfg(test)]
    pub(crate) async fn connect(
        addr: SocketAddr,
        pin: [u8; 32],
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
    ) -> Result<Self, Invalid> {
        let url = reqwest::Url::parse(&format!("wss://{addr}/relay/v1")).map_err(|_| Invalid)?;
        Self::dial(&url, pin, root, device, credential)
            .await
            .map_err(|_| Invalid)
    }

    #[allow(dead_code)]
    pub(crate) async fn dial(
        url: &reqwest::Url,
        pin: [u8; 32],
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
    ) -> Result<Self, DialError> {
        Self::dial_with_authority(url, pin, root, device, credential, false).await
    }

    pub(crate) fn tls_kx(&self) -> &str {
        &self.tls_kx
    }

    pub(crate) async fn dial_with_authority(
        url: &reqwest::Url,
        pin: [u8; 32],
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
        authority: bool,
    ) -> Result<Self, DialError> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let authority_host = url
            .as_str()
            .strip_prefix("wss://")
            .and_then(|s| s.strip_suffix(url.path()))
            .ok_or(DialError::Transport)?;
        timeout_at(deadline, async {
            let host = url.host_str().ok_or(DialError::Transport)?.trim_matches(['[', ']']);
            let port = url.port_or_known_default().ok_or(DialError::Transport)?;
            let tcp = TcpStream::connect((host, port)).await.map_err(|_| DialError::Transport)?;
            let (mut ws, tls_kx) = dial_pinned_relay_with_kx(tcp, device, pin, authority_host, deadline).await.map_err(|err| {
                if matches!(err, HandshakeError::UnexpectedPeer) { DialError::Pin } else { DialError::Transport }
            })?;
            let root = identity::fingerprint(root);
            ws.send(wire::frame(&serde_json::json!({
                "type": "relay_hello",
                "v": VERSION,
                "root": root,
                "member": base64_encode(credential),
                "authority": authority,
            })).ok_or(DialError::Admission)?).await.map_err(|_| DialError::Transport)?;
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Ready { #[serde(rename = "type")] kind: String, v: u8, root: String, device: String }
            let Ready { kind, v, root: admitted_root, device: admitted_device } = read(&mut ws).await.map_err(|_| DialError::Admission)?;
            if kind != "relay_ready" || v != VERSION || admitted_root != root || admitted_device != identity::fingerprint(device.spki()) { return Err(DialError::Admission); }
            Ok(Self {
                socket: ws,
                tls_kx,
                pushes: VecDeque::new(),
                push_bytes: 0,
                in_flight: false,
                inflight_ping: None,
                last_rtt_ms: None,
            })
        }).await.map_err(|_| DialError::Transport)?
    }

    pub(crate) async fn request_credential(
        url: &reqwest::Url,
        pin: [u8; 32],
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
        presentation_kind: &str,
    ) -> Result<Vec<u8>, OnboardingError> {
        let deadline = Instant::now() + Duration::from_secs(12);
        let authority_host = url
            .as_str()
            .strip_prefix("wss://")
            .and_then(|s| s.strip_suffix(url.path()))
            .ok_or(OnboardingError::Transport)?;
        timeout_at(deadline, async {
            let host = url.host_str().ok_or(OnboardingError::Transport)?.trim_matches(['[', ']']);
            let port = url.port_or_known_default().ok_or(OnboardingError::Transport)?;
            let tcp = TcpStream::connect((host, port)).await.map_err(|_| OnboardingError::Transport)?;
            let (mut ws, _tls_kx) = dial_pinned_relay_with_kx(tcp, device, pin, authority_host, deadline).await.map_err(|err| {
                if matches!(err, HandshakeError::UnexpectedPeer) { OnboardingError::Pin } else { OnboardingError::Transport }
            })?;
            let root_fp = identity::fingerprint(root);
            ws.send(wire::frame(&serde_json::json!({
                "type": "relay_hello",
                "v": VERSION,
                "root": root_fp,
                "member": base64_encode(credential),
                "presentation_kind": presentation_kind,
            })).ok_or(OnboardingError::Transport)?).await.map_err(|_| OnboardingError::Transport)?;
            #[derive(Deserialize)]
            #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
            enum CredentialReply {
                RelayCredential { v: u8, member: String },
                RelayError { #[allow(dead_code)] v: u8, code: String, message: String },
            }
            match read::<CredentialReply>(&mut ws).await.map_err(|_| OnboardingError::Transport)? {
                CredentialReply::RelayCredential { v, member } if v == VERSION => {
                    manifest::strict_base64(&member).map_err(|_| OnboardingError::Refused("invalid credential encoding".into()))
                }
                CredentialReply::RelayError { code, .. } if code == "root_offline" => Err(OnboardingError::RootOffline),
                CredentialReply::RelayError { message, .. } => Err(OnboardingError::Refused(message)),
                _ => Err(OnboardingError::Transport),
            }
        }).await.map_err(|_| OnboardingError::Transport)?
    }

    pub(crate) async fn send_ping(&mut self, seq: u64) -> Result<(), Invalid> {
        if self.in_flight {
            return Ok(());
        }
        self.inflight_ping = Some((seq, Instant::now()));
        self.socket
            .send(Message::Ping(seq.to_be_bytes().to_vec().into()))
            .await
            .map_err(|_| Invalid)
    }

    pub(crate) fn take_rtt_ms(&mut self) -> Option<u64> {
        self.last_rtt_ms.take()
    }

    fn record_pong(&mut self, payload: &[u8]) {
        if payload.len() != 8 {
            return;
        }
        let Some((seq, sent_at)) = self.inflight_ping else {
            return;
        };
        let mut buf = [0u8; 8];
        buf.copy_from_slice(payload);
        if u64::from_be_bytes(buf) == seq {
            self.last_rtt_ms = Some(sent_at.elapsed().as_millis() as u64);
            self.inflight_ping = None;
        }
    }

    async fn read_frame_text(
        &mut self,
        return_on_pong: bool,
    ) -> Result<Option<tokio_tungstenite::tungstenite::Utf8Bytes>, Invalid> {
        loop {
            match self.socket.next().await {
                Some(Ok(Message::Text(text))) => return Ok(Some(text)),
                Some(Ok(Message::Ping(_))) => self.socket.flush().await.map_err(|_| Invalid)?,
                Some(Ok(Message::Pong(payload))) => {
                    self.record_pong(&payload);
                    if return_on_pong {
                        return Ok(None);
                    }
                }
                _ => return Err(Invalid),
            }
        }
    }

    pub(crate) async fn next_event(&mut self) -> Result<Option<Push>, Invalid> {
        if self.in_flight {
            return Err(Invalid);
        }
        if let Some((push, bytes)) = self.pushes.pop_front() {
            self.push_bytes = self.push_bytes.saturating_sub(bytes);
            return Ok(Some(push));
        }
        let Some(raw) = self.read_frame_text(true).await? else {
            return Ok(None);
        };
        serde_json::from_str(&raw).map(Some).map_err(|_| Invalid)
    }

    #[allow(dead_code)]
    pub(crate) async fn next_push(&mut self) -> Result<Push, Invalid> {
        loop {
            if let Some(push) = self.next_event().await? {
                return Ok(push);
            }
        }
    }

    pub(crate) async fn call(&mut self, request: Request) -> Result<Outcome, Invalid> {
        #[derive(Deserialize)]
        struct Reply {
            id: String,
            rpc_reply: bool,
            #[serde(flatten)]
            outcome: Outcome,
        }
        if self.in_flight {
            return Err(Invalid);
        }
        let frame = wire::frame(&request).ok_or(Invalid)?;
        self.in_flight = true;
        self.socket.send(frame).await.map_err(|_| Invalid)?;
        let reply: Reply = loop {
            let raw = self.read_frame_text(false).await?.ok_or(Invalid)?;
            if let Ok(reply) = serde_json::from_str::<Reply>(&raw) {
                break reply;
            }
            let bytes = raw.len();
            if self.push_bytes.saturating_add(bytes) > PUSH_QUEUE_BYTES {
                return Err(Invalid);
            }
            let push = serde_json::from_str(&raw).map_err(|_| Invalid)?;
            self.pushes.push_back((push, bytes));
            self.push_bytes += bytes;
        };
        let expected = matches!(
            (&request, &reply.outcome),
            (Request::List { .. }, Outcome::List { .. })
                | (Request::Snapshot { .. }, Outcome::Snapshot { .. })
                | (Request::Send { .. }, Outcome::Accepted { .. })
                | (Request::Receipt { .. }, Outcome::ReceiptAck { .. })
                | (Request::PlaintextEndpointSubmit { .. }, Outcome::EndpointQueued { .. })
                | (Request::EndpointClaim { .. }, Outcome::EndpointClaimed { .. })
                | (Request::EndpointFinish { .. }, Outcome::EndpointFinished {})
                | (Request::EndpointStatus { .. }, Outcome::EndpointState { .. })
        );
        let accepted_error = matches!(&reply.outcome, Outcome::Error { .. })
            && !matches!(&request, Request::EndpointFinish { .. });
        if !reply.rpc_reply
            || reply.id != request.id()
            || !(accepted_error || expected)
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
        self.in_flight = false;
        Ok(reply.outcome)
    }

    #[cfg(test)]
    pub(crate) async fn send(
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
