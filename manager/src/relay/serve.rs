//! External relay listener; the manager never constructs this module.
use super::admission::{Roots, VerifiedAdmission};
use super::manifest;
use super::policy::{
    Action, Authenticator, Authorizer, DeliveryKind, Principal, RelayPolicy, SendMetadata,
    TenantResolver,
};
use super::policy::{EnrolledTenants, InNetwork, MemberAuthenticator};
#[cfg(test)]
use super::store::sqlite::relay_connect::Faults;
use super::store::Policy as StorePolicy;
use super::store::{
    recipient_receipt::Route,
    sqlite::{
        endpoints::ENDPOINT_POLICY_PAGE,
        relay_connect::{DeliveryCandidate, RelayStore, DELIVERY_POLICY_PAGE, RECEIPT_POLICY_PAGE},
        SqliteStore,
    },
    ConnectionId, ConnectionLease, MessageStatus, Outbound, OutboundToken, Store, StoreError,
};
use super::wire::{self, Hello, Outcome, Ready, Reply, Request};
use crate::clock::Clock;
use crate::intercom::mesh::handshake::{
    base64_encode, rpk_server_config, server_plain_websocket_upgrade, MeshStream, PreWebSocket,
    RelayTls,
};
use futures_util::{FutureExt, SinkExt, StreamExt};
use rustls::{sign::CertifiedKey, ServerConfig};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as SyncMutex, Weak};
use std::time::Duration;
use std::{
    future::Future,
    io::{self, Write},
    panic::AssertUnwindSafe,
    path::Path,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch, Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{timeout_at, Instant};
use tokio_tungstenite::tungstenite::Message;

const HANDSHAKE_TIME: Duration = Duration::from_secs(15);
const WRITE_TIME: Duration = Duration::from_secs(10);
const PING_TIME: Duration = Duration::from_secs(20);
const LIVENESS_TIME: Duration = Duration::from_secs(60);
const ACCEPT_RETRY_MIN: Duration = Duration::from_millis(5);
const ACCEPT_RETRY_MAX: Duration = Duration::from_millis(100);
const CLEANUP_TIME: Duration = Duration::from_secs(2);
const ABORT_REAP_TIME: Duration = Duration::from_millis(100);
const HANDSHAKE_LIMIT: usize = 64;
const ADMITTED_LIMIT: usize = 128;
const POLL_TIME: Duration = Duration::from_millis(250);
const DENIED_SCAN_BACKOFF: Duration = Duration::from_secs(1);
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
    #[cfg(test)]
    AcceptRetry,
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
        assert!(self
            .0
            .lock()
            .unwrap()
            .replace((arrived, released))
            .is_none());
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

#[derive(Default)]
pub(super) struct Observer {
    #[cfg(test)]
    pub(super) events: Option<tokio::sync::mpsc::Sender<Phase>>,
    #[cfg(test)]
    pub(super) faults: Arc<Faults>,
    #[cfg(test)]
    pub(super) connect_grant_gate: Arc<Gate>,
    #[cfg(test)]
    pub(super) request_gate: Arc<Gate>,
    #[cfg(test)]
    pub(super) shutdown_gate: Arc<Gate>,
    #[cfg(test)]
    pub(super) write_gate: Arc<Gate>,
    #[cfg(test)]
    pub(super) accept_faults: Option<Mutex<tokio::sync::mpsc::UnboundedReceiver<io::ErrorKind>>>,
}

impl Observer {
    async fn accept(&self, listener: &TcpListener) -> io::Result<TcpStream> {
        #[cfg(test)]
        if let Some(faults) = &self.accept_faults {
            let mut faults = faults.lock().await;
            tokio::select! {
                biased;
                Some(kind) = faults.recv() => return Err(kind.into()),
                socket = listener.accept() => return socket.map(|(tcp, _)| tcp),
            }
        }
        listener.accept().await.map(|(tcp, _)| tcp)
    }

    fn emit(&self, _phase: Phase) {
        #[cfg(test)]
        if let Some(events) = &self.events {
            let _ = events.try_send(_phase);
        }
    }
}

type PrincipalKey = (String, String);

struct DeliveryPolicyScan {
    after: Option<DeliveryCandidate>,
    resume_at: Instant,
}

impl DeliveryPolicyScan {
    fn new() -> Self {
        Self {
            after: None,
            resume_at: Instant::now(),
        }
    }

    fn completed(&mut self) {
        self.after = None;
        self.resume_at = Instant::now() + DENIED_SCAN_BACKOFF;
    }

    fn reset(&mut self) {
        self.after = None;
        self.resume_at = Instant::now();
    }
}

struct ReceiptPolicyScan {
    after_event_id: Option<i64>,
    resume_at: Instant,
}

impl ReceiptPolicyScan {
    fn new() -> Self {
        Self {
            after_event_id: None,
            resume_at: Instant::now(),
        }
    }

    fn completed(&mut self) {
        self.after_event_id = None;
        self.resume_at = Instant::now() + DENIED_SCAN_BACKOFF;
    }

    fn reset(&mut self) {
        self.after_event_id = None;
        self.resume_at = Instant::now();
    }
}

struct ConnectionPushState {
    retired: watch::Receiver<bool>,
    delivery: DeliveryPolicyScan,
    receipt: ReceiptPolicyScan,
}

struct ActorSlot {
    id: ConnectionId,
    retire: watch::Sender<bool>,
    capacity: OwnedSemaphorePermit,
}

type PrincipalSlot = Mutex<Option<ActorSlot>>;

#[derive(Clone, Copy)]
enum AdmissionKind {
    Rpk,
    Proxy,
}

struct Relay<A, Z, T> {
    roots: Roots,
    policy: RelayPolicy<A, Z, T>,
    tls: Arc<ServerConfig>,
    identity: Option<super::config::RelayIdentity>,
    store: RelayStore,
    clock: Clock,
    seen_time: AtomicU64,
    observer: Observer,
    admitted: Arc<Semaphore>,
    delivery_budget: Semaphore,
    receipt_budget: Semaphore,
    plaintext_endpoints: bool,
    handshake_time: Duration,
    // The registry lock only finds/inserts per-principal slots.
    actors: SyncMutex<HashMap<PrincipalKey, Weak<PrincipalSlot>>>,
    authorities: SyncMutex<AuthoritySenderMap>,
    pending_authority:
        SyncMutex<HashMap<String, tokio::sync::oneshot::Sender<Result<String, String>>>>,
}

type AuthoritySenderMap = HashMap<
    (String, String),
    Vec<(
        ConnectionId,
        tokio::sync::mpsc::Sender<wire::AuthorityRequest>,
    )>,
>;

#[derive(Clone, Copy, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub handshakes: usize,
    pub admitted: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            handshakes: HANDSHAKE_LIMIT,
            admitted: ADMITTED_LIMIT,
        }
    }
}

