//! HTTP/OHTTP client sessions backed by the Store's fenced `ConnectionLease`
//! (zero SQLite schema changes).
//!
//! One lease is one client session. Only `/relay/v2/open` creates a lease; every
//! other request names it in the signed `x-relay-lease` header. A request whose
//! lease is not the live one gets a signed `409`, so the client redials and
//! republishes its snapshot instead of looking connected while offline.
//!
//! Within a lease, one receive (`poll` or `stream`) is current. Starting the
//! next one first applies its acks; whatever is still unconfirmed was in a
//! response the client never got, and its claim is released for redelivery.
//! Redelivery may duplicate a message; the recipient's durable ingress ledger
//! settles each message once, as it already does across WebSocket reconnects.
//!
//! | Trigger | Lease | Claims and tokens |
//! |---|---|---|
//! | `open` | new lease is live, any previous HTTP or WebSocket session retires | all claims of the device released, sessions offline until a snapshot |
//! | `rpc` | must be live, TTL refreshed | unchanged |
//! | `ack` | must be live, TTL refreshed | named tokens confirmed |
//! | `poll` / `stream` starts | must be live, TTL refreshed, older receive superseded | named tokens confirmed, all other unconfirmed claims released |
//! | item claimed | live, receive still current | claim and token created together, or the claim is released |
//! | message expired or its session went offline between claim and authorization | live | claim released, not counted against `max_deliveries` |
//! | receive window full (tokens, bytes or `max_deliveries`) | live | response ends; the rest waits for the next receive |
//! | session `paused` or `max_deliveries: 0` | live | its deliveries stay queued unclaimed; other sessions, receipts and authority requests flow |
//! | delivery budget used up | live | nothing claimed; the receive tries again shortly |
//! | receive refused (`425`, `429`, `503`) | live | unchanged; the client repeats its acks |
//! | response lost, client continues | live | released by the next receive |
//! | client exits silently | live until the TTL sweep | released by the sweep |
//! | TTL sweep, or Store reports the lease stale | removed, later requests get `409` | released, sessions offline, even if the client hangs up meanwhile |
//! | WebSocket admission of the device | retired, later requests get `409` | released by that admission |
//! | credential or authority flag differs from `open` | rejected with `409`, lease unaffected | unchanged |
//! | credential expired or principal deactivated | rejected with `401`, removed by the sweep | released by the sweep |
//! | another `open` fails in the Store | retired, later requests get `409` | released by the sweep |
//! | relay shutdown | drained | released |
//! | relay restart | table empty, every old lease gets `409` | Store recovery releases all claims |

use super::policy::Principal;
use super::store::{ConnectionId, ConnectionLease, OutboundToken};
use super::wire::AuthorityRequest;
use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

// deferred: explicit close on client exit | impact: a client that exits silently holds one `admitted` slot, and its sessions look online, for up to 60 s | trigger: capacity refusals or stale presence reported after client restarts
pub(crate) const HTTP_LEASE_TTL: Duration = Duration::from_secs(60);
/// Unacknowledged items one receive may have outstanding.
pub(crate) const MAX_PENDING_TOKENS: usize = 256;

/// Receives one device may have open, including responses it has not read yet.
/// Reconnecting after a lost response needs a second one for a moment.
const DEVICE_RECEIVES: usize = 4;
/// Unsent deliveries of one device, in the relay's budget unit.
const DEVICE_DELIVERY_KIB: usize = 9 * 1024;
/// Other answers of one device that are safe from eviction until written. A
/// client has one RPC, one ack and one `open` in flight, some twice after a
/// reconnect. The largest answer a client accepts has 5 MiB.
const DEVICE_REPLIES: usize = 8;
const DEVICE_REPLY_KIB: usize = 6 * 1024;
/// A connection costs about this much, however short the answer.
const MIN_REPLY_KIB: usize = 64;

/// Limits that survive reopening the lease.
pub(crate) struct HttpDevice {
    pub receives: Arc<Semaphore>,
    pub delivery_kib: Arc<Semaphore>,
    replies: Arc<Semaphore>,
    reply_kib: Arc<Semaphore>,
}

impl HttpDevice {
    pub(crate) fn new() -> Self {
        Self {
            receives: Arc::new(Semaphore::new(DEVICE_RECEIVES)),
            delivery_kib: Arc::new(Semaphore::new(DEVICE_DELIVERY_KIB)),
            replies: Arc::new(Semaphore::new(DEVICE_REPLIES)),
            reply_kib: Arc::new(Semaphore::new(DEVICE_REPLY_KIB)),
        }
    }

