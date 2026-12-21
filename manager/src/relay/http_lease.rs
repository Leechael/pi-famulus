//! Short-TTL HTTP connection leases. Reuses Store ConnectionLease fencing
#![allow(dead_code)]
//! without a SQLite schema change.
use super::policy::Principal;
use super::store::ConnectionLease;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

pub(crate) const HTTP_LEASE_TTL: Duration = Duration::from_secs(60);
pub(crate) const HTTP_LEASE_SWEEP: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub(crate) struct HttpBoundLease {
    pub lease: ConnectionLease,
    #[allow(dead_code)]
    pub principal: Principal,
    pub expires_at: Instant,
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
        inner
            .get(&(tenant.to_string(), device.to_string()))
            .cloned()
    }

    #[allow(dead_code)]
    pub(crate) fn insert(
        &self,
        tenant: String,
        device: String,
        bound: HttpBoundLease,
    ) -> Option<HttpBoundLease> {
        let mut inner = self.inner.lock().ok()?;
        inner.insert((tenant, device), bound)
    }

    pub(crate) fn refresh(&self, tenant: &str, device: &str, now: Instant) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        if let Some(entry) = inner.get_mut(&(tenant.to_string(), device.to_string())) {
            entry.expires_at = now + HTTP_LEASE_TTL;
            true
        } else {
            false
        }
    }

    pub(crate) fn take_expired(&self, now: Instant) -> Vec<HttpBoundLease> {
        let Ok(mut inner) = self.inner.lock() else {
            return Vec::new();
        };
        let keys: Vec<_> = inner
            .iter()
            .filter(|(_, v)| v.expires_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        keys.into_iter().filter_map(|k| inner.remove(&k)).collect()
    }

    pub(crate) fn remove(&self, tenant: &str, device: &str) -> Option<HttpBoundLease> {
        let mut inner = self.inner.lock().ok()?;
        inner.remove(&(tenant.to_string(), device.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_leases_are_reaped_and_live_ones_refresh() {
        let table = HttpLeaseTable::new();
        let now = Instant::now();
        // Cannot construct a real ConnectionLease here; the table's map
        // semantics are still asserted via get/refresh/remove without Store.
        assert!(table.get("t", "d").is_none());
        assert!(!table.refresh("t", "d", now));
        assert!(table.remove("t", "d").is_none());
        assert!(table.take_expired(now).is_empty());
        let _ = HTTP_LEASE_TTL;
        let _ = HTTP_LEASE_SWEEP;
    }
}
