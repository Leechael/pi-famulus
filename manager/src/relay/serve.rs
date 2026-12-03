use super::admission::{Principal, Roots};
use super::manifest;
use super::store::{
    recipient_receipt::Route,
    sqlite::{
        relay_connect::{Faults, RelayStore},
        SqliteStore,
    },
    ConnectionId, ConnectionLease, MessageStatus, Outbound, OutboundToken, Store, StoreError,
};
use super::wire::{self, Hello, Outcome, Ready, Reply, Request};
use crate::clock::Clock;
use crate::intercom::mesh::handshake::{rpk_server_config, MeshStream, PreWebSocket, RelayTls};
use futures_util::{FutureExt, SinkExt, StreamExt};
use rustls::{sign::CertifiedKey, ServerConfig};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as SyncMutex, Weak};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::sync::{oneshot, watch, Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{timeout_at, Instant};
use tokio_tungstenite::tungstenite::Message;

const HANDSHAKE_TIME: Duration = Duration::from_secs(15);
const WRITE_TIME: Duration = Duration::from_secs(10);
const PING_TIME: Duration = Duration::from_secs(20);
const LIVENESS_TIME: Duration = Duration::from_secs(60);
const CLEANUP_TIME: Duration = Duration::from_secs(2);
const HANDSHAKE_LIMIT: usize = 64;
const ADMITTED_LIMIT: usize = 128;
const POLL_TIME: Duration = Duration::from_millis(250);
const RPC_TIME: Duration = Duration::from_secs(15);
const MAINTENANCE_TIME: Duration = Duration::from_secs(1);
const PUSH_BUDGET_MIB: usize = 64;
const RECEIPT_BUDGET_MIB: usize = 4;
// Opaque Store row + encoded projection + staging in the single WS writer.
const PUSH_SLOT_MIB: u32 = 3;

/// Milestones describe transport and Store work, never application delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    TlsProof,
    MemberVerified,
    ConnectWaiting,
    ConnectCommitted,
    ReadyQueued,
    ReadyWritten,
    ActorPublished,
    ConnectionEnded,
}

#[cfg(test)]
type GateBarrier = (oneshot::Sender<()>, oneshot::Receiver<bool>);

#[cfg(test)]
#[derive(Default)]
pub(crate) struct Gate(SyncMutex<Option<GateBarrier>>);

#[cfg(test)]
impl Gate {
    pub(crate) fn arm(&self) -> (oneshot::Receiver<()>, oneshot::Sender<bool>) {
        let (arrived, waiting) = oneshot::channel();
        let (release, released) = oneshot::channel();
        assert!(self.0.lock().unwrap().replace((arrived, released)).is_none());
        (waiting, release)
    }

    async fn pass(&self) -> bool {
        let barrier = self.0.lock().unwrap().take();
        if let Some((arrived, release)) = barrier {
            let _ = arrived.send(());
            return release.await.unwrap_or(false);
        }
        true
    }
}

pub(super) struct Observer {
    pub(super) events: mpsc::Sender<Phase>,
    pub(super) faults: Arc<Faults>,
    #[cfg(test)]
    pub(super) request_gate: Arc<Gate>,
    #[cfg(test)]
    pub(super) write_gate: Arc<Gate>,
}

impl Observer {
    fn emit(&self, phase: Phase) {
        let _ = self.events.try_send(phase);
    }
}

type PrincipalKey = (String, String);

struct ActorSlot {
    id: ConnectionId,
    retire: watch::Sender<bool>,
    capacity: OwnedSemaphorePermit,
}

type PrincipalSlot = Mutex<Option<ActorSlot>>;

struct Relay {
    roots: Roots,
    tls: Arc<ServerConfig>,
    store: RelayStore,
    clock: Clock,
    seen_time: AtomicU64,
    observer: Observer,
    admitted: Arc<Semaphore>,
    delivery_budget: Semaphore,
    receipt_budget: Semaphore,
    // The registry lock only finds/inserts per-principal slots.
    actors: SyncMutex<HashMap<PrincipalKey, Weak<PrincipalSlot>>>,
}