    /// Room for one answer within the limits of this device and in `shared`,
    /// which all devices use. Together with the deliveries it stays below what
    /// the listener may buffer, so uploads always find some room.
    pub(crate) fn reserve_reply(
        &self,
        shared: &Arc<Semaphore>,
        kib: usize,
    ) -> Option<[OwnedSemaphorePermit; 3]> {
        let kib = u32::try_from(kib.max(MIN_REPLY_KIB)).ok()?;
        Some([
            self.replies.clone().try_acquire_owned().ok()?,
            self.reply_kib.clone().try_acquire_many_owned(kib).ok()?,
            shared.clone().try_acquire_many_owned(kib).ok()?,
        ])
    }
}

#[derive(Clone)]
pub(crate) struct HttpBoundLease {
    pub id: ConnectionId,
    pub lease: ConnectionLease,
    pub principal: Principal,
    pub authority: bool,
    pub retired: watch::Receiver<bool>,
    pub auth_rx: Option<Arc<AsyncMutex<mpsc::Receiver<AuthorityRequest>>>>,
    /// Makes claim + token registration atomic with respect to a new receive.
    pub claiming: Arc<AsyncMutex<()>>,
    pub device: Arc<HttpDevice>,
    /// Set once an RPC of this lease asks to be told the directory revision.
    pub watch: Arc<AsyncMutex<Option<super::serve::Watch>>>,
    /// The registry only holds principal slots weakly. Dropping the slot frees
    /// its admission capacity and closes `retired`.
    _slot: Arc<dyn Any + Send + Sync>,
}

impl HttpBoundLease {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: ConnectionId,
        lease: ConnectionLease,
        principal: Principal,
        authority: bool,
        retired: watch::Receiver<bool>,
        auth_rx: Option<mpsc::Receiver<AuthorityRequest>>,
        device: Arc<HttpDevice>,
        slot: Arc<dyn Any + Send + Sync>,
    ) -> Self {
        Self {
            id,
            lease,
            principal,
            authority,
            retired,
            auth_rx: auth_rx.map(|rx| Arc::new(AsyncMutex::new(rx))),
            claiming: Arc::new(AsyncMutex::new(())),
            device,
            watch: Arc::default(),
            _slot: slot,
        }
    }

    pub(crate) fn is_retired(&self) -> bool {
        ended(&self.retired)
    }

    fn key(&self) -> (String, String) {
        (
            self.principal.store_tenant(),
            self.lease.device_id().to_string(),
        )
    }
}

/// A closed channel means the actor slot is gone without a successor, for
/// example because the Store failed while a new session was opening.
fn ended(retired: &watch::Receiver<bool>) -> bool {
    *retired.borrow() || retired.has_changed().is_err()
}

/// The right to claim items for one poll or stream response.
#[derive(Clone)]
pub(crate) struct Receive {
    epoch: u64,
    current: watch::Receiver<u64>,
}

impl Receive {
    pub(crate) fn is_superseded(&self) -> bool {
        self.current.has_changed().is_err() || *self.current.borrow() != self.epoch
    }

    /// Resolves once a newer receive starts or the lease is removed.
    pub(crate) async fn superseded(&mut self) {
        while !self.is_superseded() {
            if self.current.changed().await.is_err() {
                return;
            }
        }
    }
}

struct Entry {
    bound: HttpBoundLease,
    expires_at: Instant,
    receive: watch::Sender<u64>,
    pending: HashMap<String, OutboundToken>,
}

pub(crate) struct HttpLeaseTable {
    inner: Mutex<HashMap<(String, String), Entry>>,
}

impl HttpLeaseTable {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// Runs `f` on the entry only while `bound` is still the live lease.
    fn live<R>(&self, bound: &HttpBoundLease, f: impl FnOnce(&mut Entry) -> R) -> Option<R> {
        let mut inner = self.inner.lock().ok()?;
        let entry = inner.get_mut(&bound.key())?;
        (entry.bound.id == bound.id && !entry.bound.is_retired()).then(|| f(entry))
    }

