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
    base64_encode, rpk_server_config, valid_websocket_request, MeshStream, PreWebSocket, RelayTls,
};
use futures_util::{FutureExt, SinkExt, StreamExt};
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full, Limited, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::{HeaderMap, HeaderValue, CACHE_CONTROL, CONNECTION, CONTENT_TYPE, SEC_WEBSOCKET_ACCEPT, UPGRADE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request as HyperRequest, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use rustls::{sign::CertifiedKey, ServerConfig};
use std::collections::HashMap;
use std::convert::Infallible;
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

/// Where one HTTP receive continues scanning past policy-denied rows.
struct HttpScan {
    delivery: DeliveryPolicyScan,
    receipt: ReceiptPolicyScan,
}

enum HttpClaim {
    /// The item and its serialized size.
    Item(Box<super::http_api::PollItem>, usize),
    Idle,
    /// The response is full or superseded; the next receive continues.
    Done,
    /// The lease can no longer claim anything.
    Lost,
}

impl HttpScan {
    fn new() -> Self {
        Self {
            delivery: DeliveryPolicyScan::new(),
            receipt: ReceiptPolicyScan::new(),
        }
    }
}

/// Separates a transient Store refusal from a lease that is gone.
fn http_store<T>(
    result: Result<Result<T, StoreError>, tokio::time::error::Elapsed>,
) -> Result<T, HttpClaim> {
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(StoreError::Busy)) | Err(_) => Err(HttpClaim::Idle),
        Ok(Err(_)) => Err(HttpClaim::Lost),
    }
}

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
    http_lease_ttl: Duration,
    http_leases: super::http_lease::HttpLeaseTable,
    replay: super::http_auth::ReplayGuard,
    ohttp: Option<Arc<super::ohttp::key_config::KeyRing>>,
    /// Bounds buffered bodies and short requests, before authentication.
    http_requests: Arc<Semaphore>,
    /// Bounds long polls and streams, taken only by a live lease.
    http_receives: Arc<Semaphore>,
    /// Held for the whole life of every HTTP listener connection.
    http_connections: Arc<Semaphore>,
    http_connection_limit: usize,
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
    #[cfg(test)]
    pub http_lease_ttl: Option<Duration>,
    #[cfg(test)]
    pub http_replay_cap: Option<usize>,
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
            None,
            (roots, policy),
            store,
            clock,
            options,
            Observer::default(),
        ))
    }

    pub(crate) fn with_ohttp_keys(mut self, keys: super::ohttp::key_config::KeyRing) -> Self {
        if let Some(relay) = Arc::get_mut(&mut self.relay) {
            relay.ohttp = Some(Arc::new(keys));
        }
        self
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        tls: Arc<ServerConfig>,
        identity: Option<super::config::RelayIdentity>,
        ohttp: Option<super::ohttp::key_config::KeyRing>,
        admission: (Roots, RelayPolicy<A, Z, T>),
        store: SqliteStore,
        clock: Clock,
        options: Options,
        observer: Observer,
    ) -> Self {
        let (roots, policy) = admission;
        let http_connection_limit = 2 * (options.limits.admitted + options.limits.handshakes);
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
                http_lease_ttl: {
                    #[cfg(test)]
                    {
                        options.http_lease_ttl.unwrap_or(super::http_lease::HTTP_LEASE_TTL)
                    }
                    #[cfg(not(test))]
                    {
                        super::http_lease::HTTP_LEASE_TTL
                    }
                },
                http_leases: super::http_lease::HttpLeaseTable::new(),
                replay: {
                    #[cfg(test)]
                    {
                        options
                            .http_replay_cap
                            .map_or_else(super::http_auth::ReplayGuard::new, |cap| {
                                super::http_auth::ReplayGuard::with_caps(cap, cap)
                            })
                    }
                    #[cfg(not(test))]
                    {
                        super::http_auth::ReplayGuard::new()
                    }
                },
                ohttp: ohttp.map(Arc::new),
                // One sequential RPC per device; waiting absorbs bursts. The
                // floor lets a root answer while onboarding requests wait on it.
                http_requests: Arc::new(Semaphore::new(limits.admitted.max(HANDSHAKE_LIMIT))),
                // A superseded receive may overlap its successor briefly.
                http_receives: Arc::new(Semaphore::new(2 * limits.admitted)),
                http_connections: Arc::new(Semaphore::new(http_connection_limit)),
                http_connection_limit,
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
    run_proxy_with_ohttp(listener, identity, None, admission, store, clock, (observer, options), stop).await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_proxy_with_ohttp<A: Authenticator, Z: Authorizer, T: TenantResolver>(
    listener: TcpListener,
    identity: super::config::RelayIdentity,
    ohttp: Option<super::ohttp::key_config::KeyRing>,
    admission: (Roots, RelayPolicy<A, Z, T>),
    store: SqliteStore,
    clock: Clock,
    (observer, options): (Observer, Options),
    stop: oneshot::Receiver<()>,
) -> io::Result<()> {
    RelayServer::new(
        tls_config(identity.certified_key())?,
        Some(identity),
        ohttp,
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
        None,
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
                for stale in relay.http_leases.take_stale(Instant::now()) {
                    relay.cleanup_http_lease(stale, &stopping).await;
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
    // Drain any active HTTP/OHTTP leases before draining the SQLite worker.
    if maintain {
        for bound in relay.http_leases.drain_all() {
            relay.cleanup_http_lease(bound, &shutdown.subscribe()).await;
        }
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
        let Ok(_connection) = self.http_connections.clone().try_acquire_owned() else {
            return;
        };
        let io = TokioIo::new(tcp);
        let (ws_tx, ws_rx) = oneshot::channel::<hyper::upgrade::OnUpgrade>();
        let ws_tx = Arc::new(SyncMutex::new(Some(ws_tx)));
        let handshake_slot = Arc::new(SyncMutex::new(Some(handshake)));
        let service_handshake = handshake_slot.clone();
        let this = self.clone();
        let req_shutdown = shutdown.clone();
        let service = service_fn(move |request: HyperRequest<Incoming>| {
            let this = this.clone();
            let ws_tx = ws_tx.clone();
            let handshake_slot = service_handshake.clone();
            let req_shutdown = req_shutdown.clone();
            async move {
                // Phase 1 proxy WebSocket path: validate RFC 6455 headers,
                // keep the handshake permit on this connection task until admission finishes.
                if request.method() == Method::GET && request.uri().path() == super::http_api::WS_PATH {
                    let accept = request
                        .headers()
                        .get(hyper::header::SEC_WEBSOCKET_KEY)
                        .filter(|_| valid_websocket_request(&request, super::http_api::WS_PATH, false))
                        .and_then(|key| {
                            let val = tokio_tungstenite::tungstenite::handshake::derive_accept_key(
                                key.as_bytes(),
                            );
                            HeaderValue::from_str(&val).ok()
                        });
                    let Some(accept) = accept else {
                        // Never keep the handshake slot for another attempt.
                        return Ok::<_, Infallible>(closing(box_status(StatusCode::BAD_REQUEST)));
                    };
                    let mut response = Response::new(full_body(Bytes::new()));
                    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
                    response.headers_mut().insert(CONNECTION, HeaderValue::from_static("Upgrade"));
                    response.headers_mut().insert(UPGRADE, HeaderValue::from_static("websocket"));
                    response.headers_mut().insert(SEC_WEBSOCKET_ACCEPT, accept);
                    if let Ok(mut slot) = ws_tx.lock() {
                        if let Some(tx) = slot.take() {
                            let _ = tx.send(hyper::upgrade::on(request));
                        }
                    }
                    return Ok(response);
                }

                // HTTP v2 / OHTTP path: the handshake ends once headers arrive.
                if let Ok(mut slot) = handshake_slot.lock() {
                    slot.take();
                }
                let response = this.clone().http_route_v2(request, req_shutdown).await;
                // Idle keep-alive is a luxury: stop granting it before idle
                // peers can crowd out new connections.
                if this.http_connections.available_permits() < this.http_connection_limit / 2 {
                    return Ok(closing(response));
                }
                Ok(response)
            }
        });
        let connection = http1::Builder::new()
            .max_buf_size(16 * 1024)
            .timer(TokioTimer::new())
            .header_read_timeout(self.handshake_time)
            .serve_connection(io, service)
            .with_upgrades();
        tokio::pin!(connection);
        let mut ws_rx = ws_rx;
        let res = tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            res = &mut connection => res,
        };
        if res.is_err() {
            return;
        }
        let Ok(on_upgrade) = ws_rx.try_recv() else {
            return;
        };
        let handshake = handshake_slot.lock().ok().and_then(|mut s| s.take());
        let (handshake, deadline) = match handshake {
            Some(handshake) => (handshake, deadline),
            // A proxy may upgrade a pooled connection that already served
            // HTTP v2 requests, so admission starts over here.
            None => match self.http_requests.clone().try_acquire_owned() {
                Ok(permit) => (permit, Instant::now() + self.handshake_time),
                Err(_) => return,
            },
        };
        let upgraded = tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            res = timeout_at(deadline, on_upgrade) => match res {
                Ok(Ok(upgraded)) => upgraded,
                _ => return,
            },
        };
        let socket = PreWebSocket::from_upgraded_server(upgraded);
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

    async fn http_route_v2(
        self: Arc<Self>,
        request: HyperRequest<Incoming>,
        shutdown: watch::Receiver<Option<Instant>>,
    ) -> Response<UnsyncBoxBody<Bytes, Infallible>> {
        use super::http_api;
        let path = request.uri().path().to_string();
        if path == http_api::OHTTP_KEYS_PATH {
            if request.method() != Method::GET {
                return box_status(StatusCode::METHOD_NOT_ALLOWED);
            }
            return self.ohttp_keys_response();
        }
        if request.method() != Method::POST {
            return box_status(StatusCode::METHOD_NOT_ALLOWED);
        }
        let headers = request.headers().clone();
        let deadline = Instant::now() + self.handshake_time;
        let Ok(Ok(inflight)) =
            timeout_at(deadline, self.http_requests.clone().acquire_owned()).await
        else {
            return box_status(StatusCode::SERVICE_UNAVAILABLE);
        };
        let deadline = Instant::now() + self.handshake_time;
        if path == http_api::OHTTP_POST_PATH {
            let Some(mt) = http_api::media_type(&headers) else {
                return box_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
            };
            let limit = match mt.as_str() {
                http_api::CT_OHTTP_REQ => http_api::MAX_OHTTP_REQ_BODY,
                http_api::CT_OHTTP_CHUNKED_REQ => http_api::MAX_OHTTP_CHUNKED_REQ_BODY,
                _ => return box_status(StatusCode::UNSUPPORTED_MEDIA_TYPE),
            };
            let body = match collect_limited(request.into_body(), limit, deadline).await {
                Ok(bytes) => bytes,
                Err(status) => return closing(box_status(status)),
            };
            return self.handle_ohttp_post(&mt, &body, inflight, shutdown).await;
        }
        if !http_api::allowed_v2_path(&path) {
            return box_status(StatusCode::NOT_FOUND);
        }
        let body =
            match collect_limited(request.into_body(), http_api::MAX_V2_REQ_BODY, deadline).await {
                Ok(bytes) => bytes,
                Err(status) => return closing(box_status(status)),
            };
        self.dispatch_v2(&path, &headers, &body, inflight, shutdown)
            .await
    }

    fn ohttp_keys_response(&self) -> Response<UnsyncBoxBody<Bytes, Infallible>> {
        let Some(ring) = &self.ohttp else {
            return box_status(StatusCode::NOT_FOUND);
        };
        let Ok(bytes) = ring.encode_public_list() else {
            return box_status(StatusCode::INTERNAL_SERVER_ERROR);
        };
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, super::http_api::CT_OHTTP_KEYS)
            .header(CACHE_CONTROL, "public, max-age=3600")
            .body(full_body(Bytes::from(bytes)))
            .unwrap_or_else(|_| box_status(StatusCode::INTERNAL_SERVER_ERROR))
    }

    async fn handle_ohttp_post(
        self: Arc<Self>,
        media_type: &str,
        body: &[u8],
        inflight: OwnedSemaphorePermit,
        shutdown: watch::Receiver<Option<Instant>>,
    ) -> Response<UnsyncBoxBody<Bytes, Infallible>> {
        use super::http_api;
        use super::ohttp::{bhttp, chunked, rfc9458};
        let Some(ring) = self.ohttp.as_ref() else {
            return box_status(StatusCode::NOT_FOUND);
        };
        if media_type == http_api::CT_OHTTP_REQ {
            let (plain, server) = match rfc9458::ServerExchange::decapsulate(ring, body) {
                Ok(v) => v,
                Err(_) => return box_status(StatusCode::BAD_REQUEST),
            };
            let req = match bhttp::decode_request(&plain) {
                Ok(r) => r,
                Err(_) => return box_status(StatusCode::BAD_REQUEST),
            };
            if req.method != "POST" || !http_api::allowed_v2_path(&req.path) {
                return box_status(StatusCode::FORBIDDEN);
            }
            let headers = bhttp_headers_to_hyper(&req.headers);
            let inner_resp = self
                .dispatch_v2(&req.path, &headers, &req.content, inflight, shutdown)
                .await;
            let bhttp_resp = hyper_to_bhttp_response(inner_resp).await;
            let Ok(encoded) = bhttp::encode_response(&bhttp_resp) else {
                return box_status(StatusCode::INTERNAL_SERVER_ERROR);
            };
            return match server.encapsulate_response(&encoded) {
                Ok(wire) => Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, http_api::CT_OHTTP_RES)
                    .header(CACHE_CONTROL, "private, no-store")
                    .body(full_body(Bytes::from(wire)))
                    .unwrap_or_else(|_| box_status(StatusCode::INTERNAL_SERVER_ERROR)),
                Err(_) => box_status(StatusCode::INTERNAL_SERVER_ERROR),
            };
        }

        // Chunked OHTTP (`message/ohttp-chunked-req`)
        let (plain, server) = match chunked::decapsulate_chunked_request(ring, body) {
            Ok(v) => v,
            Err(_) => return box_status(StatusCode::BAD_REQUEST),
        };
        let req = match bhttp::decode_request(&plain) {
            Ok(r) => r,
            Err(_) => return box_status(StatusCode::BAD_REQUEST),
        };
        if req.method != "POST" || !http_api::allowed_v2_path(&req.path) {
            return box_status(StatusCode::FORBIDDEN);
        }
        let headers = bhttp_headers_to_hyper(&req.headers);
        if req.path == http_api::STREAM_PATH {
            return self
                .dispatch_v2_stream_chunked_ohttp(&headers, &req.content, server, inflight, shutdown)
                .await;
        }
        let inner_resp = self
            .dispatch_v2(&req.path, &headers, &req.content, inflight, shutdown)
            .await;
        chunked_encapsulated(&server, inner_resp).await
    }

    async fn authenticate_v2(
        &self,
        method: &str,
        path: &str,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<
        (
            super::config::RelayIdentity,
            super::http_api::HttpClientAuth,
            Vec<u8>,
            Vec<u8>,
        ),
        (
            StatusCode,
            Option<(super::config::RelayIdentity, [u8; super::http_auth::NONCE_LEN])>,
        ),
    > {
        let identity = self
            .identity
            .as_ref()
            .ok_or((StatusCode::SERVICE_UNAVAILABLE, None))?
            .clone();
        let pin = crate::intercom::mesh::identity::mesh_id(identity.spki());
        let now = self.now();
        let auth = super::http_api::parse_client_auth(headers, now)
            .map_err(|status| (status, None))?;
        let signed_err = || {
            (
                StatusCode::UNAUTHORIZED,
                Some((identity.clone(), auth.nonce)),
            )
        };
        let root = self
            .roots
            .get(&auth.root)
            .ok_or_else(signed_err)?
            .to_vec();
        let device_spki = if auth.presentation_kind == "first" {
            crate::intercom::mesh::identity::verify_anywhere(&root, &auth.member, now)
                .ok()
                .map(|m| m.spki)
        } else if auth.presentation_kind == "renew" {
            crate::intercom::mesh::identity::verify_member_ignore_expiry(&root, &auth.member, &[])
                .ok()
                .map(|m| m.spki)
        } else {
            manifest::member(&root, auth.member.clone(), now)
                .ok()
                .map(|m| m.spki)
        }
        .ok_or_else(signed_err)?;
        if !super::http_auth::verify_request(
            &device_spki,
            &pin,
            method,
            path,
            &auth.root,
            &auth.member,
            auth.ts_ms,
            &auth.nonce,
            body,
            &auth.presentation_kind,
            auth.authority,
            &auth.lease,
            &auth.sig,
        ) {
            return Err(signed_err());
        }
        let device_fp = crate::intercom::mesh::identity::fingerprint(&device_spki);
        match self.replay.accept(&device_fp, auth.nonce, auth.ts_ms, now) {
            super::http_auth::Replay::Fresh => {}
            super::http_auth::Replay::Rejected => return Err(signed_err()),
            super::http_auth::Replay::Exhausted => {
                return Err((
                    StatusCode::TOO_MANY_REQUESTS,
                    Some((identity.clone(), auth.nonce)),
                ))
            }
        }
        Ok((identity, auth, root, device_spki))
    }

    /// Verifies the member credential behind an authenticated request.
    fn admit_v2(
        &self,
        auth: &super::http_api::HttpClientAuth,
        device_spki: &[u8],
    ) -> Option<(VerifiedAdmission, Principal)> {
        let hello = wire::Hello::decode(Message::Text(
            serde_json::json!({
                "type": "relay_hello",
                "v": wire::VERSION,
                "root": auth.root,
                "member": super::http_auth::encode_b64(&auth.member),
            })
            .to_string()
            .into(),
        ))?;
        let verified = self
            .roots
            .admit(
                hello,
                super::admission::PeerProof::AppSigned { spki: device_spki },
                self.now(),
            )
            .ok()?;
        let principal = self.policy.admit(&verified)?;
        self.policy
            .active(&principal)
            .then_some((verified, principal))
    }

    /// Finds the live lease named by a request. It never creates one: a client
    /// whose session ended must learn that and republish its snapshot.
    fn http_lease(
        &self,
        auth: &super::http_api::HttpClientAuth,
        verified: &VerifiedAdmission,
        principal: &Principal,
    ) -> Result<super::http_lease::HttpBoundLease, StatusCode> {
        self.http_leases
            .get(&principal.store_tenant(), verified.device(), &auth.lease)
            .filter(|bound| {
                bound.lease.credential() == verified.credential_evidence()
                    && bound.authority == auth.authority
                    && self.http_leases.refresh(bound, self.http_lease_ttl)
            })
            .ok_or(StatusCode::CONFLICT)
    }

    async fn open_http_lease(
        &self,
        verified: VerifiedAdmission,
        principal: Principal,
        authority: bool,
        shutdown: &watch::Receiver<Option<Instant>>,
    ) -> Result<super::http_lease::HttpBoundLease, StatusCode> {
        let tenant = principal.store_tenant();
        let device = verified.device().to_string();
        let slot = self
            .principal_slot((tenant.clone(), device))
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let deadline = Instant::now() + self.handshake_time;
        let mut actor = timeout_at(deadline, slot.lock())
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let new_capacity = if actor.is_some() {
            None
        } else {
            Some(
                self.admitted
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
            )
        };
        if !self.policy.active(&principal) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let id = ConnectionId(uuid::Uuid::new_v4().to_string());
        let (prepared, grant) = oneshot::channel();
        let connect = self
            .store
            .connect(verified.into_device(tenant.clone()), id.clone(), prepared, deadline);
        tokio::pin!(connect);
        let commit = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => return Err(StatusCode::SERVICE_UNAVAILABLE),
            g = grant => g.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
            _ = &mut connect => return Err(StatusCode::SERVICE_UNAVAILABLE),
        };
        if !self.policy.active(&principal) || commit.send(()).is_err() {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let lease = match timeout_at(deadline, &mut connect).await {
            Ok(Ok(lease)) => lease,
            _ => {
                actor.take();
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
        };
        let (retire, retired) = watch::channel(false);
        let capacity = match (actor.take(), new_capacity) {
            (Some(old), _) => {
                old.retire.send_replace(true);
                old.capacity
            }
            (None, Some(capacity)) => capacity,
            (None, None) => {
                self.discard_lease(&lease, shutdown).await;
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
        };
        *actor = Some(ActorSlot {
            id: id.clone(),
            retire,
            capacity,
        });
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
        let bound = super::http_lease::HttpBoundLease::new(
            id,
            lease,
            principal,
            authority,
            retired,
            auth_rx,
            slot.clone(),
        );
        // Still under the slot lock, so the table and the Store agree on which
        // of several concurrent opens is the newest.
        let old = self.http_leases.insert(bound.clone(), self.http_lease_ttl);
        drop(actor);
        if let Some(old) = old {
            self.cleanup_http_lease(old, shutdown).await;
        }
        Ok(bound)
    }

    async fn end_http_lease(
        &self,
        bound: &super::http_lease::HttpBoundLease,
        shutdown: &watch::Receiver<Option<Instant>>,
    ) {
        if self.http_leases.remove(bound) {
            self.cleanup_http_lease(bound.clone(), shutdown).await;
        }
    }

    async fn cleanup_http_lease(
        &self,
        bound: super::http_lease::HttpBoundLease,
        shutdown: &watch::Receiver<Option<Instant>>,
    ) {
        let tenant = bound.principal.store_tenant();
        let device = bound.lease.device_id().to_string();
        if bound.authority {
            let mut map = self.authorities.lock().unwrap();
            let key = (tenant.clone(), bound.principal.root().to_string());
            if let Some(entries) = map.get_mut(&key) {
                entries.retain(|(conn_id, _)| conn_id != &bound.id);
                if entries.is_empty() {
                    map.remove(&key);
                }
            }
        }
        if let Some(slot) = self.principal_slot((tenant, device)) {
            self.disconnect(&slot, bound.id, bound.lease, shutdown.clone())
                .await;
        } else {
            self.discard_lease(&bound.lease, shutdown).await;
        }
    }

    async fn dispatch_v2(
        &self,
        path: &str,
        headers: &HeaderMap,
        body: &[u8],
        inflight: OwnedSemaphorePermit,
        shutdown: watch::Receiver<Option<Instant>>,
    ) -> Response<UnsyncBoxBody<Bytes, Infallible>> {
        use super::http_api;
        let (identity, auth, root, device_spki) =
            match self.authenticate_v2("POST", path, headers, body).await {
                Ok(v) => v,
                Err((status, Some((identity, nonce)))) => {
                    return signed_json_response(&identity, &nonce, status, Vec::new());
                }
                Err((status, None)) => return box_status(status),
            };
        let reply = |status, payload| signed_json_response(&identity, &auth.nonce, status, payload);
        let reject = |status| reply(status, Vec::new());
        // Restricted credential flow (`first` / `renew`) over HTTP/OHTTP.
        if !auth.presentation_kind.is_empty() {
            if path != http_api::RPC_PATH {
                return reject(StatusCode::FORBIDDEN);
            }
            let payload = self
                .handle_restricted_credential_http(
                    &auth.root,
                    &root,
                    &device_spki,
                    &auth.member,
                    &auth.presentation_kind,
                )
                .await;
            return reply(StatusCode::OK, payload);
        }
        let Some((verified, principal)) = self.admit_v2(&auth, &device_spki) else {
            return reject(StatusCode::UNAUTHORIZED);
        };
        if path == http_api::OPEN_PATH {
            return match self
                .open_http_lease(verified, principal, auth.authority, &shutdown)
                .await
            {
                Ok(bound) => {
                    let opened = http_api::OpenResponse { lease: bound.id.0 };
                    reply(
                        StatusCode::OK,
                        serde_json::to_vec(&opened).unwrap_or_default(),
                    )
                }
                Err(status) => reject(status),
            };
        }
        let bound = match self.http_lease(&auth, &verified, &principal) {
            Ok(bound) => bound,
            Err(status) => return reject(status),
        };
        match path {
            http_api::RPC_PATH => {
                let Ok(text) = std::str::from_utf8(body) else {
                    return reject(StatusCode::BAD_REQUEST);
                };
                let Some(request) = wire::Request::decode(Message::Text(text.to_owned().into()))
                else {
                    return reject(StatusCode::BAD_REQUEST);
                };
                let mut initial_receipt = None;
                let Ok(Some(outcome)) = tokio::time::timeout(
                    RPC_TIME,
                    self.dispatch(request, &bound.lease, &bound.principal, &mut initial_receipt),
                )
                .await
                else {
                    return reject(StatusCode::INTERNAL_SERVER_ERROR);
                };
                if let Some(token) = initial_receipt {
                    let _ = self.confirm(&bound.lease, token).await;
                }
                match serde_json::to_vec(&outcome) {
                    Ok(payload) => reply(StatusCode::OK, payload),
                    Err(_) => reject(StatusCode::INTERNAL_SERVER_ERROR),
                }
            }
            http_api::ACK_PATH => {
                let Ok(req) = serde_json::from_slice::<http_api::AckRequest>(body) else {
                    return reject(StatusCode::BAD_REQUEST);
                };
                let confirmed = self.confirm_http_acks(&bound, &req.acks).await;
                let ack = http_api::AckResponse { confirmed };
                reply(StatusCode::OK, serde_json::to_vec(&ack).unwrap_or_default())
            }
            // On `/relay/v2/stream` this is the buffered form for callers that
            // cannot take a chunked response.
            http_api::POLL_PATH | http_api::STREAM_PATH => {
                let stream = path == http_api::STREAM_PATH;
                let parsed = if body.is_empty() {
                    Ok(http_api::PollRequest::default())
                } else if stream {
                    serde_json::from_slice::<http_api::StreamRequest>(body).map(|req| {
                        http_api::PollRequest {
                            acks: req.acks,
                            max_items: None,
                            wait_ms: req.wait_ms,
                        }
                    })
                } else {
                    serde_json::from_slice(body)
                };
                let Ok(req) = parsed else {
                    return reject(StatusCode::BAD_REQUEST);
                };
                let Ok(_receiving) = self.http_receives.clone().try_acquire_owned() else {
                    return reject(StatusCode::SERVICE_UNAVAILABLE);
                };
                drop(inflight);
                let longest = if stream {
                    http_api::STREAM_MAX_WAIT
                } else {
                    http_api::POLL_MAX_WAIT
                };
                let wait = req
                    .wait_ms
                    .map_or(longest, |ms| Duration::from_millis(ms).min(longest));
                let max_items = req.max_items.unwrap_or(32).clamp(1, 64);
                let Some(items) = self
                    .collect_http_items(&bound, &req.acks, max_items, wait, &shutdown)
                    .await
                else {
                    return reject(StatusCode::CONFLICT);
                };
                if !stream {
                    let payload = http_api::PollResponse { items };
                    return match serde_json::to_vec(&payload) {
                        Ok(payload) => reply(StatusCode::OK, payload),
                        Err(_) => reject(StatusCode::INTERNAL_SERVER_ERROR),
                    };
                }
                let mut out = Vec::new();
                let mut seq = 0_u64;
                for item in items {
                    if let Ok(line) = encode_signed_stream_item(
                        &identity,
                        &auth.nonce,
                        seq,
                        item.ack_id,
                        item.push,
                    ) {
                        out.extend_from_slice(&line);
                        seq += 1;
                    }
                }
                if let Ok(eof) = encode_signed_stream_eof(&identity, &auth.nonce, seq) {
                    out.extend_from_slice(&eof);
                }
                reply(StatusCode::OK, out)
            }
            _ => reject(StatusCode::NOT_FOUND),
        }
    }

    async fn dispatch_v2_stream_chunked_ohttp(
        self: Arc<Self>,
        headers: &HeaderMap,
        body: &[u8],
        server: super::ohttp::chunked::ChunkedServer,
        inflight: OwnedSemaphorePermit,
        mut shutdown: watch::Receiver<Option<Instant>>,
    ) -> Response<UnsyncBoxBody<Bytes, Infallible>> {
        use super::http_api;
        use super::ohttp::bhttp;
        let (identity, auth, _, device_spki) = match self
            .authenticate_v2("POST", http_api::STREAM_PATH, headers, body)
            .await
        {
            Ok(v) => v,
            Err((status, signer)) => {
                let response = match signer {
                    Some((identity, nonce)) => {
                        signed_json_response(&identity, &nonce, status, Vec::new())
                    }
                    None => box_status(status),
                };
                return chunked_encapsulated(&server, response).await;
            }
        };
        let reject = |status| signed_json_response(&identity, &auth.nonce, status, Vec::new());
        if !auth.presentation_kind.is_empty() {
            return chunked_encapsulated(&server, reject(StatusCode::FORBIDDEN)).await;
        }
        let Some((verified, principal)) = self.admit_v2(&auth, &device_spki) else {
            return chunked_encapsulated(&server, reject(StatusCode::UNAUTHORIZED)).await;
        };
        let bound = match self.http_lease(&auth, &verified, &principal) {
            Ok(bound) => bound,
            Err(status) => return chunked_encapsulated(&server, reject(status)).await,
        };
        let req: http_api::StreamRequest = if body.is_empty() {
            Default::default()
        } else {
            match serde_json::from_slice(body) {
                Ok(r) => r,
                Err(_) => {
                    return chunked_encapsulated(&server, reject(StatusCode::BAD_REQUEST)).await
                }
            }
        };
        let Ok(receiving) = self.http_receives.clone().try_acquire_owned() else {
            return chunked_encapsulated(&server, reject(StatusCode::SERVICE_UNAVAILABLE)).await;
        };
        let Some(mut receive) = self.begin_http_receive(&bound, &req.acks).await else {
            self.end_http_lease(&bound, &shutdown).await;
            return chunked_encapsulated(&server, reject(StatusCode::CONFLICT)).await;
        };
        drop(inflight);
        let wait = Duration::from_millis(
            req.wait_ms
                .unwrap_or(http_api::STREAM_MAX_WAIT.as_millis() as u64)
                .min(http_api::STREAM_MAX_WAIT.as_millis() as u64),
        );
        let (mut writer, nonce) = match server.response_writer() {
            Ok(v) => v,
            Err(_) => return box_status(StatusCode::INTERNAL_SERVER_ERROR),
        };
        let bhttp_hdr = match bhttp::encode_indet_response_header(
            200,
            &[
                bhttp::Field {
                    name: "content-type".into(),
                    value: b"application/x-ndjson".to_vec(),
                },
                bhttp::Field {
                    name: http_api::HDR_SPKI.as_str().into(),
                    value: super::http_auth::encode_b64(identity.spki()).into_bytes(),
                },
            ],
        ) {
            Ok(h) => h,
            Err(_) => return box_status(StatusCode::INTERNAL_SERVER_ERROR),
        };
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, Infallible>>(16);
        let relay = self.clone();
        let req_nonce = auth.nonce;
        tokio::spawn(async move {
            let _receiving = receiving;
            // A peer that stops reading loses the response, not the items: the
            // next receive releases whatever it did not acknowledge.
            let send = |bytes: Vec<u8>| async {
                matches!(
                    tx.send_timeout(Ok(Frame::data(Bytes::from(bytes))), WRITE_TIME)
                        .await,
                    Ok(())
                )
            };
            if !send(nonce).await {
                return;
            }
            let Ok(sealed) = writer.seal_chunk(&bhttp_hdr) else {
                return;
            };
            if !send(sealed).await {
                return;
            }
            let deadline = Instant::now() + wait;
            let mut total_bytes = 0_usize;
            let mut seq = 0_u64;
            let mut retired = bound.retired.clone();
            let mut scan = HttpScan::new();
            loop {
                if shutdown.borrow().is_some()
                    || relay.now() >= bound.lease.credential().not_after_ms
                    || !relay.http_leases.refresh(&bound, relay.http_lease_ttl)
                {
                    break;
                }
                let room = (seq > 0).then(|| http_api::STREAM_BUDGET.saturating_sub(total_bytes));
                match relay
                    .claim_http_item(&bound, &receive, &mut scan, room)
                    .await
                {
                    HttpClaim::Item(item, size) => {
                        let mut chunk = Vec::new();
                        let sealed = encode_signed_stream_item(
                            &identity,
                            &req_nonce,
                            seq,
                            item.ack_id,
                            item.push,
                        )
                        .ok()
                        .filter(|line| bhttp::encode_indet_chunk(&mut chunk, line).is_ok())
                        .and_then(|_| writer.seal_chunk(&chunk).ok());
                        let Some(sealed) = sealed else { return };
                        if !send(sealed).await {
                            return;
                        }
                        seq += 1;
                        total_bytes = total_bytes.saturating_add(size);
                        continue;
                    }
                    HttpClaim::Idle => {}
                    HttpClaim::Done => break,
                    HttpClaim::Lost => {
                        relay.end_http_lease(&bound, &shutdown).await;
                        break;
                    }
                }
                if Instant::now() >= deadline {
                    break;
                }
                let sleep_for =
                    http_api::POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
                tokio::select! {
                    biased;
                    _ = retired.changed() => break,
                    _ = shutdown.changed() => break,
                    _ = receive.superseded() => break,
                    _ = tx.closed() => return,
                    _ = tokio::time::sleep(sleep_for) => {},
                }
            }
            let mut tail = Vec::new();
            if let Ok(eof) = encode_signed_stream_eof(&identity, &req_nonce, seq) {
                let _ = bhttp::encode_indet_chunk(&mut tail, &eof);
            }
            let _ = bhttp::encode_indet_end(&mut tail);
            if let Ok(sealed_final) = writer.seal_final(&tail) {
                let _ = send(sealed_final).await;
            }
        });
        let stream = futures_util::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|item| (item, rx))
        });
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, http_api::CT_OHTTP_CHUNKED_RES)
            .header(CACHE_CONTROL, "private, no-store")
            .body(StreamBody::new(stream).boxed_unsync())
            .unwrap_or_else(|_| box_status(StatusCode::INTERNAL_SERVER_ERROR))
    }

    async fn handle_restricted_credential_http(
        &self,
        root_fp: &str,
        root_spki: &[u8],
        device_spki: &[u8],
        pres_bytes: &[u8],
        kind: &str,
    ) -> Vec<u8> {
        use crate::intercom::mesh::identity::{self, CredentialKind, VerifyError};
        let Some(tenant) = self.policy.tenant_for_root(root_fp) else {
            return serde_json::to_vec(&serde_json::json!({
                "type": "relay_error",
                "v": wire::VERSION,
                "code": "unauthenticated",
                "message": "unknown mesh root",
            }))
            .unwrap_or_default();
        };
        let now = self.now();
        let valid_pres = match kind {
            "first" => matches!(
                identity::verify(root_spki, Some(pres_bytes), device_spki, now),
                Ok(m) if m.kind == CredentialKind::First
            ),
            "renew" => {
                identity::is_member_bundle(pres_bytes)
                    && (matches!(
                        identity::verify(root_spki, Some(pres_bytes), device_spki, now),
                        Ok(m) if m.kind == CredentialKind::Member
                    ) || matches!(
                        identity::verify(root_spki, Some(pres_bytes), device_spki, now),
                        Err(VerifyError::Expired)
                    ))
            }
            _ => false,
        };
        if !valid_pres {
            return serde_json::to_vec(&serde_json::json!({
                "type": "relay_error",
                "v": wire::VERSION,
                "code": "unauthenticated",
                "message": "invalid credential presentation",
            }))
            .unwrap_or_default();
        }
        let store_tenant = if tenant == root_fp {
            root_fp.to_string()
        } else {
            format!("{root_fp}/{tenant}")
        };
        let value = match self
            .request_authority(&store_tenant, root_fp, kind, device_spki, pres_bytes)
            .await
        {
            Ok(member_b64) => {
                let verified_member = manifest::strict_base64(&member_b64)
                    .ok()
                    .and_then(|b| manifest::member(root_spki, b, self.now()).ok())
                    .filter(|m| m.spki == device_spki);
                if verified_member.is_some() {
                    serde_json::json!({
                        "type": "relay_credential",
                        "v": wire::VERSION,
                        "member": member_b64,
                    })
                } else {
                    serde_json::json!({
                        "type": "relay_error",
                        "v": wire::VERSION,
                        "code": "refused",
                        "message": "mesh root returned an invalid credential",
                    })
                }
            }
            Err((code, msg)) => serde_json::json!({
                "type": "relay_error",
                "v": wire::VERSION,
                "code": code,
                "message": msg,
            }),
        };
        serde_json::to_vec(&value).unwrap_or_default()
    }

    async fn confirm_http_acks(
        &self,
        bound: &super::http_lease::HttpBoundLease,
        acks: &[String],
    ) -> usize {
        let mut confirmed = 0_usize;
        for ack_id in acks {
            if let Some(token) = self.http_leases.take_token(bound, ack_id) {
                if self.confirm(&bound.lease, token).await {
                    confirmed += 1;
                }
            }
        }
        confirmed
    }

    /// Makes a new receive the current one: applies its acks, then offers again
    /// whatever an earlier response carried without reaching the client.
    /// `None` means the lease is gone.
    async fn begin_http_receive(
        &self,
        bound: &super::http_lease::HttpBoundLease,
        acks: &[String],
    ) -> Option<super::http_lease::Receive> {
        let _claiming = bound.claiming.lock().await;
        self.confirm_http_acks(bound, acks).await;
        let receive = self.http_leases.begin_receive(bound)?;
        let released =
            tokio::time::timeout(RPC_TIME, self.store.release_unconfirmed(&bound.lease)).await;
        match http_store(released) {
            Err(HttpClaim::Lost) => None,
            // A busy Store leaves them for the next receive.
            _ => Some(receive),
        }
    }

    /// Claims at most one item. With `room`, an item that does not fit goes
    /// back to the queue; without it, any item is accepted.
    async fn claim_http_item(
        &self,
        bound: &super::http_lease::HttpBoundLease,
        receive: &super::http_lease::Receive,
        scan: &mut HttpScan,
        room: Option<usize>,
    ) -> HttpClaim {
        let _claiming = bound.claiming.lock().await;
        if bound.is_retired() || !self.policy.active(&bound.principal) {
            return HttpClaim::Lost;
        }
        if receive.is_superseded() || !self.http_leases.has_token_capacity(bound) {
            return HttpClaim::Done;
        }
        // 1. Authority requests (for root devices).
        if let Some(auth_rx) = &bound.auth_rx {
            if let Ok(mut rx) = auth_rx.try_lock() {
                if let Ok(req) = rx.try_recv() {
                    let push = wire::Push::AuthorityRequest(req);
                    let size = http_item_size(&push);
                    let item = super::http_api::PollItem { ack_id: None, push };
                    return HttpClaim::Item(Box::new(item), size);
                }
            }
        }
        // 2. Receipts first (same priority rule as WS push_outbound).
        let claimed = match self.claim_http_receipt(bound, scan).await {
            Ok(Some(claimed)) => Some(claimed),
            Ok(None) => match self.claim_http_delivery(bound, scan).await {
                Ok(claimed) => claimed,
                Err(end) => return end,
            },
            Err(end) => return end,
        };
        let Some((push, token)) = claimed else {
            return HttpClaim::Idle;
        };
        let refused = match http_store(
            tokio::time::timeout(
                RPC_TIME,
                self.store.authorize_outbound(&bound.lease, &token),
            )
            .await,
        ) {
            Ok(true) => {
                let size = http_item_size(&push);
                if room.is_some_and(|room| size > room) {
                    HttpClaim::Done
                } else if let Some(ack_id) = self.http_leases.register_token(bound, token.clone()) {
                    let ack_id = Some(ack_id);
                    let item = super::http_api::PollItem { ack_id, push };
                    return HttpClaim::Item(Box::new(item), size);
                } else {
                    HttpClaim::Lost
                }
            }
            // The session went offline or the message expired meanwhile.
            Ok(false) => HttpClaim::Idle,
            Err(end) => end,
        };
        let _ = tokio::time::timeout(RPC_TIME, self.store.release_claim(&bound.lease, token)).await;
        refused
    }

    async fn claim_http_receipt(
        &self,
        bound: &super::http_lease::HttpBoundLease,
        scan: &mut HttpScan,
    ) -> Result<Option<(wire::Push, OutboundToken)>, HttpClaim> {
        if Instant::now() < scan.receipt.resume_at {
            return Ok(None);
        }
        let candidates = http_store(
            tokio::time::timeout(
                RPC_TIME,
                self.store
                    .receipt_candidates(&bound.lease, scan.receipt.after_event_id),
            )
            .await,
        )?;
        let full_page = candidates.len() == RECEIPT_POLICY_PAGE;
        for candidate in candidates {
            let event_id = candidate.event_id;
            let allowed = self.policy.allows(
                &bound.principal,
                Action::Deliver {
                    origin: candidate.recipient_device_id.as_deref(),
                    target_device: bound.lease.device_id(),
                    target: candidate.to_session.as_deref(),
                    message_id: &candidate.message_id,
                    kind: DeliveryKind::DeviceReceipt,
                },
            );
            if allowed {
                let claim = self.store.claim_receipt(&bound.lease, candidate);
                if let Some(Outbound::Receipt(attempt)) =
                    http_store(tokio::time::timeout(RPC_TIME, claim).await)?
                {
                    scan.receipt.reset();
                    let push = wire::Push::try_from(&attempt).map_err(|_| HttpClaim::Lost)?;
                    return Ok(Some((push, attempt.token)));
                }
            }
            scan.receipt.after_event_id = Some(event_id);
        }
        if !full_page && scan.receipt.after_event_id.is_some() {
            scan.receipt.completed();
        }
        Ok(None)
    }

    async fn claim_http_delivery(
        &self,
        bound: &super::http_lease::HttpBoundLease,
        scan: &mut HttpScan,
    ) -> Result<Option<(wire::Push, OutboundToken)>, HttpClaim> {
        if Instant::now() < scan.delivery.resume_at {
            return Ok(None);
        }
        let candidates = http_store(
            tokio::time::timeout(
                RPC_TIME,
                self.store
                    .delivery_candidates(&bound.lease, scan.delivery.after.clone()),
            )
            .await,
        )?;
        let full_page = candidates.len() == DELIVERY_POLICY_PAGE;
        for candidate in candidates {
            let allowed = self.policy.allows(
                &bound.principal,
                Action::Deliver {
                    origin: Some(&candidate.origin_device_id),
                    target_device: bound.lease.device_id(),
                    target: Some(&candidate.to_session),
                    message_id: &candidate.message_id,
                    kind: DeliveryKind::Device,
                },
            );
            if allowed {
                let claim = self.store.claim_delivery(&bound.lease, candidate.clone());
                if let Some(Outbound::Delivery(attempt)) =
                    http_store(tokio::time::timeout(RPC_TIME, claim).await)?
                {
                    scan.delivery.reset();
                    return Ok(Some((wire::Push::from(&attempt), attempt.token)));
                }
            }
            scan.delivery.after = Some(candidate);
        }
        if !full_page && scan.delivery.after.is_some() {
            scan.delivery.completed();
        }
        Ok(None)
    }

    /// Waits for items and returns the first batch, or `None` once the lease
    /// is gone.
    async fn collect_http_items(
        &self,
        bound: &super::http_lease::HttpBoundLease,
        acks: &[String],
        max_items: usize,
        wait: Duration,
        shutdown: &watch::Receiver<Option<Instant>>,
    ) -> Option<Vec<super::http_api::PollItem>> {
        let Some(mut receive) = self.begin_http_receive(bound, acks).await else {
            self.end_http_lease(bound, shutdown).await;
            return None;
        };
        let deadline = Instant::now() + wait;
        let mut items = Vec::new();
        let mut bytes = 0_usize;
        let mut retired = bound.retired.clone();
        let mut stopping = shutdown.clone();
        let mut scan = HttpScan::new();
        loop {
            while items.len() < max_items {
                let room =
                    (!items.is_empty()).then(|| super::http_api::POLL_BUDGET.saturating_sub(bytes));
                match self.claim_http_item(bound, &receive, &mut scan, room).await {
                    HttpClaim::Item(item, size) => {
                        bytes = bytes.saturating_add(size);
                        items.push(*item);
                    }
                    HttpClaim::Idle => break,
                    HttpClaim::Done => return Some(items),
                    HttpClaim::Lost => {
                        self.end_http_lease(bound, shutdown).await;
                        return (!items.is_empty()).then_some(items);
                    }
                }
            }
            if !items.is_empty()
                || Instant::now() >= deadline
                || shutdown.borrow().is_some()
                || !self.http_leases.refresh(bound, self.http_lease_ttl)
            {
                return Some(items);
            }
            let sleep_for = super::http_api::POLL_INTERVAL
                .min(deadline.saturating_duration_since(Instant::now()));
            tokio::select! {
                biased;
                _ = retired.changed() => return Some(items),
                _ = stopping.changed() => return Some(items),
                _ = receive.superseded() => return Some(items),
                _ = tokio::time::sleep(sleep_for) => {},
            }
        }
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

fn full_body(bytes: Bytes) -> UnsyncBoxBody<Bytes, Infallible> {
    Full::new(bytes).boxed_unsync()
}

fn box_status(status: StatusCode) -> Response<UnsyncBoxBody<Bytes, Infallible>> {
    Response::builder()
        .status(status)
        .body(full_body(Bytes::new()))
        .unwrap_or_else(|_| Response::new(full_body(Bytes::new())))
}

/// Asks hyper to close the connection after this response.
fn closing(
    mut response: Response<UnsyncBoxBody<Bytes, Infallible>>,
) -> Response<UnsyncBoxBody<Bytes, Infallible>> {
    response
        .headers_mut()
        .insert(CONNECTION, HeaderValue::from_static("close"));
    response
}

fn http_item_size(push: &wire::Push) -> usize {
    serde_json::to_vec(push).map_or(usize::MAX, |bytes| {
        bytes.len().saturating_add(super::http_api::ITEM_OVERHEAD)
    })
}

async fn collect_limited(
    body: Incoming,
    limit: usize,
    deadline: Instant,
) -> Result<Bytes, StatusCode> {
    timeout_at(deadline, Limited::new(body, limit).collect())
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map(|collected| collected.to_bytes())
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)
}