pub(super) async fn run(
    listener: TcpListener,
    identity: Arc<CertifiedKey>,
    roots: Vec<Vec<u8>>,
    store: SqliteStore,
    clock: Clock,
    observer: Observer,
    mut stop: oneshot::Receiver<()>,
) -> std::io::Result<()> {
    let relay = Arc::new(Relay {
        roots: Roots::new(roots).map_err(|_| std::io::Error::other("invalid relay trust roots"))?,
        tls: rpk_server_config(identity)
            .map_err(|_| std::io::Error::other("invalid relay identity"))?,
        store: RelayStore::new(store, observer.faults.clone()),
        clock,
        seen_time: AtomicU64::new(0),
        observer,
        admitted: Arc::new(Semaphore::new(ADMITTED_LIMIT)),
        delivery_budget: Semaphore::new(PUSH_BUDGET_MIB - RECEIPT_BUDGET_MIB),
        receipt_budget: Semaphore::new(RECEIPT_BUDGET_MIB),
        actors: SyncMutex::new(HashMap::new()),
    });
    let handshakes = Arc::new(Semaphore::new(HANDSHAKE_LIMIT));
    let (shutdown, _) = watch::channel(None);
    let mut tasks = JoinSet::new();
    {
        let relay = relay.clone();
        let mut stopping = shutdown.subscribe();
        tasks.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = stopping.changed() => return,
                    _ = tokio::time::sleep(MAINTENANCE_TIME) => {},
                }
                tokio::select! {
                    biased;
                    _ = stopping.changed() => return,
                    _ = relay.store.sqlite().maintain() => {}
                }
            }
        });
    }
    let result = loop {
        tokio::select! {
            biased;
            _ = &mut stop => break Ok(()),
            ended = tasks.join_next(), if !tasks.is_empty() => {
                if ended.is_some_and(|result| result.is_err()) {
                    break Err(std::io::Error::other("relay actor failed"));
                }
            }
            socket = listener.accept() => match socket {
                Ok((tcp, _)) => {
                    if let Ok(permit) = handshakes.clone().try_acquire_owned() {
                        let relay = relay.clone();
                        let shutdown = shutdown.subscribe();
                        tasks.spawn(async move {
                            relay.connection(tcp, permit, shutdown).await;
                            relay.observer.emit(Phase::ConnectionEnded);
                        });
                    }
                }
                Err(error) => break Err(error),
            },
        }
    };
    drop(listener);
    let deadline = Instant::now() + CLEANUP_TIME;
    shutdown.send_replace(Some(deadline));
    if timeout_at(deadline, async {
        while tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tasks.shutdown().await;
    }
    result
}

impl Relay {
    fn now(&self) -> u64 {
        let now = self.clock.now_ms();
        now.max(self.seen_time.fetch_max(now, Ordering::Relaxed))
    }

    fn principal_slot(&self, key: PrincipalKey) -> Arc<PrincipalSlot> {
        let mut slots = self.actors.lock().expect("relay registry poisoned");
        slots.retain(|_, slot| slot.strong_count() != 0);
        if let Some(existing) = slots.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        let slot = Arc::new(Mutex::new(None));
        slots.insert(key, Arc::downgrade(&slot));
        slot
    }

