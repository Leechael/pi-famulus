use super::*;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use tokio::sync::{oneshot, Semaphore};
use tokio::time::Instant;

#[cfg(test)]
#[derive(Default)]
pub(in crate::relay) struct Faults {
    pub(in crate::relay) connect: Pause,
    pub(in crate::relay) connect_canceled: BlockingPause,
    pub(in crate::relay) ready_write: Pause,
    pub(in crate::relay) delivery_candidates: Pause,
    pub(in crate::relay) claim_delivery: Pause,
    pub(in crate::relay) authorize_outbound: Pause,
    pub(in crate::relay) receipt_candidates: Pause,
    pub(in crate::relay) receipt_candidate_calls: AtomicU64,
}

#[cfg(test)]
type Barrier = (oneshot::Sender<()>, oneshot::Receiver<bool>);

pub(in crate::relay) const DELIVERY_POLICY_PAGE: usize = 64;
pub(in crate::relay) const RECEIPT_POLICY_PAGE: usize = 64;

pub(in crate::relay) fn delivery_candidates_sql(after: bool) -> &'static str {
    if after {
        concat!(
            "SELECT messages.message_id, messages.origin_device_id, messages.to_session_id, messages.created_at_ms
             FROM messages JOIN sessions
               ON sessions.tenant_id = messages.tenant_id AND sessions.session_id = messages.to_session_id
             WHERE messages.tenant_id = ?1 AND messages.to_device_id = ?2
               AND sessions.owner_device_id = ?2 AND sessions.online = 1
               AND messages.status IN ",
            undelivered_statuses!(),
            " AND messages.expires_at_ms > ?3
               AND messages.delivery_claim_generation IS NULL
               AND (messages.created_at_ms, messages.message_id, messages.origin_device_id) > (?4, ?5, ?6)
               AND messages.to_session_id NOT IN (SELECT value FROM json_each(?8))
             ORDER BY messages.created_at_ms, messages.message_id, messages.origin_device_id LIMIT ?7",
        )
    } else {
        concat!(
            "SELECT messages.message_id, messages.origin_device_id, messages.to_session_id, messages.created_at_ms
             FROM messages JOIN sessions
               ON sessions.tenant_id = messages.tenant_id AND sessions.session_id = messages.to_session_id
             WHERE messages.tenant_id = ?1 AND messages.to_device_id = ?2
               AND sessions.owner_device_id = ?2 AND sessions.online = 1
               AND messages.status IN ",
            undelivered_statuses!(),
            " AND messages.expires_at_ms > ?3
               AND messages.delivery_claim_generation IS NULL
               AND messages.to_session_id NOT IN (SELECT value FROM json_each(?5))
             ORDER BY messages.created_at_ms, messages.message_id, messages.origin_device_id LIMIT ?4",
        )
    }
}