fn bhttp_headers_to_hyper(fields: &[super::ohttp::bhttp::Field]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for field in fields {
        if let (Ok(name), Ok(value)) = (
            hyper::header::HeaderName::from_bytes(field.name.as_bytes()),
            HeaderValue::from_bytes(&field.value),
        ) {
            headers.append(name, value);
        }
    }
    headers
}

async fn hyper_to_bhttp_response(
    response: Response<UnsyncBoxBody<Bytes, Infallible>>,
) -> super::ohttp::bhttp::BhttpResponse {
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .map(|(n, v)| super::ohttp::bhttp::Field {
            name: n.as_str().to_string(),
            value: v.as_bytes().to_vec(),
        })
        .collect();
    let content = response
        .into_body()
        .collect()
        .await
        .map(|c| c.to_bytes().to_vec())
        .unwrap_or_default();
    super::ohttp::bhttp::BhttpResponse {
        status,
        headers,
        content,
    }
}

fn signed_json_response(
    identity: &super::config::RelayIdentity,
    req_nonce: &[u8],
    status: StatusCode,
    payload: Vec<u8>,
) -> Response<UnsyncBoxBody<Bytes, Infallible>> {
    let Ok(sig) = super::http_auth::sign_response(identity, req_nonce, status.as_u16(), &payload)
    else {
        return box_status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let mut response = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .header(CACHE_CONTROL, "private, no-store")
        .body(full_body(Bytes::from(payload)))
        .unwrap_or_else(|_| box_status(StatusCode::INTERNAL_SERVER_ERROR));
    super::http_api::insert_str(
        response.headers_mut(),
        super::http_api::HDR_SPKI.clone(),
        &super::http_auth::encode_b64(identity.spki()),
    );
    super::http_api::insert_str(
        response.headers_mut(),
        super::http_api::HDR_RELAY_SIG.clone(),
        &super::http_auth::encode_b64(&sig),
    );
    response
}

/// Known-length reply to a chunked request, used for everything but a stream.
async fn chunked_encapsulated(
    server: &super::ohttp::chunked::ChunkedServer,
    response: Response<UnsyncBoxBody<Bytes, Infallible>>,
) -> Response<UnsyncBoxBody<Bytes, Infallible>> {
    use super::http_api;
    use super::ohttp::bhttp;
    let Ok(enc) = bhttp::encode_response(&hyper_to_bhttp_response(response).await) else {
        return box_status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    match server.encapsulate_response(&enc) {
        Ok(wire) => Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, http_api::CT_OHTTP_CHUNKED_RES)
            .header(CACHE_CONTROL, "private, no-store")
            .body(full_body(Bytes::from(wire)))
            .unwrap_or_else(|_| box_status(StatusCode::INTERNAL_SERVER_ERROR)),
        Err(_) => box_status(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

fn encode_signed_stream_item(
    identity: &super::config::RelayIdentity,
    req_nonce: &[u8],
    seq: u64,
    ack_id: Option<String>,
    push: wire::Push,
) -> Result<Vec<u8>, ()> {
    let item_bytes =
        super::http_api::stream_item_signing_bytes(seq, &ack_id, &push).map_err(|_| ())?;
    let sig = super::http_auth::sign_stream_item(identity, req_nonce, seq, &item_bytes)
        .map_err(|_| ())?;
    let frame = super::http_api::StreamFrame::Item {
        seq,
        ack_id,
        push: Box::new(push),
        sig: super::http_auth::encode_b64(&sig),
    };
    let mut line = serde_json::to_vec(&frame).map_err(|_| ())?;
    line.push(b'\n');
    Ok(line)
}

fn encode_signed_stream_eof(
    identity: &super::config::RelayIdentity,
    req_nonce: &[u8],
    seq: u64,
) -> Result<Vec<u8>, ()> {
    let eof_bytes = super::http_api::stream_eof_signing_bytes(seq).map_err(|_| ())?;
    let sig = super::http_auth::sign_stream_item(identity, req_nonce, seq, &eof_bytes)
        .map_err(|_| ())?;
    let frame = super::http_api::StreamFrame::Eof {
        seq,
        sig: super::http_auth::encode_b64(&sig),
    };
    let mut line = serde_json::to_vec(&frame).map_err(|_| ())?;
    line.push(b'\n');
    Ok(line)
}
