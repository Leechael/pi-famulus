use super::*;
use crate::relay::endpoint::Advertisement;

pub(super) fn replace(
    tx: &Transaction<'_>,
    lease: &ConnectionLease,
    endpoints: &[Advertisement],
    result: &mut SnapshotResult,
) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM endpoint_directory WHERE tenant_id = ?1 AND owner_device_id = ?2",
        params![lease.tenant_id, lease.device_id],
    )
    .map_err(map_sql_error)?;
    for ep in endpoints {
        tx.execute(
            "INSERT INTO endpoint_directory VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                lease.tenant_id,
                lease.device_id,
                ep.address.id,
                ep.address.generation.to_string(),
                checked_i64(ep.expires_at_ms)?
            ],
        )
        .map_err(map_sql_error)?;
        result.applied.push(ep.address.id.clone());
    }
    Ok(())
}

pub(super) struct Maintenance {
    pub(super) expired: usize,
    pub(super) collected: usize,
}

pub(super) fn maintain(
    tx: &Transaction<'_>,
    now: i64,
    cutoff: i64,
) -> Result<Maintenance, StoreError> {
    let directories = tx
        .execute(
            "DELETE FROM endpoint_directory WHERE (tenant_id, owner_device_id, endpoint_id) IN
        (SELECT tenant_id, owner_device_id, endpoint_id FROM endpoint_directory
         WHERE expires_at_ms <= ?1 ORDER BY expires_at_ms LIMIT ?2)",
            params![now, MAINTENANCE_BATCH_SIZE],
        )
        .map_err(map_sql_error)?;
    let submissions = tx
        .execute(
            "UPDATE endpoint_inbox SET submission = NULL WHERE position IN
        (SELECT position FROM endpoint_inbox WHERE expires_at_ms <= ?1 AND submission IS NOT NULL
         ORDER BY expires_at_ms LIMIT ?2)",
            params![now, MAINTENANCE_BATCH_SIZE],
        )
        .map_err(map_sql_error)?;
    let collected = tx
        .execute(
            "DELETE FROM endpoint_inbox WHERE position IN
        (SELECT position FROM endpoint_inbox WHERE expires_at_ms < ?1
         ORDER BY expires_at_ms LIMIT ?2)",
            params![cutoff, MAINTENANCE_BATCH_SIZE],
        )
        .map_err(map_sql_error)?;
    Ok(Maintenance {
        expired: directories.saturating_add(submissions),
        collected,
    })
}

pub(crate) const ENDPOINT_POLICY_PAGE: usize = 64;

pub(crate) fn endpoint_candidates_sql(after: bool) -> &'static str {
    if after {
        "SELECT i.position, i.endpoint_id, i.origin_device_id, i.message_id
         FROM endpoint_inbox i JOIN endpoint_directory e ON e.tenant_id=i.tenant_id
            AND e.owner_device_id=i.owner_device_id AND e.endpoint_id=i.endpoint_id
            AND e.endpoint_generation=i.endpoint_generation
         JOIN device_manifests m ON m.tenant_id=e.tenant_id AND m.device_id=e.owner_device_id
         WHERE i.tenant_id=?1 AND i.owner_device_id=?2 AND i.expires_at_ms>?3
            AND e.expires_at_ms>?3 AND m.signer_credential=?6 AND i.submission IS NOT NULL
            AND (i.claim_generation IS NULL OR i.claim_generation<>?4 OR i.claim_connection<>?5)
            AND i.position>?7
            AND NOT EXISTS (SELECT 1 FROM endpoint_inbox p
                WHERE p.tenant_id=i.tenant_id AND p.owner_device_id=i.owner_device_id
                  AND p.endpoint_id=i.endpoint_id AND p.endpoint_generation=i.endpoint_generation
                  AND p.position<i.position AND p.expires_at_ms>?3 AND p.submission IS NOT NULL)
         ORDER BY i.position LIMIT ?8"
    } else {
        "SELECT i.position, i.endpoint_id, i.origin_device_id, i.message_id
         FROM endpoint_inbox i JOIN endpoint_directory e ON e.tenant_id=i.tenant_id
            AND e.owner_device_id=i.owner_device_id AND e.endpoint_id=i.endpoint_id
            AND e.endpoint_generation=i.endpoint_generation
         JOIN device_manifests m ON m.tenant_id=e.tenant_id AND m.device_id=e.owner_device_id
         WHERE i.tenant_id=?1 AND i.owner_device_id=?2 AND i.expires_at_ms>?3
            AND e.expires_at_ms>?3 AND m.signer_credential=?6 AND i.submission IS NOT NULL
            AND (i.claim_generation IS NULL OR i.claim_generation<>?4 OR i.claim_connection<>?5)
            AND NOT EXISTS (SELECT 1 FROM endpoint_inbox p
                WHERE p.tenant_id=i.tenant_id AND p.owner_device_id=i.owner_device_id
                  AND p.endpoint_id=i.endpoint_id AND p.endpoint_generation=i.endpoint_generation
                  AND p.position<i.position AND p.expires_at_ms>?3 AND p.submission IS NOT NULL)
         ORDER BY i.position LIMIT ?7"
    }
}

