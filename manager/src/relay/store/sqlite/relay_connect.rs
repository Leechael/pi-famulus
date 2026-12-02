use super::*;
use tokio::sync::{oneshot, Semaphore};
use tokio::time::Instant;

#[derive(Default)]
pub(in crate::relay) struct Faults {
    pub(in crate::relay) connect: Pause,
    pub(in crate::relay) ready_write: Pause,
}

type Barrier = (oneshot::Sender<()>, oneshot::Receiver<bool>);

#[derive(Default)]
pub(in crate::relay) struct Pause(Mutex<Option<Barrier>>);

impl Pause {
    #[cfg(test)]
    pub(in crate::relay) fn arm(&self) -> (oneshot::Receiver<()>, oneshot::Sender<bool>) {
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

    pub(in crate::relay) async fn pass(&self) -> bool {
        let barrier = self.0.lock().unwrap().take();
        if let Some((arrived, release)) = barrier {
            let _ = arrived.send(());
            return release.await.unwrap_or(false);
        }
        true
    }
}

/// Bounds the blocking SQLite handoffs even if their async waiters time out.
/// An already-running SQLite call owns the process lock until it returns.
pub(in crate::relay) struct RelayStore {
    db: SqliteStore,
    worker: Arc<Semaphore>,
    pub(in crate::relay) faults: Arc<Faults>,
}

impl RelayStore {
    pub(in crate::relay) fn new(mut db: SqliteStore, faults: Arc<Faults>) -> Self {
        let worker = Arc::new(Semaphore::new(1));
        db.relay_worker = Some(worker.clone());
        Self { db, worker, faults }
    }

    pub(in crate::relay) fn sqlite(&self) -> &SqliteStore {
        &self.db
    }

    pub(in crate::relay) async fn claim_delivery(
        &self,
        lease: &ConnectionLease,
    ) -> Result<Option<Outbound>, StoreError> {
        Ok(self.db.claim(lease, 1, 0, false).await?.pop())
    }

    pub(in crate::relay) async fn claim_receipt(
        &self,
        lease: &ConnectionLease,
    ) -> Result<Option<Outbound>, StoreError> {
        Ok(self.db.claim(lease, 0, 1, true).await?.pop())
    }

    /// Recheck immediately before starting the writer while the actor holds
    /// the principal slot, so a replacement cannot commit during the write.
    pub(in crate::relay) async fn authorize_outbound(
        &self,
        lease: &ConnectionLease,
        token: &OutboundToken,
    ) -> Result<bool, StoreError> {
        let lease = lease.clone();
        let token = token.clone();
        let clock = self.db.clock.clone();
        self.db
            .run(move |db| {
                timed_transaction(db, &clock, |tx, now| {
                    verify_lease(tx, &lease)?;
                    if now >= checked_i64(lease.credential.not_after_ms)? {
                        return Err(StoreError::CredentialExpired);
                    }
                    if token.tenant_id != lease.tenant_id
                        || token.generation != lease.generation
                        || token.nonce != lease.nonce
                    {
                        return Err(StoreError::StaleConnection);
                    }
                    if token.kind == TokenKind::ReceiptPush {
                        return Ok(token.origin_device_id == lease.device_id);
                    }
                    if token.kind != TokenKind::Delivery {
                        return Err(StoreError::InvalidInput);
                    }
                    tx.query_row(
                        "SELECT EXISTS (
                    SELECT 1 FROM messages m JOIN sessions s
                      ON s.tenant_id = m.tenant_id AND s.session_id = m.to_session_id
                    WHERE m.tenant_id = ?1 AND m.message_id = ?2 AND m.origin_device_id = ?3
                      AND m.to_device_id = ?4 AND s.owner_device_id = ?4 AND s.online = 1
                      AND m.delivery_claim_generation = ?5 AND m.delivery_claim_nonce = ?6
                      AND m.expires_at_ms > ?7)",
                        params![
                            lease.tenant_id,
                            token.message_id,
                            token.origin_device_id,
                            lease.device_id,
                            checked_i64(lease.generation)?,
                            lease.nonce.as_slice(),
                            now
                        ],
                        |row| row.get(0),
                    )
                    .map_err(map_sql_error)
                })
            })
            .await
    }

