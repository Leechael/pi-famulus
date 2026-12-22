//! Short-TTL HTTP/OHTTP connection leases backed by existing Store `ConnectionLease`
//! fencing (zero SQLite schema changes).

use super::policy::Principal;
use super::store::{ConnectionId, ConnectionLease, OutboundToken};
use super::wire::AuthorityRequest;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex};
use tokio::time::Instant;

pub(crate) const HTTP_LEASE_TTL: Duration = Duration::from_secs(60);
const MAX_PENDING_TOKENS: usize = 256;

#[derive(Clone)]
pub(crate) struct HttpBoundLease {
    pub id: ConnectionId,
    pub lease: ConnectionLease,
    pub principal: Principal,
    pub authority: bool,
    pub retired: watch::Receiver<bool>,
    pub auth_rx: Option<Arc<AsyncMutex<mpsc::Receiver<AuthorityRequest>>>>,
    pub expires_at: Instant,
    pending_tokens: HashMap<String, OutboundToken>,
}

impl HttpBoundLease {
    pub(crate) fn new(
        id: ConnectionId,
        lease: ConnectionLease,
        principal: Principal,
        authority: bool,
        retired: watch::Receiver<bool>,
        auth_rx: Option<mpsc::Receiver<AuthorityRequest>>,
        ttl: Duration,
    ) -> Self {
        Self {
            id,
            lease,
            principal,
            authority,
            retired,
            auth_rx: auth_rx.map(|rx| Arc::new(AsyncMutex::new(rx))),
            expires_at: Instant::now() + ttl,
            pending_tokens: HashMap::new(),
        }
    }

    pub(crate) fn is_retired(&self) -> bool {
        *self.retired.borrow()
    }
}

pub(crate) struct HttpLeaseTable {
    inner: Mutex<HashMap<(String, String), HttpBoundLease>>,
}

impl HttpLeaseTable {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn get(&self, tenant: &str, device: &str) -> Option<HttpBoundLease> {
        let inner = self.inner.lock().ok()?;
        let entry = inner.get(&(tenant.to_string(), device.to_string()))?;
        if entry.is_retired() {
            return None;
        }
        Some(entry.clone())
    }

    pub(crate) fn insert(
        &self,
        tenant: String,
        device: String,
        bound: HttpBoundLease,
    ) -> Option<HttpBoundLease> {
        let mut inner = self.inner.lock().ok()?;
        inner.insert((tenant, device), bound)
    }

    pub(crate) fn refresh(&self, tenant: &str, device: &str, now: Instant, ttl: Duration) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        if let Some(entry) = inner.get_mut(&(tenant.to_string(), device.to_string())) {
            if entry.is_retired() {
                return false;
            }
            entry.expires_at = now + ttl;
            true
        } else {
            false
        }
    }

    pub(crate) fn register_token(
        &self,
        tenant: &str,
        device: &str,
        id: &ConnectionId,
        token: OutboundToken,
    ) -> Option<String> {
        let mut inner = self.inner.lock().ok()?;
        let entry = inner.get_mut(&(tenant.to_string(), device.to_string()))?;
        if &entry.id != id || entry.is_retired() || entry.pending_tokens.len() >= MAX_PENDING_TOKENS
        {
            return None;
        }
        let ack_id = uuid::Uuid::new_v4().to_string();
        entry.pending_tokens.insert(ack_id.clone(), token);
        Some(ack_id)
    }

    pub(crate) fn take_token(
        &self,
        tenant: &str,
        device: &str,
        id: &ConnectionId,
        ack_id: &str,
    ) -> Option<OutboundToken> {
        let mut inner = self.inner.lock().ok()?;
        let entry = inner.get_mut(&(tenant.to_string(), device.to_string()))?;
        if &entry.id != id || entry.is_retired() {
            return None;
        }
        entry.pending_tokens.remove(ack_id)
    }

    pub(crate) fn take_stale(&self, now: Instant) -> Vec<HttpBoundLease> {
        let Ok(mut inner) = self.inner.lock() else {
            return Vec::new();
        };
        let keys: Vec<_> = inner
            .iter()
            .filter(|(_, v)| v.expires_at <= now || v.is_retired())
            .map(|(k, _)| k.clone())
            .collect();
        keys.into_iter().filter_map(|k| inner.remove(&k)).collect()
    }

    pub(crate) fn drain_all(&self) -> Vec<HttpBoundLease> {
        let Ok(mut inner) = self.inner.lock() else {
            return Vec::new();
        };
        inner.drain().map(|(_, v)| v).collect()
    }
}