pub(in crate::relay) fn receipt_candidates_sql(after: bool) -> &'static str {
    if after {
        concat!(
            "SELECT events.id, events.message_id,
                    CASE WHEN events.recipient_proof IS NOT NULL THEN messages.to_device_id END,
                    CASE WHEN events.recipient_proof IS NOT NULL THEN messages.to_session_id END
             FROM message_events events JOIN messages
               ON messages.tenant_id = events.tenant_id AND messages.message_id = events.message_id
              AND messages.origin_device_id = events.origin_device_id
             WHERE events.tenant_id = ?1 AND events.origin_device_id = ?2
               AND messages.origin_device_id = ?2
               AND NOT (messages.status IN ",
            undelivered_statuses!(),
            " AND messages.expires_at_ms <= ?3)
               AND events.id > messages.receipt_cursor_event_id
               AND events.receipt_claim_generation IS NULL
               AND events.id > ?4
               AND events.id = (SELECT MIN(next.id) FROM message_events next
                 WHERE next.tenant_id = events.tenant_id AND next.message_id = events.message_id
                   AND next.origin_device_id = events.origin_device_id
                   AND next.id > messages.receipt_cursor_event_id
                   AND NOT (next.receipt_claim_generation IS NULL AND
                     ((next.status = 'expired' AND messages.status IN ('delivered','read'))
                      OR next.status = 'accepted')))
             ORDER BY events.id LIMIT ?5",
        )
    } else {
        concat!(
            "SELECT events.id, events.message_id,
                    CASE WHEN events.recipient_proof IS NOT NULL THEN messages.to_device_id END,
                    CASE WHEN events.recipient_proof IS NOT NULL THEN messages.to_session_id END
             FROM message_events events JOIN messages
               ON messages.tenant_id = events.tenant_id AND messages.message_id = events.message_id
              AND messages.origin_device_id = events.origin_device_id
             WHERE events.tenant_id = ?1 AND events.origin_device_id = ?2
               AND messages.origin_device_id = ?2
               AND NOT (messages.status IN ",
            undelivered_statuses!(),
            " AND messages.expires_at_ms <= ?3)
               AND events.id > messages.receipt_cursor_event_id
               AND events.receipt_claim_generation IS NULL
               AND events.id = (SELECT MIN(next.id) FROM message_events next
                 WHERE next.tenant_id = events.tenant_id AND next.message_id = events.message_id
                   AND next.origin_device_id = events.origin_device_id
                   AND next.id > messages.receipt_cursor_event_id
                   AND NOT (next.receipt_claim_generation IS NULL AND
                     ((next.status = 'expired' AND messages.status IN ('delivered','read'))
                      OR next.status = 'accepted')))
             ORDER BY events.id LIMIT ?4",
        )
    }
}

#[derive(Clone)]
pub(in crate::relay) struct DeliveryCandidate {
    pub(in crate::relay) message_id: String,
    pub(in crate::relay) origin_device_id: String,
    pub(in crate::relay) to_session: String,
    created_at_ms: u64,
}

#[derive(Clone)]
pub(in crate::relay) struct ReceiptCandidate {
    pub(in crate::relay) event_id: i64,
    pub(in crate::relay) message_id: String,
    pub(in crate::relay) recipient_device_id: Option<String>,
    pub(in crate::relay) to_session: Option<String>,
}

fn query_delivery_candidates(
    tx: &Transaction<'_>,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<DeliveryCandidate>, StoreError> {
    let mut statement = tx.prepare(sql).map_err(map_sql_error)?;
    let rows = statement
        .query_map(params, |row| {
            Ok(DeliveryCandidate {
                message_id: row.get(0)?,
                origin_device_id: row.get(1)?,
                to_session: row.get(2)?,
                created_at_ms: row_u64(row, 3)?,
            })
        })
        .map_err(map_sql_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(map_sql_error)
}

fn query_receipt_candidates(
    tx: &Transaction<'_>,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<ReceiptCandidate>, StoreError> {
    let mut statement = tx.prepare(sql).map_err(map_sql_error)?;
    let rows = statement
        .query_map(params, |row| {
            Ok(ReceiptCandidate {
                event_id: row.get(0)?,
                message_id: row.get(1)?,
                recipient_device_id: row.get(2)?,
                to_session: row.get(3)?,
            })
        })
        .map_err(map_sql_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(map_sql_error)
}

#[cfg(test)]
#[derive(Default)]
pub(in crate::relay) struct Pause(Mutex<Option<Barrier>>);

#[cfg(test)]
type BlockingBarrier = (oneshot::Sender<()>, mpsc::Receiver<()>);

#[cfg(test)]
#[derive(Default)]
pub(in crate::relay) struct BlockingPause(Mutex<Option<BlockingBarrier>>);

#[cfg(test)]
impl BlockingPause {
    pub(in crate::relay) fn arm(&self) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
        let (arrived, waiting) = oneshot::channel();
        let (release, released) = mpsc::channel();
        assert!(self
            .0
            .lock()
            .unwrap()
            .replace((arrived, released))
            .is_none());
        (waiting, release)
    }

    fn pass(&self) {
        let barrier = self.0.lock().unwrap().take();
        if let Some((arrived, release)) = barrier {
            let _ = arrived.send(());
            let _ = release.recv();
        }
    }
}

#[cfg(test)]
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
    #[cfg(test)]
    faults: Arc<Faults>,
}

impl RelayStore {
    pub(in crate::relay) fn new(db: SqliteStore, #[cfg(test)] faults: Arc<Faults>) -> Self {
        let worker = db.worker.clone();
        Self {
            db,
            worker,
            #[cfg(test)]
            faults,
        }
    }

    pub(in crate::relay) async fn drain(&self) {
        // When the async actors have joined, only a running blocking SQLite
        // operation can own this permit.
        let _permit = self.worker.acquire().await;
    }

    pub(in crate::relay) fn sqlite(&self) -> &SqliteStore {
        &self.db
    }

    /// `paused` names sessions whose messages stay out of the page.
    pub(in crate::relay) async fn delivery_candidates(
        &self,
        lease: &ConnectionLease,
        after: Option<DeliveryCandidate>,
        paused: &[String],
    ) -> Result<Vec<DeliveryCandidate>, StoreError> {
        let lease = lease.clone();
        let paused = serde_json::to_string(paused).map_err(|_| StoreError::InvalidInput)?;
        let (after_created, after_message, after_origin) = match after {
            Some(candidate) => (
                Some(checked_i64(candidate.created_at_ms)?),
                candidate.message_id,
                candidate.origin_device_id,
            ),
            None => (None, String::new(), String::new()),
        };
        let result = self
            .db
            .run(move |db| {
                read_transaction(db, |tx, now| {
                    verify_live_lease(tx, &lease, now)?;
                    match after_created {
                        Some(after_created) => query_delivery_candidates(
                            tx,
                            delivery_candidates_sql(true),
                            params![
                                lease.tenant_id,
                                lease.device_id,
                                now,
                                after_created,
                                after_message,
                                after_origin,
                                sqlite_limit(DELIVERY_POLICY_PAGE),
                                paused
                            ],
                        ),
                        None => query_delivery_candidates(
                            tx,
                            delivery_candidates_sql(false),
                            params![
                                lease.tenant_id,
                                lease.device_id,
                                now,
                                sqlite_limit(DELIVERY_POLICY_PAGE),
                                paused
                            ],
                        ),
                    }
                })
            })
            .await;
        #[cfg(test)]
        if !self.faults.delivery_candidates.pass().await {
            return Err(StoreError::Busy);
        }
        result
    }

    pub(in crate::relay) async fn claim_delivery(
        &self,
        lease: &ConnectionLease,
        candidate: DeliveryCandidate,
    ) -> Result<Option<Outbound>, StoreError> {
        #[cfg(test)]
        if !self.faults.claim_delivery.pass().await {
            return Err(StoreError::Busy);
        }
        let lease = lease.clone();
        let clock = self.db.clock.clone();
        self.db.run(move |db| timed_transaction(db, &clock, |tx, now| {
            verify_live_lease(tx, &lease, now)?;
            expire_due(tx, now)?;
            let row = tx.query_row(
                concat!(
                    "SELECT messages.to_session_id, messages.from_session, messages.reply_to,
                            messages.from_mode, messages.payload, messages.status, messages.to_device_id,
                            messages.sender_not_before_ms, messages.sender_not_after_ms,
                            messages.sender_credential, messages.signed_created_at_ms,
                            messages.signed_expires_at_ms, messages.expires_at_ms
                     FROM messages JOIN sessions
                       ON sessions.tenant_id = messages.tenant_id AND sessions.session_id = messages.to_session_id
                     WHERE messages.tenant_id = ?1 AND messages.message_id = ?2
                       AND messages.origin_device_id = ?3 AND messages.to_device_id = ?4
                       AND messages.created_at_ms = ?5 AND sessions.owner_device_id = ?4
                       AND sessions.online = 1 AND messages.status IN ",
                    undelivered_statuses!(),
                    " AND messages.expires_at_ms > ?6
                       AND messages.delivery_claim_generation IS NULL",
                ),
                params![lease.tenant_id, candidate.message_id, candidate.origin_device_id,
                    lease.device_id, checked_i64(candidate.created_at_ms)?, now],
                |row| {
                    let status: String = row.get(5)?;
                    Ok((DeliveryAttempt {
                        message_id: candidate.message_id.clone(),
                        origin_device_id: candidate.origin_device_id.clone(),
                        recipient_device_id: row.get(6)?,
                        sender_credential: MemberCredentialEvidence {
                            not_before_ms: row_u64(row, 7)?,
                            not_after_ms: row_u64(row, 8)?,
                            signed_bytes: row.get(9)?,
                        },
                        signed_created_at_ms: row_u64(row, 10)?,
                        signed_expires_at_ms: row_u64(row, 11)?,
                        dispatch_deadline_ms: row_u64(row, 12)?,
                        store_created_at_ms: candidate.created_at_ms,
                        to_session: row.get(0)?,
                        from_session: row.get(1)?,
                        reply_to: row.get(2)?,
                        from_mode: row.get(3)?,
                        payload: row.get(4)?,
                        token: delivery_token(
                            &lease,
                            candidate.message_id.clone(),
                            candidate.origin_device_id.clone(),
                        ),
                    }, status))
                },
            ).optional().map_err(map_sql_error)?;
            let Some((attempt, status)) = row else { return Ok(None) };
            let changed = tx.execute(
                concat!(
                    "UPDATE messages SET delivery_claim_generation = ?3, delivery_claim_nonce = ?4,
                            attempts = attempts + 1
                     WHERE tenant_id = ?1 AND message_id = ?2 AND origin_device_id = ?6
                       AND to_device_id = ?5 AND created_at_ms = ?7
                       AND delivery_claim_generation IS NULL AND status IN ",
                    undelivered_statuses!(),
                    " AND expires_at_ms > ?8
                       AND EXISTS (SELECT 1 FROM sessions WHERE sessions.tenant_id = messages.tenant_id
                         AND sessions.session_id = messages.to_session_id
                         AND sessions.owner_device_id = ?5 AND sessions.online = 1)",
                ),
                params![lease.tenant_id, attempt.message_id, checked_i64(lease.generation)?,
                    lease.nonce.as_slice(), lease.device_id, attempt.origin_device_id,
                    checked_i64(attempt.store_created_at_ms)?, now],
            ).map_err(map_sql_error)?;
            if changed != 1 {
                return Ok(None);
            }
            if MessageStatus::parse(&status)? == MessageStatus::Queued {
                tx.execute(
                    "UPDATE messages SET status = ?4, updated_at_ms = ?3
                     WHERE tenant_id = ?1 AND message_id = ?2 AND origin_device_id = ?5",
                    params![lease.tenant_id, attempt.message_id, now,
                        MessageStatus::Accepted.as_str(), attempt.origin_device_id],
                ).map_err(map_sql_error)?;
                tx.execute(
                    "INSERT INTO message_events(tenant_id, message_id, status, actor_device_id,
                         detail_json, at_ms, origin_device_id)
                     VALUES (?1, ?2, ?4, NULL, '{}', ?3, ?5)",
                    params![lease.tenant_id, attempt.message_id, now,
                        MessageStatus::Accepted.as_str(), attempt.origin_device_id],
                ).map_err(map_sql_error)?;
            }
            Ok(Some(Outbound::Delivery(attempt)))
        })).await
    }

    pub(in crate::relay) async fn receipt_candidates(
        &self,
        lease: &ConnectionLease,
        after_event_id: Option<i64>,
    ) -> Result<Vec<ReceiptCandidate>, StoreError> {
        #[cfg(test)]
        self.faults
            .receipt_candidate_calls
            .fetch_add(1, Ordering::Relaxed);
        let lease = lease.clone();
        let result = self
            .db
            .run(move |db| {
                read_transaction(db, |tx, now| {
                    verify_live_lease(tx, &lease, now)?;
                    match after_event_id {
                        Some(after_event_id) => query_receipt_candidates(
                            tx,
                            receipt_candidates_sql(true),
                            params![
                                lease.tenant_id,
                                lease.device_id,
                                now,
                                after_event_id,
                                sqlite_limit(RECEIPT_POLICY_PAGE)
                            ],
                        ),
                        None => query_receipt_candidates(
                            tx,
                            receipt_candidates_sql(false),
                            params![
                                lease.tenant_id,
                                lease.device_id,
                                now,
                                sqlite_limit(RECEIPT_POLICY_PAGE)
                            ],
                        ),
                    }
                })
            })
            .await;
        #[cfg(test)]
        if !self.faults.receipt_candidates.pass().await {
            return Err(StoreError::Busy);
        }
        result
    }

    pub(in crate::relay) async fn claim_receipt(
        &self,
        lease: &ConnectionLease,
        candidate: ReceiptCandidate,
    ) -> Result<Option<Outbound>, StoreError> {
        let lease = lease.clone();
        let clock = self.db.clock.clone();
        self.db.run(move |db| timed_transaction(db, &clock, |tx, now| {
            verify_live_lease(tx, &lease, now)?;
            expire_due(tx, now)?;
            let row = tx.query_row(
                concat!(
                    "SELECT events.status, events.recipient_proof, messages.to_device_id,
                            messages.to_session_id,
                            CASE WHEN events.recipient_proof IS NOT NULL THEN messages.envelope_commitment END
                     FROM message_events events JOIN messages
                       ON messages.tenant_id = events.tenant_id AND messages.message_id = events.message_id
                      AND messages.origin_device_id = events.origin_device_id
                     WHERE events.tenant_id = ?1 AND events.origin_device_id = ?2
                       AND events.id = ?3 AND events.message_id = ?4
                       AND NOT (messages.status IN ",
                    undelivered_statuses!(),
                    " AND messages.expires_at_ms <= ?5)
                       AND events.id > messages.receipt_cursor_event_id
                       AND events.receipt_claim_generation IS NULL
                       AND events.id = (SELECT MIN(next.id) FROM message_events next
                         WHERE next.tenant_id = events.tenant_id AND next.message_id = events.message_id
                           AND next.origin_device_id = events.origin_device_id
                           AND next.id > messages.receipt_cursor_event_id
                           AND NOT (next.receipt_claim_generation IS NULL AND
                             ((next.status = 'expired' AND messages.status IN ('delivered','read'))
                              OR next.status = 'accepted')))",
                ),
                params![lease.tenant_id, lease.device_id, candidate.event_id,
                    candidate.message_id, now],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<Vec<u8>>>(1)?,
                    row.get::<_, String>(2)?, row.get::<_, String>(3)?, row.get::<_, Option<Vec<u8>>>(4)?)),
            ).optional().map_err(map_sql_error)?;
            let Some((status, signed_bytes, recipient_device_id, to_session, commitment)) = row else {
                return Ok(None);
            };
            let changed = tx.execute(
                "UPDATE message_events SET receipt_claim_generation=?4, receipt_claim_nonce=?5
                 WHERE tenant_id=?1 AND origin_device_id=?2 AND id=?3
                   AND receipt_claim_generation IS NULL",
                params![lease.tenant_id, lease.device_id, candidate.event_id,
                    checked_i64(lease.generation)?, lease.nonce.as_slice()],
            ).map_err(map_sql_error)?;
            if changed != 1 {
                return Ok(None);
            }
            let status = MessageStatus::parse(&status)?;
            let proof = match (signed_bytes, commitment) {
                (Some(signed_bytes), Some(commitment)) if status.requires_recipient_proof() => Some(StoredRecipientProof {
                    tenant_id: lease.tenant_id.clone(),
                    message_id: candidate.message_id.clone(),
                    origin_device_id: lease.device_id.clone(),
                    recipient_device_id,
                    to_session,
                    status,
                    envelope_commitment: commitment.try_into().map_err(|_| StoreError::Corrupt)?,
                    signed_bytes,
                }),
                (None, None) if !status.requires_recipient_proof() => None,
                _ => return Err(StoreError::Corrupt),
            };
            let mut token = receipt_token(&lease, candidate.message_id.clone(), candidate.event_id, status);
            token.kind = TokenKind::ReceiptPush;
            Ok(Some(Outbound::Receipt(ReceiptAttempt {
                message_id: candidate.message_id.clone(),
                status,
                proof,
                token,
            })))
        })).await
    }

    /// Return every claim of this lease that was never confirmed as written, so
    /// the items are offered again. Confirmed deliveries stay claimed until
    /// the recipient settles them or the lease ends.
    pub(in crate::relay) async fn release_unconfirmed(
        &self,
        lease: &ConnectionLease,
    ) -> Result<(), StoreError> {
        let lease = lease.clone();
        let clock = self.db.clock.clone();
        self.db.run(move |db| timed_transaction(db, &clock, |tx, now| {
            verify_live_lease(tx, &lease, now)?;
            let owner = params![lease.tenant_id, lease.device_id, checked_i64(lease.generation)?,
                lease.nonce.as_slice()];
            tx.execute(
                "UPDATE messages SET delivery_claim_generation = NULL, delivery_claim_nonce = NULL
                 WHERE tenant_id = ?1 AND to_device_id = ?2 AND delivery_claim_generation IS NOT NULL
                   AND delivery_claim_generation = ?3 AND delivery_claim_nonce = ?4
                   AND delivery_written_at_ms IS NULL",
                owner,
            ).map_err(map_sql_error)?;
            // Confirming a receipt clears its claim, so any claim is unconfirmed.
            tx.execute(
                "UPDATE message_events SET receipt_claim_generation = NULL, receipt_claim_nonce = NULL
                 WHERE tenant_id = ?1 AND origin_device_id = ?2 AND receipt_claim_generation IS NOT NULL
                   AND receipt_claim_generation = ?3 AND receipt_claim_nonce = ?4",
                owner,
            ).map_err(map_sql_error)?;
            Ok(())
        })).await
    }

    /// Return one claim that was taken but not handed to a response.
    pub(in crate::relay) async fn release_claim(
        &self,
        lease: &ConnectionLease,
        token: OutboundToken,
    ) -> Result<(), StoreError> {
        let lease = lease.clone();
        let clock = self.db.clock.clone();
        self.db.run(move |db| timed_transaction(db, &clock, |tx, now| {
            verify_live_lease(tx, &lease, now)?;
            let generation = checked_i64(token.generation)?;
            match token.kind {
                TokenKind::Delivery => tx.execute(
                    "UPDATE messages SET delivery_claim_generation = NULL, delivery_claim_nonce = NULL
                     WHERE tenant_id = ?1 AND message_id = ?2 AND origin_device_id = ?3
                       AND to_device_id = ?4 AND delivery_claim_generation = ?5
                       AND delivery_claim_nonce = ?6 AND delivery_written_at_ms IS NULL",
                    params![token.tenant_id, token.message_id, token.origin_device_id,
                        lease.device_id, generation, token.nonce.as_slice()],
                ),
                _ => tx.execute(
                    "UPDATE message_events SET receipt_claim_generation = NULL, receipt_claim_nonce = NULL
                     WHERE tenant_id = ?1 AND message_id = ?2 AND origin_device_id = ?3 AND id = ?4
                       AND receipt_claim_generation = ?5 AND receipt_claim_nonce = ?6",
                    params![token.tenant_id, token.message_id, token.origin_device_id,
                        token.event_id, generation, token.nonce.as_slice()],
                ),
            }.map_err(map_sql_error)?;
            Ok(())
        })).await
    }

    /// Recheck immediately before the actor verifies its principal generation
    /// and starts the writer.
    pub(in crate::relay) async fn authorize_outbound(
        &self,
        lease: &ConnectionLease,
        token: &OutboundToken,
    ) -> Result<bool, StoreError> {
        #[cfg(test)]
        if !self.faults.authorize_outbound.pass().await {
            return Err(StoreError::Busy);
        }
        let lease = lease.clone();
        let token = token.clone();
        let clock = self.db.clock.clone();
        self.db
            .run(move |db| {
                timed_transaction(db, &clock, |tx, now| {
                    verify_live_lease(tx, &lease, now)?;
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
        root: &str,
        route: recipient_receipt::Route,
    ) -> Result<recipient_receipt::Candidate, StoreError> {
        use recipient_receipt::{Binding, Candidate};
        let root = root.to_owned();
        let lease = lease.clone();
        let clock = self.db.clock.clone();
        self.db.run(move |db| timed_transaction(db, &clock, |tx, now| {
            verify_live_lease(tx, &lease, now)?;
            let (to_session, commitment): (String, Vec<u8>) = tx.query_row(
                "SELECT to_session_id, envelope_commitment FROM messages
                 WHERE tenant_id = ?1 AND origin_device_id = ?2 AND message_id = ?3 AND to_device_id = ?4",
                params![lease.tenant_id, route.origin_device_id, route.message_id, lease.device_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional().map_err(map_sql_error)?.ok_or(StoreError::NotFound)?;
            Ok(Candidate {
                lease: lease.clone(),
                binding: Binding {
                    root: root.clone(),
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
        prepared: oneshot::Sender<mpsc::Sender<()>>,
        deadline: Instant,
    ) -> Result<ConnectionLease, StoreError> {
        #[cfg(test)]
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
        #[cfg(test)]
        let faults = self.faults.clone();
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
                let now = persist_store_time(db, &clock)?;
                let tx = db
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(map_sql_error)?;
                let lease = connect_device(&tx, now, &device, &id, bounds)?;
                let (commit, granted) = mpsc::channel();
                prepared
                    .take()
                    .expect("one connect grant")
                    .send(commit)
                    .map_err(|_| StoreError::Unavailable)?;
                let remaining = deadline.saturating_duration_since(Instant::now());
                granted
                    .recv_timeout(remaining)
                    .map_err(|_| StoreError::Unavailable)?;
                if Instant::now() >= deadline {
                    return Err(StoreError::Unavailable);
                }
                let post_grant = checked_i64(clock.now_ms())?.max(now);
                if post_grant >= bounds.1 {
                    drop(tx);
                    run_with_busy_retry(db, |db| {
                        persist_store_time_at_least(db, &clock, post_grant)
                    })?;
                    return Err(StoreError::CredentialExpired);
                }
                advance_store_time_floor(&tx, post_grant)?;
                tx.commit().map_err(map_sql_error)?;
                Ok(lease)
            });
            let undelivered = result.as_ref().ok().cloned();
            // The waiter can go away before the report or between the report
            // and its acknowledgement; either way nobody took the result. A
            // waiter that takes an error does not acknowledge it either:
            // there is then no lease to undo.
            let abandoned = report.send(result).is_err() || delivery.blocking_recv().is_err();
            #[cfg(test)]
            if abandoned {
                faults.connect_canceled.pass();
            }
            if abandoned {
                let Some(lease) = undelivered else { return };
                let _ = run_with_busy_retry(&mut db, |db| disconnect_device(db, &lease, &clock));
            }
        });
        let lease = result.await.map_err(|_| StoreError::Unavailable)??;
        let _ = received.send(());
        Ok(lease)
    }

    pub(in crate::relay) async fn disconnect(
        &self,
        lease: &ConnectionLease,
        operation_time: std::time::Duration,
    ) -> Result<(), StoreError> {
        let permit = self
            .worker
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| StoreError::Unavailable)?;
        let inner = self.db.inner.clone();
        let lease = lease.clone();
        let clock = self.db.clock.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let deadline = Instant::now() + operation_time;
            let mut db = inner.connection.lock().map_err(|_| StoreError::Corrupt)?;
            run_with_busy_retry(&mut db, |db| {
                if Instant::now() >= deadline {
                    return Err(StoreError::Unavailable);
                }
                disconnect_device(db, &lease, &clock)
            })
        })
        .await
        .map_err(|_| StoreError::Unavailable)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tokio::time::{timeout, Duration};

    struct TestPath(PathBuf);

    impl TestPath {
        fn new(name: &str) -> Self {
            Self(std::env::temp_dir().join(format!(
                "pi-famulus-relay-connect-{name}-{}-{}.sqlite3",
                std::process::id(),
                uuid::Uuid::new_v4()
            )))
        }
    }

    impl Drop for TestPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(format!("{}.lock", self.0.display()));
            let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
            let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
        }
    }

    fn clock_at(now: u64) -> Clock {
        let clock = Clock::manual_for_test();
        clock.resume_at(now);
        clock
    }

    fn device(not_after_ms: u64) -> AuthenticatedDevice {
        AuthenticatedDevice {
            tenant_id: "tenant".into(),
            device_id: "device".into(),
            credential: MemberCredentialEvidence {
                not_before_ms: 0,
                not_after_ms,
                signed_bytes: b"credential".to_vec(),
            },
        }
    }

    #[test]
    fn policy_candidate_types_are_metadata_only() {
        // Exhaustive destructuring is deliberate: adding a payload,
        // submission, or proof body to any scan candidate must break this test.
        let DeliveryCandidate {
            message_id,
            origin_device_id,
            to_session,
            created_at_ms,
        } = DeliveryCandidate {
            message_id: "message".into(),
            origin_device_id: "origin".into(),
            to_session: "session".into(),
            created_at_ms: 1,
        };
        assert_eq!(
            (message_id, origin_device_id, to_session, created_at_ms),
            ("message".into(), "origin".into(), "session".into(), 1)
        );

        let ReceiptCandidate {
            event_id,
            message_id,
            recipient_device_id,
            to_session,
        } = ReceiptCandidate {
            event_id: 2,
            message_id: "receipt".into(),
            recipient_device_id: Some("recipient".into()),
            to_session: Some("session".into()),
        };
        assert_eq!(
            (event_id, message_id, recipient_device_id, to_session),
            (
                2,
                "receipt".into(),
                Some("recipient".into()),
                Some("session".into())
            )
        );

        let super::super::endpoints::EndpointCandidate {
            position,
            endpoint,
            origin,
            message_id,
        } = super::super::endpoints::EndpointCandidate {
            position: 3,
            endpoint: "endpoint".into(),
            origin: "origin".into(),
            message_id: "endpoint-message".into(),
        };
        assert_eq!(
            (position, endpoint, origin, message_id),
            (
                3,
                "endpoint".into(),
                "origin".into(),
                "endpoint-message".into()
            )
        );
    }

    async fn reopen(path: &TestPath, clock: &Clock) -> SqliteStore {
        timeout(Duration::from_secs(10), async {
            loop {
                match SqliteStore::open(&path.0, clock.clone(), Policy::default()).await {
                    Ok(store) => break store,
                    Err(StoreError::Busy) => tokio::time::sleep(Duration::from_millis(10)).await,
                    Err(error) => panic!("reopen failed: {error:?}"),
                }
            }
        })
        .await
        .expect("prior Store worker retained the process lock")
    }

    #[tokio::test]
    async fn refused_prepared_connect_commits_trusted_time_floor() {
        let path = TestPath::new("refused-time-floor");
        let clock = clock_at(2_000);
        let db = SqliteStore::open(&path.0, clock.clone(), Policy::default())
            .await
            .unwrap();
        let store = RelayStore::new(db, Arc::new(Faults::default()));
        let (prepared, _grant) = oneshot::channel();
        assert_eq!(
            store
                .connect(
                    device(1_500),
                    ConnectionId("expired".into()),
                    prepared,
                    Instant::now() + Duration::from_secs(1),
                )
                .await,
            Err(StoreError::CredentialExpired)
        );
        clock.resume_at(1_000);
        let connection = rusqlite::Connection::open(&path.0).unwrap();
        assert_eq!(
            connection
                .query_row("SELECT floor_ms FROM trusted_store_time", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            2_000
        );
    }

    #[tokio::test]
    async fn post_grant_expiry_persists_trusted_time_across_rollback_and_reopen() {
        let path = TestPath::new("post-grant-expiry-floor");
        let clock = clock_at(1_000);
        let db = SqliteStore::open(&path.0, clock.clone(), Policy::default())
            .await
            .unwrap();
        let store = RelayStore::new(db, Arc::new(Faults::default()));
        let (prepared, grant) = oneshot::channel();
        let result = {
            let connecting = store.connect(
                device(1_500),
                ConnectionId("expired-after-grant".into()),
                prepared,
                Instant::now() + Duration::from_secs(1),
            );
            tokio::pin!(connecting);
            let commit = tokio::select! {
                commit = grant => commit.unwrap(),
                result = &mut connecting => panic!("connect ended before grant: {result:?}"),
            };
            clock.resume_at(2_000);
            commit.send(()).unwrap();
            connecting.await
        };
        assert_eq!(result, Err(StoreError::CredentialExpired));
        drop(store);

        clock.resume_at(1_000);
        let reopened = reopen(&path, &clock).await;
        assert_eq!(
            Store::connect(
                &reopened,
                device(1_500),
                ConnectionId("must-stay-expired".into()),
            )
            .await,
            Err(StoreError::CredentialExpired)
        );
    }

    #[tokio::test]
    async fn abandoned_committed_connect_cleanup_persists_trusted_time() {
        let path = TestPath::new("abandoned-connect-time-floor");
        let clock = clock_at(1_000);
        let db = SqliteStore::open(&path.0, clock.clone(), Policy::default())
            .await
            .unwrap();
        let store = RelayStore::new(db, Arc::new(Faults::default()));
        let (prepared, grant) = oneshot::channel();
        let mut connecting = Box::pin(store.connect(
            device(10_000),
            ConnectionId("abandoned".into()),
            prepared,
            Instant::now() + Duration::from_secs(10),
        ));
        let commit = tokio::select! {
            commit = grant => commit.unwrap(),
            result = &mut connecting => panic!("connect ended before grant: {result:?}"),
        };
        commit.send(()).unwrap();
        let connection = rusqlite::Connection::open(&path.0).unwrap();
        timeout(Duration::from_secs(10), async {
            loop {
                let online = connection
                    .query_row("SELECT online FROM devices", [], |row| row.get::<_, i64>(0))
                    .unwrap_or(0);
                if online == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("connect never committed");
        clock.resume_at(20_000);
        drop(connecting);
        timeout(Duration::from_secs(10), store.drain())
            .await
            .expect("abandoned connect cleanup did not finish");
        let state = connection
            .query_row(
                "SELECT d.online, t.floor_ms FROM devices d CROSS JOIN trusted_store_time t",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap();
        assert!(
            matches!(state, (0, floor) if floor >= 20_000),
            "abandoned connect cleanup did not persist its time sample: {state:?}"
        );
        drop(connection);
        drop(store);

        clock.resume_at(1_000);
        let reopened = reopen(&path, &clock).await;
        assert_eq!(
            Store::connect(
                &reopened,
                device(10_000),
                ConnectionId("must-stay-expired".into()),
            )
            .await,
            Err(StoreError::CredentialExpired)
        );
    }

    #[tokio::test]
    async fn store_disconnect_persists_trusted_time_across_rollback_and_reopen() {
        let path = TestPath::new("store-disconnect-time-floor");
        let clock = clock_at(1_000);
        let db = SqliteStore::open(&path.0, clock.clone(), Policy::default())
            .await
            .unwrap();
        let lease = Store::connect(&db, device(1_500), ConnectionId("connected".into()))
            .await
            .unwrap();
        clock.resume_at(2_000);
        Store::disconnect(&db, &lease).await.unwrap();
        drop(db);

        clock.resume_at(1_000);
        let reopened = reopen(&path, &clock).await;
        assert_eq!(
            Store::connect(
                &reopened,
                device(1_500),
                ConnectionId("must-stay-expired".into()),
            )
            .await,
            Err(StoreError::CredentialExpired)
        );
    }

    #[tokio::test]
    async fn relay_disconnect_persists_trusted_time_across_rollback_and_reopen() {
        let path = TestPath::new("disconnect-time-floor");
        let clock = clock_at(1_000);
        let db = SqliteStore::open(&path.0, clock.clone(), Policy::default())
            .await
            .unwrap();
        let lease = Store::connect(&db, device(1_500), ConnectionId("connected".into()))
            .await
            .unwrap();
        let store = RelayStore::new(db, Arc::new(Faults::default()));
        clock.resume_at(2_000);
        store
            .disconnect(&lease, Duration::from_secs(1))
            .await
            .unwrap();
        drop(store);

        clock.resume_at(1_000);
        let reopened = reopen(&path, &clock).await;
        assert_eq!(
            Store::connect(
                &reopened,
                device(1_500),
                ConnectionId("must-stay-expired".into()),
            )
            .await,
            Err(StoreError::CredentialExpired)
        );
    }

    #[tokio::test]
    async fn disconnect_waits_for_shared_worker_before_starting_cleanup_window() {
        let path = TestPath::new("disconnect-worker-delay");
        let db = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
            .await
            .unwrap();
        let lease = Store::connect(&db, device(10_000), ConnectionId("connected".into()))
            .await
            .unwrap();
        let store = RelayStore::new(db, Arc::new(Faults::default()));
        let shared = store.db.clone();
        let (started, waiting) = oneshot::channel();
        let started = Arc::new(Mutex::new(Some(started)));
        let blocker = tokio::spawn(async move {
            shared
                .run(move |_| {
                    if let Some(started) = started.lock().unwrap().take() {
                        let _ = started.send(());
                    }
                    std::thread::sleep(Duration::from_millis(2_100));
                    Ok(())
                })
                .await
        });
        waiting.await.unwrap();

        let began = Instant::now();
        assert_eq!(
            store.disconnect(&lease, Duration::from_millis(250)).await,
            Ok(())
        );
        assert!(
            began.elapsed() >= Duration::from_secs(2),
            "disconnect did not actually wait behind the shared worker"
        );
        blocker.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn prepared_connect_grant_is_bounded_by_deadline() {
        let path = TestPath::new("grant-deadline");
        let db = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
            .await
            .unwrap();
        let store = RelayStore::new(db, Arc::new(Faults::default()));
        // The deadline also covers the durable preparation, whose length
        // depends on the machine. It is doubled until the grant is offered.
        let mut wait = Duration::from_millis(50);
        loop {
            let (prepared, grant) = oneshot::channel();
            let connecting = store.connect(
                device(10_000),
                ConnectionId("connection".into()),
                prepared,
                Instant::now() + wait,
            );
            tokio::pin!(connecting);
            let commit = tokio::select! {
                biased;
                commit = grant => commit.ok(),
                result = &mut connecting => {
                    assert_eq!(result, Err(StoreError::Unavailable));
                    None
                }
            };
            let Some(commit) = commit else {
                wait *= 2;
                assert!(wait < Duration::from_secs(60), "no grant was offered");
                continue;
            };
            assert_eq!(
                timeout(wait * 10, &mut connecting)
                    .await
                    .expect("blocking grant receive exceeded its deadline"),
                Err(StoreError::Unavailable)
            );
            drop(commit);
            break;
        }
    }
}