    pub(in crate::relay) async fn receipt_candidate(
        &self,
        lease: &ConnectionLease,
        route: recipient_receipt::Route,
    ) -> Result<recipient_receipt::Candidate, StoreError> {
        use recipient_receipt::{Binding, Candidate};
        let lease = lease.clone();
        let clock = self.db.clock.clone();
        self.db.run(move |db| timed_transaction(db, &clock, |tx, now| {
            verify_lease(tx, &lease)?;
            if now >= checked_i64(lease.credential.not_after_ms)? {
                return Err(StoreError::CredentialExpired);
            }
            let (to_session, commitment): (String, Vec<u8>) = tx.query_row(
                "SELECT to_session_id, envelope_commitment FROM messages
                 WHERE tenant_id = ?1 AND origin_device_id = ?2 AND message_id = ?3 AND to_device_id = ?4",
                params![lease.tenant_id, route.origin_device_id, route.message_id, lease.device_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional().map_err(map_sql_error)?.ok_or(StoreError::NotFound)?;
            Ok(Candidate {
                lease: lease.clone(),
                binding: Binding {
                    root: lease.tenant_id.clone(),
                    origin_device_id: route.origin_device_id.clone(),
                    recipient_device_id: lease.device_id.clone(),
                    to_session,
                    message_id: route.message_id.clone(),
                    envelope_commitment: commitment.try_into().map_err(|_| StoreError::Corrupt)?,
                },
            })
        })).await
    }

    /// No mutation is visible until the actor grants commit. Losing the async
    /// waiter before permission rolls back, even if SQLite was already running.
    /// After permission, an abandoned committed result is disconnected by the
    /// same blocking job while it still owns the database and its worker slot.
    pub(in crate::relay) async fn connect(
        &self,
        device: AuthenticatedDevice,
        id: ConnectionId,
        prepared: oneshot::Sender<oneshot::Sender<()>>,
        deadline: Instant,
    ) -> Result<ConnectionLease, StoreError> {
        if !self.faults.connect.pass().await {
            return Err(StoreError::Unavailable);
        }
        let bounds = connect_bounds(&device, &id)?;
        let permit = self
            .worker
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| StoreError::Unavailable)?;
        let inner = self.db.inner.clone();
        let clock = self.db.clock.clone();
        let (report, result) = oneshot::channel();
        let (received, delivery) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let Ok(mut db) = inner.connection.lock() else {
                return;
            };
            let mut prepared = Some(prepared);
            let result = run_with_busy_retry(&mut db, |db| {
                // `run_with_busy_retry` can retry preparation on BUSY, but never
                // resume a transaction after exposing its one-shot grant.
                let Some(sender) = prepared.as_ref() else {
                    return Err(StoreError::Unavailable);
                };
                if sender.is_closed() || Instant::now() >= deadline {
                    return Err(StoreError::Unavailable);
                }
                let tx = db
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(map_sql_error)?;
                let now = checked_i64(clock.now_ms())?.max(store_time_floor(&tx)?);
                let lease = connect_device(&tx, now, &device, &id, bounds)?;
                tx.execute("UPDATE trusted_store_time SET floor_ms = ?1 WHERE singleton = 1 AND floor_ms < ?1", [now])
                    .map_err(map_sql_error)?;
                let (commit, granted) = oneshot::channel();
                prepared
                    .take()
                    .expect("one connect grant")
                    .send(commit)
                    .map_err(|_| StoreError::Unavailable)?;
                granted
                    .blocking_recv()
                    .map_err(|_| StoreError::Unavailable)?;
                if Instant::now() >= deadline || checked_i64(clock.now_ms())? >= bounds.1 {
                    return Err(StoreError::CredentialExpired);
                }
                tx.commit().map_err(map_sql_error)?;
                Ok(lease)
            });
            let undelivered = result.as_ref().ok().cloned();
            if report.send(result).is_err() || delivery.blocking_recv().is_err() {
                let Some(lease) = undelivered else { return };
                let _ = run_with_busy_retry(&mut db, |db| {
                    disconnect_device(db, &lease, checked_i64(clock.now_ms())?)
                });
            }
        });
        let lease = result.await.map_err(|_| StoreError::Unavailable)??;
        let _ = received.send(());
        Ok(lease)
    }

    pub(in crate::relay) async fn disconnect(
        &self,
        lease: &ConnectionLease,
        deadline: Instant,
    ) -> Result<(), StoreError> {
        let permit = self
            .worker
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| StoreError::Unavailable)?;
        let inner = self.db.inner.clone();
        let lease = lease.clone();
        let now = checked_i64(self.db.clock.now_ms())?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut db = inner.connection.lock().map_err(|_| StoreError::Corrupt)?;
            run_with_busy_retry(&mut db, |db| {
                if Instant::now() >= deadline {
                    return Err(StoreError::Unavailable);
                }
                disconnect_device(db, &lease, now)
            })
        })
        .await
        .map_err(|_| StoreError::Unavailable)?
    }
}