impl Limits {
    pub(super) fn validate(self) -> io::Result<()> {
        if !(1..=HANDSHAKE_LIMIT).contains(&self.handshakes)
            || !(1..=ADMITTED_LIMIT).contains(&self.admitted)
        {
            return Err(io::Error::other("invalid relay connection limits"));
        }
        Ok(())
    }
}

/// Options shared by standalone and embedded relays. Plaintext is opt-in.
#[derive(Clone, Copy, Default)]
pub struct Options {
    pub limits: Limits,
    pub plaintext_endpoints: bool,
    #[cfg(test)]
    pub handshake: Option<Duration>,
}

pub struct RelayServer<A = MemberAuthenticator, Z = InNetwork, T = EnrolledTenants> {
    relay: Arc<Relay<A, Z, T>>,
    limits: Limits,
}

impl<A: Authenticator, Z: Authorizer, T: TenantResolver> RelayServer<A, Z, T> {
    /// Prepare TLS, policy and SQLite (including recovery and exclusive lock)
    /// before the caller binds a listener. Private wrappers use this same core.
    pub async fn prepare(
        identity: &super::config::RelayIdentity,
        trusted_roots: Vec<Vec<u8>>,
        policy: RelayPolicy<A, Z, T>,
        database: &Path,
        options: Options,
    ) -> io::Result<Self> {
        options.limits.validate()?;
        let roots =
            Roots::new(trusted_roots).map_err(|_| io::Error::other("invalid relay trust roots"))?;
        if roots.get(identity.pin()).is_some() {
            return Err(io::Error::other("relay identity cannot be a mesh root"));
        }
        let tls = tls_config(identity.certified_key())?;
        let clock = Clock::default();
        let database = super::config::canonical_sqlite(database)?;
        #[cfg(unix)]
        super::config::secure_sqlite(&database)?;
        let store = SqliteStore::open(database, clock.clone(), StorePolicy::default())
            .await
            .map_err(|_| io::Error::other("cannot open relay database"))?;
        Ok(Self::new(
            tls,
            Some(identity.clone()),
            (roots, policy),
            store,
            clock,
            options,
            Observer::default(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        tls: Arc<ServerConfig>,
        identity: Option<super::config::RelayIdentity>,
        admission: (Roots, RelayPolicy<A, Z, T>),
        store: SqliteStore,
        clock: Clock,
        options: Options,
        observer: Observer,
    ) -> Self {
        let (roots, policy) = admission;
        let Options {
            limits,
            plaintext_endpoints,
            ..
        } = options;
        Self {
            relay: Arc::new(Relay {
                roots,
                policy,
                tls,
                identity,
                store: RelayStore::new(
                    store,
                    #[cfg(test)]
                    observer.faults.clone(),
                ),
                clock,
                seen_time: AtomicU64::new(0),
                observer,
                admitted: Arc::new(Semaphore::new(limits.admitted)),
                delivery_budget: Semaphore::new(PUSH_BUDGET_MIB - RECEIPT_BUDGET_MIB),
                receipt_budget: Semaphore::new(RECEIPT_BUDGET_MIB),
                plaintext_endpoints,
                handshake_time: {
                    #[cfg(test)]
                    {
                        options.handshake.unwrap_or(HANDSHAKE_TIME)
                    }
                    #[cfg(not(test))]
                    {
                        HANDSHAKE_TIME
                    }
                },
                actors: SyncMutex::new(HashMap::new()),
                authorities: SyncMutex::new(HashMap::new()),
                pending_authority: SyncMutex::new(HashMap::new()),
            }),
            limits,
        }
    }

    /// Stops accepting first, then joins the connection and maintenance
    /// tasks and drains the SQLite worker within the shutdown budget.
    pub async fn run(
        self,
        listener: TcpListener,
        stop: impl Future<Output = ()>,
    ) -> io::Result<()> {
        run_listener(
            self.relay,
            listener,
            self.limits.handshakes,
            AdmissionKind::Rpk,
            stop,
        )
        .await
    }

    pub async fn run_proxy(
        self,
        listener: TcpListener,
        stop: impl Future<Output = ()>,
    ) -> io::Result<()> {
        if self.relay.identity.is_none() {
            return Err(io::Error::other(
                "proxy transport requires a relay identity",
            ));
        }
        run_listener(
            self.relay,
            listener,
            self.limits.handshakes,
            AdmissionKind::Proxy,
            stop,
        )
        .await
    }

    pub async fn run_dual(
        self,
        rpk: TcpListener,
        http: TcpListener,
        stop: impl Future<Output = ()>,
    ) -> io::Result<()> {
        if self.relay.identity.is_none() {
            return Err(io::Error::other(
                "proxy transport requires a relay identity",
            ));
        }
        run_dual_listeners(self.relay, rpk, http, self.limits.handshakes, stop).await
    }
}

fn tls_config(identity: Arc<CertifiedKey>) -> io::Result<Arc<ServerConfig>> {
    rpk_server_config(identity).map_err(|_| io::Error::other("invalid relay identity"))
}

#[cfg(any(test, feature = "test-clock"))]
pub(super) async fn run<A: Authenticator, Z: Authorizer, T: TenantResolver>(
    listener: TcpListener,
    identity: Arc<CertifiedKey>,
    admission: (Roots, RelayPolicy<A, Z, T>),
    store: SqliteStore,
    clock: Clock,
    (observer, options): (Observer, Options),
    stop: oneshot::Receiver<()>,
) -> io::Result<()> {
    RelayServer::new(
        tls_config(identity)?,
        None,
        admission,
        store,
        clock,
        options,
        observer,
    )
    .run(listener, async {
        let _ = stop.await;
    })
    .await
}

#[cfg(test)]
pub(super) async fn run_proxy<A: Authenticator, Z: Authorizer, T: TenantResolver>(
    listener: TcpListener,
    identity: super::config::RelayIdentity,
    admission: (Roots, RelayPolicy<A, Z, T>),
    store: SqliteStore,
    clock: Clock,
    (observer, options): (Observer, Options),
    stop: oneshot::Receiver<()>,
) -> io::Result<()> {
    RelayServer::new(
        tls_config(identity.certified_key())?,
        Some(identity),
        admission,
        store,
        clock,
        options,
        observer,
    )
    .run_proxy(listener, async {
        let _ = stop.await;
    })
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_dual<A: Authenticator, Z: Authorizer, T: TenantResolver>(
    rpk: TcpListener,
    http: TcpListener,
    identity: super::config::RelayIdentity,
    admission: (Roots, RelayPolicy<A, Z, T>),
    store: SqliteStore,
    clock: Clock,
    (observer, options): (Observer, Options),
    stop: oneshot::Receiver<()>,
) -> io::Result<()> {
    RelayServer::new(
        tls_config(identity.certified_key())?,
        Some(identity),
        admission,
        store,
        clock,
        options,
        observer,
    )
    .run_dual(rpk, http, async {
        let _ = stop.await;
    })
    .await
}

#[cfg(target_os = "linux")]
pub(super) fn retryable_linux_accept_errno(raw: Option<i32>) -> bool {
    matches!(raw, Some(libc::ENONET | libc::EPERM))
}

fn retryable_accept(error: &io::Error) -> bool {
    use io::ErrorKind::*;
    if matches!(
        error.kind(),
        Interrupted
            | WouldBlock
            | ConnectionAborted
            | ConnectionReset
            | TimedOut
            | OutOfMemory
            | NetworkDown
            | NetworkUnreachable
            | HostUnreachable
            | NotConnected
    ) {
        return true;
    }
    #[cfg(unix)]
    if matches!(
        error.raw_os_error(),
        Some(
            libc::EMFILE
                | libc::ENFILE
                | libc::ENOBUFS
                | libc::ENOMEM
                | libc::EPROTO
                | libc::ENOPROTOOPT
                | libc::EOPNOTSUPP
                | libc::EHOSTDOWN
        )
    ) {
        return true;
    }
    #[cfg(target_os = "linux")]
    if retryable_linux_accept_errno(error.raw_os_error()) {
        return true;
    }
    #[cfg(windows)]
    if matches!(error.raw_os_error(), Some(10024 | 10055)) {
        // WSAEMFILE / WSAENOBUFS
        return true;
    }
    false
}

async fn run_dual_listeners<A: Authenticator, Z: Authorizer, T: TenantResolver>(
    relay: Arc<Relay<A, Z, T>>,
    rpk: TcpListener,
    http: TcpListener,
    handshake_limit: usize,
    stop: impl Future<Output = ()>,
) -> io::Result<()> {
    let (halt, rx) = watch::channel(false);
    let mut rx_http = halt.subscribe();
    let mut rx_rpk = rx;
    let handshakes = Arc::new(Semaphore::new(handshake_limit));
    let left = run_listener_inner(
        relay.clone(),
        rpk,
        handshakes.clone(),
        true,
        AdmissionKind::Rpk,
        async move {
            let _ = rx_rpk.wait_for(|stop| *stop).await;
        },
    );
    let right = run_listener_inner(
        relay,
        http,
        handshakes,
        false,
        AdmissionKind::Proxy,
        async move {
            let _ = rx_http.wait_for(|stop| *stop).await;
        },
    );
    tokio::pin!(left);
    tokio::pin!(right);
    tokio::pin!(stop);
    tokio::select! {
        biased;
        _ = &mut stop => {
            let _ = halt.send(true);
            let (a, b) = tokio::join!(&mut left, &mut right);
            a.and(b)
        }
        r = &mut left => {
            let _ = halt.send(true);
            let _ = right.await;
            r
        }
        r = &mut right => {
            let _ = halt.send(true);
            let _ = left.await;
            r
        }
    }
}

async fn run_listener<A: Authenticator, Z: Authorizer, T: TenantResolver>(
    relay: Arc<Relay<A, Z, T>>,
    listener: TcpListener,
    handshake_limit: usize,
    kind: AdmissionKind,
    stop: impl Future<Output = ()>,
) -> io::Result<()> {
    run_listener_inner(
        relay,
        listener,
        Arc::new(Semaphore::new(handshake_limit)),
        true,
        kind,
        stop,
    )
    .await
}

async fn run_listener_inner<A: Authenticator, Z: Authorizer, T: TenantResolver>(
    relay: Arc<Relay<A, Z, T>>,
    listener: TcpListener,
    handshakes: Arc<Semaphore>,
    maintain: bool,
    kind: AdmissionKind,
    stop: impl Future<Output = ()>,
) -> io::Result<()> {
    tokio::pin!(stop);
    let (shutdown, _) = watch::channel(None);
    let mut tasks = JoinSet::new();
    if maintain {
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
    let mut backoff = ACCEPT_RETRY_MIN;
    let mut next_accept = Instant::now();
    let result = loop {
        tokio::select! {
            biased;
            _ = &mut stop => break Ok(()),
            ended = tasks.join_next(), if !tasks.is_empty() => {
                if ended.is_some_and(|result| result.is_err()) {
                    let _ = writeln!(io::stderr(), "relay task failed");
                }
            }
            socket = async {
                tokio::time::sleep_until(next_accept).await;
                relay.observer.accept(&listener).await
            } => match socket {
                Ok(tcp) => {
                    backoff = ACCEPT_RETRY_MIN;
                    if let Ok(permit) = handshakes.clone().try_acquire_owned() {
                        let relay = relay.clone();
                        let shutdown = shutdown.subscribe();
                        tasks.spawn(async move {
                            Arc::clone(&relay).connection(tcp, permit, shutdown, kind).await;
                            relay.observer.emit(Phase::ConnectionEnded);
                        });
                    }
                }
                Err(error) if retryable_accept(&error) => {
                    if backoff == ACCEPT_RETRY_MIN {
                        let _ = writeln!(io::stderr(), "relay accept temporarily unavailable");
                    }
                    next_accept = Instant::now() + backoff;
                    backoff = (backoff * 2).min(ACCEPT_RETRY_MAX);
                    #[cfg(test)]
                    relay.observer.emit(Phase::AcceptRetry);
                }
                Err(error) => break Err(error),
            },
        }
    };
    drop(listener);
    let deadline = Instant::now() + CLEANUP_TIME;
    #[cfg(test)]
    relay.observer.shutdown_gate.pass().await;
    shutdown.send_replace(Some(deadline));
    if timeout_at(deadline, async {
        while tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tasks.abort_all();
        // Poll canceled handles so their futures drop Store waiters before drain.
        let reap_deadline = Instant::now() + ABORT_REAP_TIME;
        let _ = timeout_at(reap_deadline, async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
    }
    // Blocking SQLite jobs can outlive their aborted async waiters.
    let drain_deadline = Instant::now() + CLEANUP_TIME;
    timeout_at(drain_deadline, relay.store.drain())
        .await
        .map_err(|_| io::Error::other("relay SQLite worker did not stop in time"))?;
    result
}

impl<A: Authenticator, Z: Authorizer, T: TenantResolver> Relay<A, Z, T> {
    fn now(&self) -> u64 {
        let now = self.clock.now_ms();
        now.max(self.seen_time.fetch_max(now, Ordering::Relaxed))
    }

    fn principal_slot(&self, key: PrincipalKey) -> Option<Arc<PrincipalSlot>> {
        let mut slots = self.actors.lock().ok()?;
        slots.retain(|_, slot| slot.strong_count() != 0);
        if let Some(existing) = slots.get(&key).and_then(Weak::upgrade) {
            return Some(existing);
        }
        let slot = Arc::new(Mutex::new(None));
        slots.insert(key, Arc::downgrade(&slot));
        Some(slot)
    }

    async fn connection(
        self: Arc<Self>,
        tcp: TcpStream,
        handshake: OwnedSemaphorePermit,
        mut shutdown: watch::Receiver<Option<Instant>>,
        kind: AdmissionKind,
    ) {
        let deadline = Instant::now() + self.handshake_time;
        if matches!(kind, AdmissionKind::Proxy) {
            self.http_connection(tcp, handshake, shutdown, deadline)
                .await;
            return;
        }
        let (socket, principal, verified, authority) = tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            result = timeout_at(deadline, self.admission(tcp, deadline)) => match result {
                Ok(Some(admission)) => admission,
                _ => return,
            },
        };
        self.finish_admitted(
            socket, principal, verified, authority, handshake, shutdown, deadline,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_admitted(
        &self,
        mut socket: PreWebSocket,
        principal: Principal,
        verified: VerifiedAdmission,
        authority: bool,
        handshake: OwnedSemaphorePermit,
        mut shutdown: watch::Receiver<Option<Instant>>,
        deadline: Instant,
    ) {
        let tenant = principal.store_tenant();
        let Some(slot) = self.principal_slot((tenant.clone(), verified.device().into())) else {
            return;
        };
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
        if !self.policy.active(&principal) {
            return;
        }
        let id = ConnectionId(uuid::Uuid::new_v4().to_string());
        let (prepared, mut grant) = oneshot::channel();
        let connect = self.store.connect(
            verified.into_device(tenant.clone()),
            id.clone(),
            prepared,
            deadline,
        );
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
        #[cfg(test)]
        if !self.observer.connect_grant_gate.pass().await {
            return;
        }
        if !self.policy.active(&principal) || commit.send(()).is_err() {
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
        let ready = AssertUnwindSafe(async {
            self.policy.active(&principal) && tokio::select! {
                biased;
                _ = shutdown.changed() => false,
                _ = self.expire_at(expires) => false,
                ready = self.write_ready(&mut socket, &lease, principal.root(), deadline) => ready,
            }
        }).catch_unwind().await;
        if !matches!(ready, Ok(true)) {
            if ready.is_err() {
                let _ = writeln!(io::stderr(), "relay ready task failed");
            }
            // Commit is irreversible. No publication and no restoration of
            // the stale incumbent; closing its retire sender fences it.
            actor.take();
            drop(actor);
            self.discard_lease(&lease, &shutdown).await;
            return;
        }
        let (retire, mut retired) = watch::channel(false);
        let capacity = match (actor.take(), new_capacity) {
            (Some(old), _) => {
                old.retire.send_replace(true);
                old.capacity
            }
            (None, Some(capacity)) => capacity,
            (None, None) => {
                self.discard_lease(&lease, &shutdown).await;
                return;
            }
        };
        *actor = Some(ActorSlot {
            id: id.clone(),
            retire,
            capacity,
        });
        drop(actor);
        self.observer.emit(Phase::ActorPublished);
        drop(handshake);
        let auth_rx = if authority {
            let (tx, rx) = tokio::sync::mpsc::channel(32);
            self.authorities
                .lock()
                .unwrap()
                .entry((tenant.clone(), principal.root().to_string()))
                .or_default()
                .push((id.clone(), tx));
            Some(rx)
        } else {
            None
        };
        let request_retired = retired.clone();
        let requests = AssertUnwindSafe(async {
            let socket = socket.into_established().await;
            self.requests(
                socket,
                &lease,
                &principal,
                &slot,
                &id,
                request_retired,
                auth_rx,
            )
            .await;
        })
        .catch_unwind();
        tokio::select! {
            biased;
            _ = shutdown.changed() => {},
            _ = retired.changed() => {},
            _ = self.expire_at(expires) => {},
            result = requests => if result.is_err() {
                let _ = writeln!(io::stderr(), "relay connection task failed");
            },
        }
        if authority {
            let mut map = self.authorities.lock().unwrap();
            if let Some(entries) = map.get_mut(&(tenant, principal.root().to_string())) {
                entries.retain(|(conn_id, _)| conn_id != &id);
                if entries.is_empty() {
                    map.remove(&(principal.store_tenant(), principal.root().to_string()));
                }
            }
        }
        self.disconnect(&slot, id, lease, shutdown).await;
    }

    async fn request_authority(
        &self,
        store_tenant: &str,
        root: &str,
        kind: &str,
        device_spki: &[u8],
        presentation: &[u8],
    ) -> Result<String, (&'static str, String)> {
        let targets: Vec<tokio::sync::mpsc::Sender<wire::AuthorityRequest>> = {
            let map = self.authorities.lock().unwrap();
            map.get(&(store_tenant.to_string(), root.to_string()))
                .map(|v| v.iter().map(|(_, tx)| tx.clone()).collect())
                .unwrap_or_default()
        };
        if targets.is_empty() {
            return Err((
                "root_offline",
                "mesh root is not currently connected to this relay".into(),
            ));
        }
        let req_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.pending_authority
            .lock()
            .unwrap()
            .insert(req_id.clone(), tx);
        let msg = wire::AuthorityRequest {
            request_id: req_id.clone(),
            kind: kind.to_string(),
            device_spki: crate::intercom::mesh::handshake::base64_encode(device_spki),
            presentation: crate::intercom::mesh::handshake::base64_encode(presentation),
        };
        let mut sent = false;
        for target in targets {
            if target.try_send(msg.clone()).is_ok() {
                sent = true;
                break;
            }
        }
        if !sent {
            self.pending_authority.lock().unwrap().remove(&req_id);
            return Err(("root_offline", "mesh root is busy or unavailable".into()));
        }
        let reply = tokio::time::timeout(Duration::from_secs(10), rx).await;
        self.pending_authority.lock().unwrap().remove(&req_id);
        match reply {
            Ok(Ok(Ok(member_b64))) => Ok(member_b64),
            Ok(Ok(Err(err))) => Err(("refused", err)),
            _ => Err(("root_offline", "mesh root timed out responding".into())),
        }
    }

    async fn handle_restricted_credential(
        &self,
        mut socket: PreWebSocket,
        hello: Hello,
        device_spki: &[u8],
        kind: &str,
        deadline: Instant,
    ) {
        use crate::intercom::mesh::identity::{self, CredentialKind, VerifyError};
        let Some(root_spki) = self.roots.get(&hello.root) else {
            let _ = timeout_at(deadline, socket.send(wire::unauthenticated_close())).await;
            return;
        };
        let Some(tenant) = self.policy.tenant_for_root(&hello.root) else {
            let _ = timeout_at(deadline, socket.send(wire::unauthenticated_close())).await;
            return;
        };
        let Ok(pres_bytes) = manifest::strict_base64(&hello.member) else {
            let _ = timeout_at(deadline, socket.send(wire::unauthenticated_close())).await;
            return;
        };
        let now = self.now();
        let valid_pres = match kind {
            "first" => matches!(
                identity::verify(root_spki, Some(&pres_bytes), device_spki, now),
                Ok(m) if m.kind == CredentialKind::First
            ),
            "renew" => {
                identity::is_member_bundle(&pres_bytes)
                    && (matches!(
                        identity::verify(root_spki, Some(&pres_bytes), device_spki, now),
                        Ok(m) if m.kind == CredentialKind::Member
                    ) || matches!(
                        identity::verify(root_spki, Some(&pres_bytes), device_spki, now),
                        Err(VerifyError::Expired)
                    ))
            }
            _ => false,
        };
        if !valid_pres {
            let _ = timeout_at(deadline, socket.send(wire::unauthenticated_close())).await;
            return;
        }
        let store_tenant = if tenant == hello.root {
            hello.root.clone()
        } else {
            format!("{}/{tenant}", hello.root)
        };
        let frame = match self
            .request_authority(&store_tenant, &hello.root, kind, device_spki, &pres_bytes)
            .await
        {
            Ok(member_b64) => {
                let verified_member = manifest::strict_base64(&member_b64)
                    .ok()
                    .and_then(|b| manifest::member(root_spki, b, self.now()).ok())
                    .filter(|m| m.spki == device_spki);
                if verified_member.is_some() {
                    wire::frame(&serde_json::json!({
                        "type": "relay_credential",
                        "v": wire::VERSION,
                        "member": member_b64,
                    }))
                } else {
                    wire::frame(&serde_json::json!({
                        "type": "relay_error",
                        "v": wire::VERSION,
                        "code": "refused",
                        "message": "mesh root returned an invalid credential",
                    }))
                }
            }
            Err((code, msg)) => wire::frame(&serde_json::json!({
                "type": "relay_error",
                "v": wire::VERSION,
                "code": code,
                "message": msg,
            })),
        };
        if let Some(frame) = frame {
            let _ = timeout_at(deadline, socket.send(frame)).await;
        }
        let _ = timeout_at(deadline, socket.send(Message::Close(None))).await;
    }

    async fn http_connection(
        self: Arc<Self>,
        tcp: TcpStream,
        handshake: OwnedSemaphorePermit,
        mut shutdown: watch::Receiver<Option<Instant>>,
        deadline: Instant,
    ) {
        if self.identity.is_none() {
            return;
        }
        let socket = tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            result = server_plain_websocket_upgrade(tcp, deadline) => match result {
                Ok(socket) => socket,
                Err(_) => return,
            },
        };
        let admitted = tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            result = timeout_at(deadline, self.admission_proxy(socket, deadline)) => match result {
                Ok(Some(admission)) => admission,
                _ => return,
            },
        };
        let (socket, principal, verified, authority) = admitted;
        self.finish_admitted(
            socket, principal, verified, authority, handshake, shutdown, deadline,
        )
        .await;
    }

    async fn admission_proxy(
        &self,
        mut socket: PreWebSocket,
        deadline: Instant,
    ) -> Option<(PreWebSocket, Principal, VerifiedAdmission, bool)> {
        let identity = self.identity.as_ref()?;
        let frame = socket.next().await.ok()?;
        if socket.early_input().now_or_never().is_some() {
            let _ = socket.send(wire::protocol_close()).await;
            return None;
        }
        let Some(init) = super::wire::Init::decode(frame) else {
            let _ = socket.send(super::wire::unauthenticated_close()).await;
            return None;
        };
        let Some(client_nonce) = super::app_auth::decode_nonce(&init.client_nonce) else {
            let _ = socket.send(super::wire::unauthenticated_close()).await;
            return None;
        };
        let server_nonce = super::app_auth::random_nonce().ok()?;
        let transcript = super::app_auth::server_transcript(
            &client_nonce,
            &server_nonce,
            identity.spki(),
            &init.authority,
        )?;
        let sig = identity
            .sign_domain(super::app_auth::SERVER_AUTH_DOMAIN, &transcript)
            .ok()?;
        let challenge = super::wire::Challenge::frame(
            &super::app_auth::encode_nonce(&server_nonce),
            &base64_encode(identity.spki()),
            &base64_encode(&sig),
        )?;
        timeout_at(deadline, socket.send(challenge))
            .await
            .ok()?
            .ok()?;
        let hello_frame = socket.next().await.ok()?;
        let Some(hello) = super::wire::Hello::decode(hello_frame) else {
            let _ = socket.send(super::wire::unauthenticated_close()).await;
            return None;
        };
        if let Some(kind) = hello.presentation_kind.as_deref() {
            if kind != "first" && kind != "renew" {
                let _ = socket.send(super::wire::unauthenticated_close()).await;
                return None;
            }
        }
        let kind = hello.presentation_kind.clone().unwrap_or_default();
        let Some(auth_sig) = hello
            .auth_sig
            .as_ref()
            .and_then(|s| crate::intercom::mesh::handshake::base64_decode(s))
        else {
            let _ = socket.send(super::wire::unauthenticated_close()).await;
            return None;
        };
        let Ok(member_bytes) = super::manifest::strict_base64(&hello.member) else {
            let _ = socket.send(super::wire::unauthenticated_close()).await;
            return None;
        };
        let Some(root) = self.roots.get(&hello.root) else {
            let _ = socket.send(super::wire::unauthenticated_close()).await;
            return None;
        };
        let Some(device_spki) = (if kind == "first" {
            crate::intercom::mesh::identity::verify_anywhere(root, &member_bytes, self.now())
                .ok()
                .map(|m| m.spki)
        } else if kind == "renew" {
            crate::intercom::mesh::identity::verify_member_ignore_expiry(root, &member_bytes, &[])
                .ok()
                .map(|m| m.spki)
        } else {
            super::manifest::member(root, member_bytes.clone(), self.now())
                .ok()
                .map(|m| m.spki.to_vec())
        }) else {
            let _ = socket.send(super::wire::unauthenticated_close()).await;
            return None;
        };
        let client_transcript = super::app_auth::client_transcript(
            &client_nonce,
            &server_nonce,
            identity.spki(),
            &hello.root,
            &super::app_auth::member_digest(&member_bytes),
            &kind,
            &init.authority,
            hello.authority,
        )?;
        if !super::app_auth::verify_ed25519(
            &device_spki,
            super::app_auth::CLIENT_AUTH_DOMAIN,
            &client_transcript,
            &auth_sig,
        ) {
            let _ = socket.send(super::wire::unauthenticated_close()).await;
            return None;
        }
        if kind == "first" || kind == "renew" {
            self.handle_restricted_credential(socket, hello, &device_spki, kind.as_str(), deadline)
                .await;
            return None;
        }
        let authority = hello.authority;
        if let Ok(verified) = self.roots.admit(
            hello,
            super::admission::PeerProof::AppSigned { spki: &device_spki },
            self.now(),
        ) {
            self.observer.emit(Phase::MemberVerified);
            if let Some(principal) = self.policy.admit(&verified) {
                return Some((socket, principal, verified, authority));
            }
        }
        let _ = socket.send(super::wire::unauthenticated_close()).await;
        None
    }

    async fn admission(
        &self,
        tcp: TcpStream,
        deadline: Instant,
    ) -> Option<(PreWebSocket, Principal, VerifiedAdmission, bool)> {
        let tls = RelayTls::accept(tcp, self.tls.clone(), deadline)
            .await
            .ok()?;
        self.observer.emit(Phase::TlsProof);
        let peer = tls.peer();
        let mut socket = tls.upgrade(deadline).await.ok()?;
        let frame = socket.next().await.ok()?;
        if socket.early_input().now_or_never().is_some() {
            let _ = socket.send(wire::protocol_close()).await;
            return None;
        }
        let Some(hello) = Hello::decode(frame) else {
            let _ = socket.send(wire::unauthenticated_close()).await;
            return None;
        };
        if let Some(kind) = hello.presentation_kind.as_deref() {
            if kind == "first" || kind == "renew" {
                self.handle_restricted_credential(
                    socket,
                    hello.clone(),
                    peer.spki(),
                    kind,
                    deadline,
                )
                .await;
                return None;
            }
            let _ = socket.send(wire::unauthenticated_close()).await;
            return None;
        }
        let authority = hello.authority;
        if let Ok(verified) = self.roots.admit(
            hello,
            super::admission::PeerProof::TlsRpk(&peer),
            self.now(),
        ) {
            self.observer.emit(Phase::MemberVerified);
            if let Some(principal) = self.policy.admit(&verified) {
                return Some((socket, principal, verified, authority));
            }
        }
        let _ = socket.send(wire::unauthenticated_close()).await;
        None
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
        root: &str,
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
        let Some(ready) = Ready::frame(root, lease) else {
            return false;
        };
        self.observer.emit(Phase::ReadyQueued);
        if !matches!(
            timeout_at(deadline, async {
                #[cfg(test)]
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

    #[allow(clippy::too_many_arguments)]
    async fn requests(
        &self,
        mut socket: MeshStream,
        lease: &ConnectionLease,
        principal: &Principal,
        slot: &PrincipalSlot,
        generation: &ConnectionId,
        retired: watch::Receiver<bool>,
        mut auth_rx: Option<tokio::sync::mpsc::Receiver<wire::AuthorityRequest>>,
    ) {
        let mut poll_at = Instant::now() + POLL_TIME;
        let mut push_state = ConnectionPushState {
            retired,
            delivery: DeliveryPolicyScan::new(),
            receipt: ReceiptPolicyScan::new(),
        };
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
                    if !self.push_outbound(
                        &mut socket,
                        lease,
                        principal,
                        slot,
                        generation,
                        &mut push_state,
                    ).await {
                        return;
                    }
                    poll_at = Instant::now() + POLL_TIME;
                    continue;
                }
                Some(auth_req) = async {
                    match auth_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let Some(frame) = wire::frame(&wire::Push::AuthorityRequest(auth_req)) else {
                        continue;
                    };
                    if !self.generation_current(slot, generation).await
                        || self.now() >= expires
                        || !self.policy.active(principal)
                        || !self.established_write(&mut socket, frame, &mut push_state.retired).await
                    {
                        return;
                    }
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
                        self.dispatch(request, lease, principal, &mut initial_receipt),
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
                            outcome: wire::error(StoreError::ListOverflow, "")?,
                        })
                    }) else {
                        return;
                    };
                    if !self.generation_current(slot, generation).await
                        || self.now() >= expires
                        || !self.policy.active(principal)
                        || !self
                            .established_write(&mut socket, reply, &mut push_state.retired)
                            .await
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
        principal: &Principal,
        slot: &PrincipalSlot,
        generation: &ConnectionId,
        state: &mut ConnectionPushState,
    ) -> bool {
        // Receipt-only claim first: dense delivery streams never consume its
        // allowance or jump ahead of the oldest eligible receipt.
        self.push_receipt(socket, lease, principal, slot, generation, state)
            .await
            && self
                .push_delivery(socket, lease, principal, slot, generation, state)
                .await
    }

    async fn push_delivery(
        &self,
        socket: &mut MeshStream,
        lease: &ConnectionLease,
        principal: &Principal,
        slot: &PrincipalSlot,
        generation: &ConnectionId,
        state: &mut ConnectionPushState,
    ) -> bool {
        // Reserve staging and keep the winning connection stable before the
        // read-only policy scan. Denied candidates are skipped without claims
        // or queued-to-accepted transitions.
        let Ok(_capacity) = self.delivery_budget.try_acquire_many(PUSH_SLOT_MIB) else {
            return true;
        };
        if !self.generation_current(slot, generation).await {
            return false;
        }
        if Instant::now() < state.delivery.resume_at {
            return true;
        }
        let candidates = match tokio::time::timeout(
            RPC_TIME,
            self.store
                .delivery_candidates(lease, state.delivery.after.clone()),
        )
        .await
        {
            Ok(Ok(candidates)) => candidates,
            Ok(Err(StoreError::Busy)) => return true,
            _ => return false,
        };
        if candidates.is_empty() {
            if state.delivery.after.is_some() {
                state.delivery.completed();
            }
            return true;
        }
        let full_page = candidates.len() == DELIVERY_POLICY_PAGE;
        let mut claimed = None;
        for candidate in candidates {
            // Check tenant activity only for an actual candidate, not idle polls.
            if !self.policy.active(principal) {
                return false;
            }
            if !self.policy.allows(
                principal,
                Action::Deliver {
                    origin: Some(&candidate.origin_device_id),
                    target_device: lease.device_id(),
                    target: Some(&candidate.to_session),
                    message_id: &candidate.message_id,
                    kind: DeliveryKind::Device,
                },
            ) {
                state.delivery.after = Some(candidate);
                continue;
            }
            match tokio::time::timeout(
                RPC_TIME,
                self.store.claim_delivery(lease, candidate.clone()),
            )
            .await
            {
                Ok(Ok(Some(Outbound::Delivery(attempt)))) => {
                    claimed = Some(attempt);
                    break;
                }
                Ok(Ok(None)) => {
                    state.delivery.after = Some(candidate);
                    continue;
                }
                Ok(Err(StoreError::Busy)) => return true,
                _ => return false,
            }
        }
        let Some(attempt) = claimed else {
            if !full_page {
                state.delivery.completed();
            }
            return true;
        };
        state.delivery.reset();
        if !matches!(
            tokio::time::timeout(
                RPC_TIME,
                self.store.authorize_outbound(lease, &attempt.token),
            )
            .await,
            Ok(Ok(true))
        ) {
            return false;
        }
        let push = wire::Push::from(&attempt);
        let Some(frame) = wire::frame(&push) else {
            return false;
        };
        drop(push);
        if !self.generation_current(slot, generation).await
            || self.now()
                >= attempt
                    .dispatch_deadline_ms
                    .min(lease.credential().not_after_ms)
            || !self.policy.active(principal)
            || !self
                .established_write(socket, frame, &mut state.retired)
                .await
        {
            // Fenced disconnect clears any still-owned claim; a replacement
            // that already won does its own cleanup at connect.
            return false;
        }
        self.confirm(lease, attempt.token).await
    }

    async fn push_receipt(
        &self,
        socket: &mut MeshStream,
        lease: &ConnectionLease,
        principal: &Principal,
        slot: &PrincipalSlot,
        generation: &ConnectionId,
        state: &mut ConnectionPushState,
    ) -> bool {
        let Ok(_capacity) = self.receipt_budget.try_acquire() else {
            return true;
        };
        if !self.generation_current(slot, generation).await {
            return false;
        }
        if Instant::now() < state.receipt.resume_at {
            return true;
        }
        let candidates = match tokio::time::timeout(
            RPC_TIME,
            self.store
                .receipt_candidates(lease, state.receipt.after_event_id),
        )
        .await
        {
            Ok(Ok(candidates)) => candidates,
            Ok(Err(StoreError::Busy)) => return true,
            _ => return false,
        };
        if candidates.is_empty() {
            if state.receipt.after_event_id.is_some() {
                state.receipt.completed();
            }
            return true;
        }
        let full_page = candidates.len() == RECEIPT_POLICY_PAGE;
        let mut claimed = None;
        for candidate in candidates {
            if !self.policy.active(principal) {
                return false;
            }
            if !self.policy.allows(
                principal,
                Action::Deliver {
                    origin: candidate.recipient_device_id.as_deref(),
                    target_device: lease.device_id(),
                    target: candidate.to_session.as_deref(),
                    message_id: &candidate.message_id,
                    kind: DeliveryKind::DeviceReceipt,
                },
            ) {
                state.receipt.after_event_id = Some(candidate.event_id);
                continue;
            }
            match tokio::time::timeout(RPC_TIME, self.store.claim_receipt(lease, candidate.clone()))
                .await
            {
                Ok(Ok(Some(Outbound::Receipt(attempt)))) => {
                    claimed = Some(attempt);
                    break;
                }
                Ok(Ok(None)) => {
                    state.receipt.after_event_id = Some(candidate.event_id);
                    continue;
                }
                Ok(Err(StoreError::Busy)) => return true,
                _ => return false,
            }
        }
        let Some(attempt) = claimed else {
            if !full_page {
                state.receipt.completed();
            }
            return true;
        };
        state.receipt.reset();
        if !matches!(
            tokio::time::timeout(
                RPC_TIME,
                self.store.authorize_outbound(lease, &attempt.token),
            )
            .await,
            Ok(Ok(true))
        ) {
            return false;
        }
        let Ok(push) = wire::Push::try_from(&attempt) else {
            return false;
        };
        let Some(frame) = wire::frame(&push) else {
            return false;
        };
        drop(push);
        if !self.generation_current(slot, generation).await
            || self.now() >= lease.credential().not_after_ms
            || !self.policy.active(principal)
            || !self
                .established_write(socket, frame, &mut state.retired)
                .await
        {
            return false;
        }
        self.confirm(lease, attempt.token).await
    }

    async fn generation_current(&self, slot: &PrincipalSlot, generation: &ConnectionId) -> bool {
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
        principal: &Principal,
        initial_receipt: &mut Option<OutboundToken>,
    ) -> Option<Outcome> {
        let now = self.now();
        if !self.policy.active(principal) {
            return None;
        }
        let root = self.roots.get(principal.root())?;
        let store = self.store.sqlite();
        match request {
            Request::AuthorityReply {
                request_id,
                member,
                error,
                ..
            } => {
                if let Some(tx) = self.pending_authority.lock().unwrap().remove(&request_id) {
                    let res = match (member, error) {
                        (Some(m), _) => Ok(m),
                        (None, Some(e)) => Err(e),
                        (None, None) => Err("refused".into()),
                    };
                    let _ = tx.send(res);
                }
                Some(Outcome::AuthorityAck {})
            }
            Request::RenewMember { .. } => {
                let pres = &lease.credential().signed_bytes;
                let Ok(verified_cur) = manifest::member(root, pres.clone(), now) else {
                    return Some(Outcome::Error {
                        code: "unauthenticated".into(),
                        message: "invalid current credential".into(),
                    });
                };
                let device_spki = verified_cur.spki;
                match self
                    .request_authority(
                        &principal.store_tenant(),
                        principal.root(),
                        "renew",
                        &device_spki,
                        pres,
                    )
                    .await
                {
                    Ok(member_b64) => {
                        let valid = manifest::strict_base64(&member_b64)
                            .ok()
                            .and_then(|b| manifest::member(root, b, self.now()).ok())
                            .is_some_and(|m| m.spki == device_spki);
                        if valid {
                            Some(Outcome::Renewed { member: member_b64 })
                        } else {
                            Some(Outcome::Error {
                                code: "unavailable".into(),
                                message: "root returned invalid renewal credential".into(),
                            })
                        }
                    }
                    Err((code, message)) => Some(Outcome::Error {
                        code: code.into(),
                        message,
                    }),
                }
            }
            Request::EndpointFinish { .. } | Request::EndpointStatus { .. }
                if !self.plaintext_endpoints =>
            {
                wire::error(StoreError::NotFound, "")
            }
            Request::List { .. } => match store.list_sessions(lease).await {
                Ok(snapshot) => Some(Outcome::List {
                    // Signed manifests cannot be partially disclosed. A hidden
                    // resolve target must not be reconstructible from list.
                    manifests: wire::list(snapshot, |evidence| {
                        let device = &evidence.owner_device_id;
                        (self.plaintext_endpoints
                            || manifest::verify(
                                root,
                                evidence.signed_bytes.clone(),
                                evidence.signer_credential.signed_bytes.clone(),
                                now,
                            )
                            .is_ok_and(|manifest| {
                                manifest.rows().iter().all(|row| row.endpoint.is_none())
                            }))
                            && self.policy.allows(principal, Action::List { device })
                            && self.policy.allows(principal, Action::Resolve { device })
                    }),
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
                if (!self.plaintext_endpoints
                    && verified.rows().iter().any(|row| row.endpoint.is_some()))
                    || verified.evidence.owner_device_id != lease.device_id()
                    || &verified.evidence.signer_credential != lease.credential()
                {
                    return wire::error(StoreError::InvalidInput, INVALID);
                }
                match store
                    .replace_sessions(lease, verified.for_tenant(lease.tenant_id()))
                    .await
                {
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
                let candidate = match self
                    .store
                    .receipt_candidate(lease, principal.root(), route)
                    .await
                {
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
                if !self.plaintext_endpoints {
                    return wire::error(StoreError::NotFound, INVALID);
                }
                let Ok(verified) = submission.verify(root, now) else {
                    return wire::error(StoreError::InvalidInput, INVALID);
                };
                if verified.origin() != lease.device_id()
                    || &verified.member().evidence != lease.credential()
                {
                    return wire::error(StoreError::InvalidInput, INVALID);
                }
                let route = verified.route();
                if !self.can_send(
                    principal,
                    SendMetadata {
                        recipient_device: &route.endpoint.owner,
                        target: &route.endpoint.id,
                        message_id: &route.message_id,
                        plaintext_endpoint: true,
                    },
                ) {
                    return wire::error(StoreError::NotFound, INVALID);
                }
                let message_id = route.message_id.clone();
                match store
                    .submit_endpoint(lease, principal.root(), verified)
                    .await
                {
                    Ok(deduplicated) => Some(Outcome::EndpointQueued {
                        message_id,
                        deduplicated,
                    }),
                    Err(err) => wire::error(err, INVALID),
                }
            }
            Request::EndpointClaim { .. } => {
                if !self.plaintext_endpoints
                    || !self.policy.allows(principal, Action::ClaimEndpointInbox)
                {
                    return Some(Outcome::EndpointClaimed { item: None });
                }
                let mut after_position = None;
                loop {
                    let candidates = match store.endpoint_candidates(lease, after_position).await {
                        Ok(candidates) => candidates,
                        Err(err) => return wire::error(err, "invalid endpoint claim"),
                    };
                    if candidates.is_empty() {
                        return Some(Outcome::EndpointClaimed { item: None });
                    }
                    let full_page = candidates.len() == ENDPOINT_POLICY_PAGE;
                    for candidate in candidates {
                        after_position = Some(candidate.position);
                        if !self.policy.allows(
                            principal,
                            Action::Deliver {
                                origin: Some(&candidate.origin),
                                target_device: lease.device_id(),
                                target: Some(&candidate.endpoint),
                                message_id: &candidate.message_id,
                                kind: DeliveryKind::Endpoint,
                            },
                        ) {
                            continue;
                        }
                        match store.claim_endpoint(lease, candidate).await {
                            Ok(Some(item)) => {
                                return Some(Outcome::EndpointClaimed {
                                    item: Some(Box::new(item)),
                                })
                            }
                            Ok(None) => continue,
                            Err(err) => return wire::error(err, "invalid endpoint claim"),
                        }
                    }
                    if !full_page {
                        return Some(Outcome::EndpointClaimed { item: None });
                    }
                }
            }
            Request::EndpointFinish {
                claim,
                receipt,
                unknown,
                ..
            } => match store
                .finish_endpoint(lease, claim, receipt, unknown, root.to_vec())
                .await
            {
                Ok(()) => Some(Outcome::EndpointFinished {}),
                Err(err) => wire::error(err, "invalid endpoint finish"),
            },
            Request::EndpointStatus { message_id, .. } => {
                match store.endpoint_status(lease, message_id.clone()).await {
                    Ok(state)
                        if self.policy.allows(
                            principal,
                            Action::Deliver {
                                origin: Some(&state.owner),
                                target_device: lease.device_id(),
                                target: Some(&state.endpoint),
                                message_id: &message_id,
                                kind: DeliveryKind::EndpointReceipt,
                            },
                        ) =>
                    {
                        Some(Outcome::EndpointState {
                            live: state.live,
                            receipt: state.receipt,
                            unknown: state.unknown,
                        })
                    }
                    Ok(_) => wire::error(StoreError::NotFound, ""),
                    Err(err) => wire::error(err, "invalid endpoint status"),
                }
            }
            Request::Send { submission, .. } => {
                const INVALID: &str = "invalid message request";
                let Ok(message) = submission.verify(root, lease, now) else {
                    return wire::error(StoreError::InvalidInput, INVALID);
                };
                if !self.can_send(
                    principal,
                    SendMetadata {
                        recipient_device: &message.expected_recipient_device_id,
                        target: &message.to_session,
                        message_id: &message.id,
                        plaintext_endpoint: false,
                    },
                ) {
                    return wire::error(StoreError::NotFound, INVALID);
                }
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

    fn can_send(&self, principal: &Principal, meta: SendMetadata<'_>) -> bool {
        self.policy.allows(
            principal,
            Action::Resolve {
                device: meta.recipient_device,
            },
        ) && self.policy.allows(principal, Action::Send(meta))
    }
}

async fn write(socket: &mut MeshStream, frame: Message) -> bool {
    matches!(
        timeout_at(Instant::now() + WRITE_TIME, socket.send(frame)).await,
        Ok(Ok(()))
    )
}