    pub(crate) fn get(&self, tenant: &str, device: &str, id: &str) -> Option<HttpBoundLease> {
        let inner = self.inner.lock().ok()?;
        let entry = inner.get(&(tenant.to_string(), device.to_string()))?;
        (entry.bound.id.0 == id && !entry.bound.is_retired()).then(|| entry.bound.clone())
    }

    pub(crate) fn insert(&self, bound: HttpBoundLease, ttl: Duration) -> Option<HttpBoundLease> {
        let mut inner = self.inner.lock().ok()?;
        let entry = Entry {
            expires_at: Instant::now() + ttl,
            receive: watch::channel(0).0,
            pending: HashMap::new(),
            bound,
        };
        inner.insert(entry.bound.key(), entry).map(|old| old.bound)
    }

    pub(crate) fn refresh(&self, bound: &HttpBoundLease, ttl: Duration) -> bool {
        self.live(bound, |entry| entry.expires_at = Instant::now() + ttl)
            .is_some()
    }

    /// Supersedes any older receive and forgets its unacknowledged tokens. The
    /// caller holds `claiming` and releases the matching Store claims.
    pub(crate) fn begin_receive(&self, bound: &HttpBoundLease) -> Option<Receive> {
        self.live(bound, |entry| {
            entry.pending.clear();
            entry.receive.send_modify(|epoch| *epoch += 1);
            Receive {
                epoch: *entry.receive.borrow(),
                current: entry.receive.subscribe(),
            }
        })
    }

    pub(crate) fn has_token_capacity(&self, bound: &HttpBoundLease) -> bool {
        self.live(bound, |entry| entry.pending.len() < MAX_PENDING_TOKENS)
            .unwrap_or(false)
    }

    pub(crate) fn register_token(
        &self,
        bound: &HttpBoundLease,
        token: OutboundToken,
    ) -> Option<String> {
        self.live(bound, |entry| {
            let ack_id = uuid::Uuid::new_v4().to_string();
            entry.pending.insert(ack_id.clone(), token);
            ack_id
        })
    }

    pub(crate) fn take_token(&self, bound: &HttpBoundLease, ack_id: &str) -> Option<OutboundToken> {
        self.live(bound, |entry| entry.pending.remove(ack_id))
            .flatten()
    }

    /// Removes exactly this lease; a replacement is left alone.
    pub(crate) fn remove(&self, bound: &HttpBoundLease) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        let key = bound.key();
        if inner
            .get(&key)
            .is_some_and(|entry| entry.bound.id == bound.id)
        {
            inner.remove(&key);
            return true;
        }
        false
    }

    pub(crate) fn take_stale(&self, now: Instant) -> Vec<HttpBoundLease> {
        let Ok(mut inner) = self.inner.lock() else {
            return Vec::new();
        };
        let keys: Vec<_> = inner
            .iter()
            .filter(|(_, entry)| entry.expires_at <= now || entry.bound.is_retired())
            .map(|(key, _)| key.clone())
            .collect();
        keys.into_iter()
            .filter_map(|key| inner.remove(&key).map(|entry| entry.bound))
            .collect()
    }

    pub(crate) fn drain_all(&self) -> Vec<HttpBoundLease> {
        let Ok(mut inner) = self.inner.lock() else {
            return Vec::new();
        };
        inner.drain().map(|(_, entry)| entry.bound).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_answers_of_one_device_are_bounded() {
        let shared = Arc::new(Semaphore::new(32 * 1024));
        let reserve = |device: &HttpDevice, kib| device.reserve_reply(&shared, kib);
        let device = HttpDevice::new();
        let small: Vec<_> = (0..9).filter_map(|_| reserve(&device, 1)).collect();
        assert_eq!(small.len(), DEVICE_REPLIES);
        assert!(reserve(&HttpDevice::new(), 1).is_some());
        drop(small);
        let largest = reserve(&device, 5 * 1024).expect("the largest answer fits");
        assert!(reserve(&device, 2 * 1024).is_none(), "too many bytes");
        drop(largest);
        assert!(reserve(&device, 2 * 1024).is_some());
        assert_eq!(shared.available_permits(), 32 * 1024, "all returned");
    }

    #[test]
    fn a_lease_whose_actor_slot_vanished_has_ended() {
        let (retire, retired) = watch::channel(false);
        assert!(!ended(&retired));
        drop(retire);
        assert!(ended(&retired), "receives would return at once forever");

        let (retire, retired) = watch::channel(false);
        retire.send_replace(true);
        assert!(ended(&retired));
    }
}