    async fn connection(
        &self,
        tcp: TcpStream,
        handshake: OwnedSemaphorePermit,
        mut shutdown: watch::Receiver<Option<Instant>>,
    ) {
        let deadline = Instant::now() + HANDSHAKE_TIME;
        let (mut socket, principal) = tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            result = timeout_at(deadline, self.admission(tcp, deadline)) => match result {
                Ok(Some(admission)) => admission,
                _ => return,
            },
        };
        let slot = self.principal_slot(principal.key());
        let mut actor = tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            _ = socket.early_input() => {
                let _ = timeout_at(deadline, socket.send(wire::protocol_close())).await;
                return;
            }
            result = timeout_at(deadline, slot.lock()) => match result {
                Ok(actor) => actor,
                Err(_) => return,
            },
        };
        let new_capacity = if actor.is_some() {
            None // Replacements reuse the incumbent's slot even at capacity.
        } else {
            let Ok(capacity) = self.admitted.clone().try_acquire_owned() else {
                return;
            };
            Some(capacity)
        };
        let id = ConnectionId(uuid::Uuid::new_v4().to_string());
        let (prepared, mut grant) = oneshot::channel();
        let connect = self
            .store
            .connect(principal.into(), id.clone(), prepared, deadline);
        tokio::pin!(connect);
        self.observer.emit(Phase::ConnectWaiting);
        let commit = tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            _ = tokio::time::sleep_until(deadline) => return,
            _ = socket.early_input() => {
                // Drop prepared Store and principal-slot ownership before a
                // peer can stall the close write.
                drop(grant);
                drop(actor);
                let _ = timeout_at(deadline, socket.send(wire::protocol_close())).await;
                return;
            }
            grant = &mut grant => match grant {
                Ok(commit) => commit,
                Err(_) => return,
            },
            _ = &mut connect => return,
        };
        if commit.send(()).is_err() {
            return;
        }
        let outcome = tokio::select! {
            biased;
            _ = shutdown.changed() => None,
            result = timeout_at(deadline, &mut connect) => result.ok(),
        };
        let lease = match outcome {
            Some(Ok(lease)) => lease,
            Some(Err(_)) => return,
            None => {
                // The worker may already have committed. Its abandoned
                // result is fenced/disconnected; never advertise the old lease.
                actor.take();
                return;
            }
        };
        self.observer.emit(Phase::ConnectCommitted);
        let expires = lease.credential().not_after_ms;
        let ready = tokio::select! {
            biased;
            _ = shutdown.changed() => false,
            _ = self.expire_at(expires) => false,
            ready = self.write_ready(&mut socket, &lease, deadline) => ready,
        };
        if !ready {
            // Commit is irreversible. No publication and no restoration of
            // the stale incumbent; closing its retire sender fences it.
            actor.take();
            drop(actor);
            self.discard_lease(&lease, &shutdown).await;
            return;
        }
        let (retire, mut retired) = watch::channel(false);
        let capacity = if let Some(old) = actor.take() {
            old.retire.send_replace(true);
            old.capacity
        } else {
            new_capacity.expect("new principal owns capacity")
        };
        *actor = Some(ActorSlot {
            id: id.clone(),
            retire,
            capacity,
        });
        drop(actor);
        self.observer.emit(Phase::ActorPublished);
        drop(handshake);
        let socket = socket.into_established().await;
        let request_retired = retired.clone();
        tokio::select! {
            biased;
            _ = shutdown.changed() => {},
            _ = retired.changed() => {},
            _ = self.expire_at(expires) => {},
            _ = self.requests(socket, &lease, &slot, &id, request_retired) => {},
        }
        self.disconnect(&slot, id, lease, shutdown).await;
    }

    async fn admission(
        &self,
        tcp: TcpStream,
        deadline: Instant,
    ) -> Option<(PreWebSocket, Principal)> {
        let tls = RelayTls::accept(tcp, self.tls.clone(), deadline)
            .await
            .ok()?;
        self.observer.emit(Phase::TlsProof);
        let spki = tls.peer_spki().to_vec();
        let mut socket = tls.upgrade(deadline).await.ok()?;
        let frame = socket.next().await.ok()?;
        if socket.early_input().now_or_never().is_some() {
            let _ = socket.send(wire::protocol_close()).await;
            return None;
        }
        let principal =
            Hello::decode(frame).and_then(|hello| self.roots.admit(hello, &spki, self.now()).ok());
        let Some(principal) = principal else {
            let _ = socket.send(wire::unauthenticated_close()).await;
            return None;
        };
        self.observer.emit(Phase::MemberVerified);
        Some((socket, principal))
    }

    async fn disconnect(
        &self,
        slot: &PrincipalSlot,
        id: ConnectionId,
        lease: ConnectionLease,
        mut shutdown: watch::Receiver<Option<Instant>>,
    ) {
        let shutdown_deadline = *shutdown.borrow();
        let actor = if let Some(by) = shutdown_deadline {
            timeout_at(by, slot.lock()).await.ok()
        } else {
            tokio::select! {
                actor = slot.lock() => Some(actor),
                _ = shutdown.changed() => {
                    let by = shutdown.borrow().unwrap_or_else(|| Instant::now() + CLEANUP_TIME);
                    timeout_at(by, slot.lock()).await.ok()
                }
            }
        };
        if let Some(mut actor) = actor {
            if actor.as_ref().is_some_and(|actor| actor.id == id) {
                actor.take();
            }
        }
        // The generation and nonce fence make this safe after a replacement.
        // Never let principal-slot contention suppress durable cleanup.
        self.discard_lease(&lease, &shutdown).await;
    }

    async fn discard_lease(
        &self,
        lease: &ConnectionLease,
        shutdown: &watch::Receiver<Option<Instant>>,
    ) {
        let shutdown_deadline = *shutdown.borrow();
        if let Some(by) = shutdown_deadline {
            let _ = timeout_at(by, self.store.disconnect(lease, CLEANUP_TIME)).await;
        } else {
            let _ = self.store.disconnect(lease, CLEANUP_TIME).await;
        }
    }

    async fn expire_at(&self, expires: u64) {
        loop {
            let left = expires.saturating_sub(self.now());
            if left == 0 {
                return;
            }
            self.clock
                .sleep(
                    "relay-credential",
                    Duration::from_millis(left).min(PING_TIME),
                )
                .await;
        }
    }

    async fn write_ready(
        &self,
        socket: &mut PreWebSocket,
        lease: &ConnectionLease,
        deadline: Instant,
    ) -> bool {
        let deadline = deadline.min(Instant::now() + WRITE_TIME);
        if Instant::now() >= deadline {
            return false;
        }
        if socket.early_input().now_or_never().is_some() {
            let _ = timeout_at(deadline, socket.send(wire::protocol_close())).await;
            return false;
        }
        // One staged control frame and a single FIFO writer in this actor.
        let ready = Ready::frame(lease);
        self.observer.emit(Phase::ReadyQueued);
        if !matches!(
            timeout_at(deadline, async {
                if !self.observer.faults.ready_write.pass().await {
                    return Err(crate::intercom::mesh::handshake::HandshakeError::Io);
                }
                socket.send(ready).await
            })
            .await,
            Ok(Ok(()))
        ) {
            return false;
        }
        self.observer.emit(Phase::ReadyWritten);
        true
    }

    async fn requests(
        &self,
        mut socket: MeshStream,
        lease: &ConnectionLease,
        slot: &PrincipalSlot,
        generation: &ConnectionId,
        mut retired: watch::Receiver<bool>,
    ) {
        let mut poll_at = Instant::now() + POLL_TIME;
        let expires = lease.credential().not_after_ms;
        let mut ping_at = Instant::now() + PING_TIME;
        let mut live_until = Instant::now() + LIVENESS_TIME;
        let mut ping_seq = 0_u64;
        loop {
            let frame = tokio::select! {
                biased;
                _ = tokio::time::sleep_until(live_until) => return,
                _ = tokio::time::sleep_until(ping_at) => {
                    ping_seq += 1;
                    ping_at = Instant::now() + PING_TIME;
                    if !write(&mut socket, Message::Ping(ping_seq.to_be_bytes().to_vec().into())).await {
                        return;
                    }
                    continue;
                }
                _ = tokio::time::sleep_until(poll_at) => {
                    if !self.push_outbound(&mut socket, lease, slot, generation, &mut retired).await {
                        return;
                    }
                    poll_at = Instant::now() + POLL_TIME;
                    continue;
                }
                frame = socket.next() => frame,
            };
            if self.now() >= expires {
                return;
            }
            match frame {
                Some(Ok(Message::Pong(bytes)))
                    if bytes.as_ref() == ping_seq.to_be_bytes() && ping_seq != 0 =>
                {
                    live_until = Instant::now() + LIVENESS_TIME;
                }
                Some(Ok(Message::Pong(_))) => {}
                Some(Ok(Message::Ping(_))) => {
                    if !matches!(
                        timeout_at(Instant::now() + WRITE_TIME, socket.flush()).await,
                        Ok(Ok(()))
                    ) {
                        return;
                    }
                }
                Some(Ok(Message::Close(_))) => {
                    let _ = timeout_at(Instant::now() + WRITE_TIME, socket.flush()).await;
                    return;
                }
                Some(Ok(text @ Message::Text(_))) => {
                    let Some(request) = Request::decode(text) else {
                        let _ = write(&mut socket, wire::protocol_close()).await;
                        return;
                    };
                    let id = request.id().to_owned();
                    #[cfg(test)]
                    if !self.observer.request_gate.pass().await {
                        return;
                    }
                    // Timeout/cancellation may race a commit. Close instead of
                    // reporting a rejection we cannot prove.
                    let mut initial_receipt = None;
                    let Ok(Some(outcome)) = tokio::time::timeout(
                        RPC_TIME,
                        self.dispatch(request, lease, &mut initial_receipt),
                    )
                    .await
                    else {
                        return;
                    };
                    let Some(reply) = wire::frame(&Reply {
                        id: &id,
                        rpc_reply: true,
                        outcome,
                    })
                    .or_else(|| {
                        wire::frame(&Reply {
                            id: &id,
                            rpc_reply: true,
                            outcome: wire::error(StoreError::ListOverflow, "")
                                .expect("correlatable"),
                        })
                    }) else {
                        return;
                    };
                    if !self.generation_current(slot, generation).await
                        || self.now() >= expires
                        || !self.established_write(&mut socket, reply, &mut retired).await
                    {
                        return;
                    }
                    if let Some(token) = initial_receipt {
                        // Only the actual initial event reserved by a fresh send
                        // is covered by its admission reply. Dedup cannot confirm backfill.
                        if !self.confirm(lease, token).await {
                            return;
                        }
                    }
                }
                Some(Ok(Message::Binary(_) | Message::Frame(_))) => {
                    let _ = write(&mut socket, wire::protocol_close()).await;
                    return;
                }
                _ => return,
            }
        }
    }
    async fn push_outbound(
        &self,
        socket: &mut MeshStream,
        lease: &ConnectionLease,
        slot: &PrincipalSlot,
        generation: &ConnectionId,
        retired: &mut watch::Receiver<bool>,
    ) -> bool {
        // Receipt-only claim first: dense delivery streams never consume its
        // allowance or jump ahead of the oldest eligible receipt.
        self.push_one(socket, lease, slot, generation, retired, true).await
            && self.push_one(socket, lease, slot, generation, retired, false).await
    }

    async fn push_one(
        &self,
        socket: &mut MeshStream,
        lease: &ConnectionLease,
        slot: &PrincipalSlot,
        generation: &ConnectionId,
        retired: &mut watch::Receiver<bool>,
        receipt: bool,
    ) -> bool {
        // Reserve staging before claiming; no queue or socket wait in SQLite.
        let capacity = if receipt {
            self.receipt_budget.try_acquire()
        } else {
            self.delivery_budget.try_acquire_many(PUSH_SLOT_MIB)
        };
        let Ok(_capacity) = capacity else { return true };
        let claim = async {
            if receipt {
                self.store.claim_receipt(lease).await
            } else {
                self.store.claim_delivery(lease).await
            }
        };
        let (push, token, deadline) = match tokio::time::timeout(RPC_TIME, claim).await {
            Ok(Ok(Some(Outbound::Delivery(attempt)))) => (
                wire::Push::from(&attempt),
                attempt.token,
                attempt.dispatch_deadline_ms,
            ),
            Ok(Ok(Some(Outbound::Receipt(attempt)))) => {
                let Ok(push) = wire::Push::try_from(&attempt) else {
                    return false;
                };
                (push, attempt.token, u64::MAX)
            }
            Ok(Ok(None)) | Ok(Err(StoreError::Busy)) => return true,
            _ => return false,
        };
        let Some(frame) = wire::frame(&push) else {
            return false;
        };
        drop(push);
        if !matches!(
            tokio::time::timeout(RPC_TIME, self.store.authorize_outbound(lease, &token)).await,
            Ok(Ok(true))
        ) || !self.generation_current(slot, generation).await
            || self.now() >= deadline.min(lease.credential().not_after_ms)
            || !self.established_write(socket, frame, retired).await
        {
            // Fenced disconnect clears any still-owned claim; a replacement
            // that already won does its own cleanup at connect.
            return false;
        }
        self.confirm(lease, token).await
    }

    async fn generation_current(
        &self,
        slot: &PrincipalSlot,
        generation: &ConnectionId,
    ) -> bool {
        slot.lock()
            .await
            .as_ref()
            .is_some_and(|actor| &actor.id == generation)
    }

    async fn established_write(
        &self,
        socket: &mut MeshStream,
        frame: Message,
        retired: &mut watch::Receiver<bool>,
    ) -> bool {
        tokio::select! {
            biased;
            _ = retired.changed() => false,
            result = async {
                #[cfg(test)]
                if !self.observer.write_gate.pass().await {
                    return false;
                }
                write(socket, frame).await
            } => result,
        }
    }

    async fn confirm(&self, lease: &ConnectionLease, token: OutboundToken) -> bool {
        matches!(
            tokio::time::timeout(RPC_TIME, self.store.sqlite().confirm_outbound(lease, token))
                .await,
            Ok(Ok(()))
        )
    }

    async fn dispatch(
        &self,
        request: Request,
        lease: &ConnectionLease,
        initial_receipt: &mut Option<OutboundToken>,
    ) -> Option<Outcome> {
        let now = self.now();
        let root = self.roots.get(lease.tenant_id())?;
        let store = self.store.sqlite();
        match request {
            Request::List { .. } => match store.list_sessions(lease).await {
                Ok(snapshot) => Some(Outcome::List {
                    manifests: wire::list(snapshot),
                }),
                Err(err) => wire::error(err, "invalid list request"),
            },
            Request::Snapshot {
                member, manifest, ..
            } => {
                const INVALID: &str = "invalid snapshot request";
                let verified = manifest::strict_base64(&manifest).and_then(|doc| {
                    manifest::verify(root, doc, manifest::strict_base64(&member)?, now)
                });
                let Ok(verified) = verified else {
                    return wire::error(StoreError::InvalidInput, INVALID);
                };
                if verified.evidence.owner_device_id != lease.device_id()
                    || &verified.evidence.signer_credential != lease.credential()
                {
                    return wire::error(StoreError::InvalidInput, INVALID);
                }
                match store.replace_sessions(lease, verified.into()).await {
                    Ok(result) => Some(Outcome::Snapshot {
                        applied: result.applied,
                        conflicts: result.conflicts,
                    }),
                    Err(err) => wire::error(err, INVALID),
                }
            }
            Request::Receipt {
                origin_device_id,
                message_id,
                status,
                proof,
                ..
            } => {
                const INVALID: &str = "invalid receipt";
                let route = Route {
                    origin_device_id,
                    message_id: message_id.clone(),
                };
                if !route.valid() {
                    return wire::error(StoreError::NotFound, INVALID);
                }
                // Role-scoped lookup first: a bystander learns nothing about
                // proof correctness or even whether the message exists.
                let candidate = match self.store.receipt_candidate(lease, route).await {
                    Ok(candidate) => candidate,
                    Err(err) => return wire::error(err, INVALID),
                };
                let receipt = match candidate.verify(root, &status, &proof, self.now()) {
                    Ok(receipt) => receipt,
                    Err(err) => return wire::error(err, INVALID),
                };
                match store.acknowledge(lease, receipt).await {
                    Ok(()) => Some(Outcome::ReceiptAck { message_id, status }),
                    Err(err) => wire::error(err, INVALID),
                }
            }
            Request::PlaintextEndpointSubmit { submission, .. } => {
                const INVALID: &str = "invalid plaintext endpoint submission";
                let Ok(verified) = submission.verify(root, now) else {
                    return wire::error(StoreError::InvalidInput, INVALID);
                };
                let message_id = verified.route().message_id.clone();
                match store.submit_endpoint(lease, verified).await {
                    Ok(deduplicated) => Some(Outcome::EndpointQueued { message_id, deduplicated }),
                    Err(err) => wire::error(err, INVALID),
                }
            }
            Request::EndpointClaim { .. } => match store.claim_endpoint(lease).await {
                Ok(item) => Some(Outcome::EndpointClaimed { item: item.map(Box::new) }),
                Err(err) => wire::error(err, "invalid endpoint claim"),
            },
            Request::EndpointFinish { claim, receipt, unknown, .. } =>
                match store.finish_endpoint(lease, claim, receipt, unknown, root.to_vec()).await {
                    Ok(()) => Some(Outcome::EndpointFinished {}),
                    Err(err) => wire::error(err, "invalid endpoint finish"),
                },
            Request::EndpointStatus { message_id, .. } =>
                match store.endpoint_status(lease, message_id).await {
                    Ok((live, receipt, unknown)) => Some(Outcome::EndpointState { live, receipt, unknown }),
                    Err(err) => wire::error(err, "invalid endpoint status"),
                },
            Request::Send { submission, .. } => {
                const INVALID: &str = "invalid message request";
                let Ok(message) = submission.verify(root, lease, now) else {
                    return wire::error(StoreError::InvalidInput, INVALID);
                };
                match store.submit(lease, message).await {
                    Ok(result) => {
                        *initial_receipt = result.initial_receipt_token;
                        Some(Outcome::Accepted {
                            message_id: result.message_id,
                            // Only admission is asserted here, never settlement.
                            status: if result.status == MessageStatus::Queued {
                                "queued"
                            } else {
                                "accepted"
                            }
                            .into(),
                            deduplicated: result.deduplicated,
                        })
                    }
                    Err(err) => wire::error(err, INVALID),
                }
            }
        }
    }
}

async fn write(socket: &mut MeshStream, frame: Message) -> bool {
    matches!(
        timeout_at(Instant::now() + WRITE_TIME, socket.send(frame)).await,
        Ok(Ok(()))
    )
}