#[derive(Clone)]
pub(crate) struct EndpointCandidate {
    pub(crate) position: i64,
    pub(crate) endpoint: String,
    pub(crate) origin: String,
    pub(crate) message_id: String,
}

pub(crate) struct EndpointState {
    pub(crate) live: bool,
    pub(crate) owner: String,
    pub(crate) endpoint: String,
    pub(crate) receipt: Option<crate::relay::endpoint::Receipt>,
    pub(crate) unknown: bool,
}

fn query_endpoint_candidates(
    tx: &Transaction<'_>,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<EndpointCandidate>, StoreError> {
    let mut statement = tx.prepare(sql).map_err(map_sql_error)?;
    let rows = statement
        .query_map(params, |row| {
            Ok(EndpointCandidate {
                position: row.get(0)?,
                endpoint: row.get(1)?,
                origin: row.get(2)?,
                message_id: row.get(3)?,
            })
        })
        .map_err(map_sql_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(map_sql_error)
}

mod inbox {
    use super::*;
    use crate::relay::endpoint::{Binding, Claim, Item, Receipt, Verified};
    use uuid::Uuid;

    impl SqliteStore {
        async fn endpoint_transaction<T: Send + 'static>(
            &self,
            lease: &ConnectionLease,
            f: impl Fn(&Transaction<'_>, &ConnectionLease, i64) -> Result<T, StoreError>
                + Send
                + 'static,
        ) -> Result<T, StoreError> {
            let clock = self.clock.clone();
            let lease = lease.clone();
            self.run(move |database| {
                timed_transaction(database, &clock, |tx, now| {
                    verify_live_lease(tx, &lease, now)?;
                    f(tx, &lease, now)
                })
            })
            .await
        }

        pub(crate) async fn submit_endpoint(
            &self,
            lease: &ConnectionLease,
            root: &str,
            verified: Verified,
        ) -> Result<bool, StoreError> {
            let ttl = i64::try_from(self.policy.queue_ttl.as_millis())
                .map_err(|_| StoreError::InvalidInput)?;
            let cap = sqlite_limit(self.policy.per_session_cap);
            let max_payload = self.policy.max_payload_bytes;
            let root = root.to_owned();
            self.endpoint_transaction(lease, move |tx, lease, now| {
                let binding = verified.binding();
                let r = verified.route();
                let ep = &binding.endpoint;
                let generation = ep.generation.to_string();
                if binding.root != root || binding.origin != lease.device_id
                    || &verified.member().evidence != lease.credential()
                    || verified.submission().body.len() > max_payload
                    || now >= checked_i64(r.expires_at_ms)?
                {
                    return Err(StoreError::InvalidInput);
                }
                let prior: Option<Vec<u8>> = tx.query_row(
                    "SELECT commitment FROM endpoint_inbox WHERE tenant_id=?1 AND origin_device_id=?2 AND message_id=?3",
                    params![lease.tenant_id, lease.device_id, r.message_id], |row| row.get(0),
                ).optional().map_err(map_sql_error)?;
                if let Some(prior) = prior {
                    return if prior == binding.commitment { Ok(true) } else { Err(StoreError::MessageConflict) };
                }
                let expiry: i64 = tx.query_row(
                    "SELECT e.expires_at_ms FROM endpoint_directory e JOIN device_manifests m
                        ON m.tenant_id=e.tenant_id AND m.device_id=e.owner_device_id
                     JOIN devices d ON d.tenant_id=m.tenant_id AND d.device_id=m.device_id
                     WHERE e.tenant_id=?1 AND e.owner_device_id=?2 AND e.endpoint_id=?3
                       AND e.endpoint_generation=?4 AND e.expires_at_ms>?5 AND m.signer_not_before_ms<=?5
                       AND m.signer_not_after_ms=d.credential_not_after_ms",
                    params![lease.tenant_id, ep.owner, ep.id, generation, now], |row| row.get(0),
                ).optional().map_err(map_sql_error)?.ok_or(StoreError::NotFound)?;
                let queued: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM (SELECT 1 FROM endpoint_inbox WHERE tenant_id=?1 AND owner_device_id=?2
                     AND endpoint_id=?3 AND endpoint_generation=?4 AND expires_at_ms>?5 AND submission IS NOT NULL LIMIT ?6)",
                    params![lease.tenant_id, ep.owner, ep.id, generation, now, cap], |r| r.get(0),
                ).map_err(map_sql_error)?;
                if queued >= cap { return Err(StoreError::Capacity); }
                let expires = expiry.min(now.saturating_add(ttl)).min(checked_i64(r.expires_at_ms)?);
                let submission = serde_json::to_string(verified.submission()).map_err(|_| StoreError::InvalidInput)?;
                tx.execute(
                    "INSERT INTO endpoint_inbox(tenant_id, owner_device_id, endpoint_id, endpoint_generation,
                        origin_device_id, message_id, commitment, submission, expires_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![lease.tenant_id, ep.owner, ep.id, generation, lease.device_id, r.message_id,
                        &binding.commitment[..], submission, expires],
                ).map_err(map_sql_error)?;
                Ok(false)
            }).await
        }

        pub(crate) async fn endpoint_candidates(
            &self,
            lease: &ConnectionLease,
            after_position: Option<i64>,
        ) -> Result<Vec<EndpointCandidate>, StoreError> {
            let lease = lease.clone();
            self.run(move |database| {
                read_transaction(database, |tx, now| {
                    verify_live_lease(tx, &lease, now)?;
                    let generation = checked_i64(lease.generation)?;
                    match after_position {
                        Some(after_position) => query_endpoint_candidates(
                            tx,
                            endpoint_candidates_sql(true),
                            params![
                                lease.tenant_id,
                                lease.device_id,
                                now,
                                generation,
                                &lease.nonce[..],
                                lease.credential.signed_bytes,
                                after_position,
                                sqlite_limit(ENDPOINT_POLICY_PAGE)
                            ],
                        ),
                        None => query_endpoint_candidates(
                            tx,
                            endpoint_candidates_sql(false),
                            params![
                                lease.tenant_id,
                                lease.device_id,
                                now,
                                generation,
                                &lease.nonce[..],
                                lease.credential.signed_bytes,
                                sqlite_limit(ENDPOINT_POLICY_PAGE)
                            ],
                        ),
                    }
                })
            })
            .await
        }

        /// Claim one exact policy-approved queue head. Races return `None`;
        /// the caller may continue its bounded candidate page.
        pub(crate) async fn claim_endpoint(
            &self,
            lease: &ConnectionLease,
            candidate: EndpointCandidate,
        ) -> Result<Option<Item>, StoreError> {
            self.endpoint_transaction(lease, move |tx, lease, now| {
                let generation = checked_i64(lease.generation)?;
                let item = tx.query_row(
                    "SELECT i.origin_device_id, i.message_id, i.submission,
                        min(i.expires_at_ms, e.expires_at_ms)
                     FROM endpoint_inbox i JOIN endpoint_directory e ON e.tenant_id=i.tenant_id
                        AND e.owner_device_id=i.owner_device_id AND e.endpoint_id=i.endpoint_id
                        AND e.endpoint_generation=i.endpoint_generation
                     JOIN device_manifests m ON m.tenant_id=e.tenant_id AND m.device_id=e.owner_device_id
                     WHERE i.position=?1 AND i.tenant_id=?2 AND i.owner_device_id=?3
                        AND i.endpoint_id=?4 AND i.origin_device_id=?5 AND i.message_id=?6
                        AND i.expires_at_ms>?7 AND e.expires_at_ms>?7
                        AND m.signer_credential=?10 AND i.submission IS NOT NULL
                        AND (i.claim_generation IS NULL OR i.claim_generation<>?8 OR i.claim_connection<>?9)
                        AND NOT EXISTS (SELECT 1 FROM endpoint_inbox p
                            WHERE p.tenant_id=i.tenant_id AND p.owner_device_id=i.owner_device_id
                              AND p.endpoint_id=i.endpoint_id AND p.endpoint_generation=i.endpoint_generation
                              AND p.position<i.position AND p.expires_at_ms>?7 AND p.submission IS NOT NULL)",
                    params![candidate.position, lease.tenant_id, lease.device_id, candidate.endpoint,
                        candidate.origin, candidate.message_id, now, generation, &lease.nonce[..],
                        lease.credential.signed_bytes],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?, row_u64(r, 3)?)),
                ).optional().map_err(map_sql_error)?;
                let Some((origin, message_id, submission, dispatch_deadline_ms)) = item else {
                    return Ok(None);
                };
                let nonce = Uuid::new_v4();
                let changed = tx.execute(
                    "UPDATE endpoint_inbox SET claim_generation=?2, claim_connection=?3, claim_nonce=?4
                     WHERE position=?1 AND (claim_generation IS NULL OR claim_generation<>?2 OR claim_connection<>?3)",
                    params![candidate.position, generation, &lease.nonce[..], nonce.to_string()],
                ).map_err(map_sql_error)?;
                if changed != 1 {
                    return Ok(None);
                }
                Ok(Some(Item { dispatch_deadline_ms, claim: Claim { origin, message_id, nonce },
                    submission: serde_json::from_str(&submission).map_err(|_| StoreError::Corrupt)? }))
            }).await
        }

        // Confirm consumes a claim only after the hosting device returns a
        // signed terminal result, or discards the body without proof on an
        // explicitly unknown result. Release consumes just the claim.
        pub(crate) async fn finish_endpoint(
            &self,
            lease: &ConnectionLease,
            claim: Claim,
            receipt: Option<Receipt>,
            unknown: bool,
            root: Vec<u8>,
        ) -> Result<(), StoreError> {
            if receipt.is_some() && unknown {
                return Err(StoreError::InvalidInput);
            }
            self.endpoint_transaction(lease, move |tx, lease, now| {
                let (position, endpoint_id, generation, commitment): (i64, String, String, Vec<u8>) = tx.query_row(
                    "SELECT position, endpoint_id, endpoint_generation, commitment
                     FROM endpoint_inbox
                     WHERE tenant_id=?1 AND owner_device_id=?2 AND origin_device_id=?3
                        AND message_id=?4 AND claim_generation=?5 AND claim_connection=?6
                        AND claim_nonce=?7",
                    params![lease.tenant_id, lease.device_id, claim.origin, claim.message_id,
                        checked_i64(lease.generation)?, &lease.nonce[..], claim.nonce.to_string()],
                    |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
                ).optional().map_err(map_sql_error)?.ok_or(StoreError::NotFound)?;
                let receipt = receipt.as_ref().map(|receipt| {
                    let binding = Binding {
                        root: crate::intercom::mesh::identity::fingerprint(&root), origin: claim.origin.clone(), message_id: claim.message_id.clone(),
                        endpoint: crate::relay::endpoint::Address { id: endpoint_id, owner: lease.device_id.clone(),
                            generation: generation.parse().map_err(|_| StoreError::Corrupt)? },
                        commitment: commitment.try_into().map_err(|_| StoreError::Corrupt)?,
                    };
                    let (_, owner) = receipt.verify(&binding, &root, u64::try_from(now).map_err(|_| StoreError::Corrupt)?)
                        .map_err(|_| StoreError::InvalidInput)?;
                    if owner.evidence != lease.credential { return Err(StoreError::InvalidInput); }
                    serde_json::to_string(receipt).map_err(|_| StoreError::InvalidInput)
                }).transpose()?;
                tx.execute("UPDATE endpoint_inbox SET submission=CASE WHEN ?2 IS NULL AND NOT ?3 THEN submission ELSE NULL END,
                    receipt=?2, unknown=?3, claim_generation=NULL, claim_connection=NULL, claim_nonce=NULL WHERE position=?1",
                    params![position, receipt, unknown]).map_err(map_sql_error)?;
                Ok(())
            }).await
        }

        pub(crate) async fn endpoint_status(
            &self,
            lease: &ConnectionLease,
            message_id: String,
        ) -> Result<EndpointState, StoreError> {
            if !crate::relay::submission::message_id(&message_id) {
                return Err(StoreError::InvalidInput);
            }
            self.endpoint_transaction(lease, move |tx, lease, now| {
                let (live, receipt, owner, endpoint, unknown): (
                    bool,
                    Option<String>,
                    String,
                    String,
                    bool,
                ) = tx
                    .query_row(
                        "SELECT expires_at_ms>?4, receipt, owner_device_id, endpoint_id,
                            unknown != 0
                         FROM endpoint_inbox WHERE tenant_id=?1
                           AND origin_device_id=?2 AND message_id=?3",
                        params![lease.tenant_id, lease.device_id, message_id, now],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .optional()
                    .map_err(map_sql_error)?
                    .ok_or(StoreError::NotFound)?;
                Ok(EndpointState {
                    live,
                    owner,
                    endpoint,
                    receipt: receipt
                        .map(|r| serde_json::from_str(&r).map_err(|_| StoreError::Corrupt))
                        .transpose()?,
                    unknown,
                })
            })
            .await
        }
    }
}
