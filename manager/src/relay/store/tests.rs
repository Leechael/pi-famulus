use super::sqlite::{
    relay_connect::{Faults, RelayStore},
    SqliteStore,
};
use super::*;
use crate::clock::Clock;
use crate::intercom::prekey::{CLOCK_SKEW_MS, QUEUE_TTL_MS};
use std::path::PathBuf;
use std::time::Duration;

struct TestPath(PathBuf);

impl TestPath {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pi-famulus-relay-store-{name}-{}-{}.sqlite3",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        Self(path)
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

#[cfg(target_os = "linux")]
fn open_fds_for_path(path: &std::path::Path) -> usize {
    let canonical = std::fs::canonicalize(path).unwrap();
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .filter(|entry| std::fs::read_link(entry.path()).is_ok_and(|target| target == canonical))
        .count()
}

#[cfg(target_os = "macos")]
fn open_fds_for_path(path: &std::path::Path) -> usize {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;

    let canonical = std::fs::canonicalize(path).unwrap();
    std::fs::read_dir("/dev/fd")
        .unwrap()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
        .filter(|fd| {
            let mut buffer = [0_u8; libc::PATH_MAX as usize];
            // SAFETY: F_GETPATH writes at most PATH_MAX bytes to this live buffer.
            let result = unsafe { libc::fcntl(*fd, libc::F_GETPATH, buffer.as_mut_ptr()) };
            result == 0
                && CStr::from_bytes_until_nul(&buffer)
                    .is_ok_and(|target| target.to_bytes() == canonical.as_os_str().as_bytes())
        })
        .count()
}

fn clock_at(now_ms: u64) -> Clock {
    let clock = Clock::manual_for_test();
    clock.resume_at(now_ms);
    clock
}

fn explain_query_plan(
    connection: &rusqlite::Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> String {
    let sql = format!("EXPLAIN QUERY PLAN {sql}");
    let mut statement = connection.prepare(&sql).unwrap();
    statement
        .query_map(params, |row| row.get::<_, String>(3))
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<_>>()
        .join("\n")
}

fn device(tenant: &str, device: &str, not_after_ms: u64) -> AuthenticatedDevice {
    AuthenticatedDevice {
        tenant_id: tenant.into(),
        device_id: device.into(),
        credential: MemberCredentialEvidence {
            not_before_ms: 0,
            not_after_ms,
            signed_bytes: format!("{tenant}/{device}/{not_after_ms}").into_bytes(),
        },
    }
}

fn session(id: &str) -> SessionAdvertisement {
    SessionAdvertisement {
        id: id.into(),
        name: Some(id.into()),
        harness: "pi".into(),
        metadata_json: "{}".into(),
    }
}

async fn connect(
    store: &SqliteStore,
    tenant: &str,
    device_id: &str,
    connection_id: &str,
) -> ConnectionLease {
    store
        .connect(
            device(tenant, device_id, 10_000_000_000),
            ConnectionId(connection_id.into()),
        )
        .await
        .unwrap()
}

fn manifest_fixture(
    lease: &ConnectionLease,
    sequence: u64,
    sessions: Vec<SessionAdvertisement>,
) -> VerifiedManifest {
    VerifiedManifest {
        evidence: ManifestEvidence {
            tenant_id: lease.tenant_id().into(),
            owner_device_id: lease.device_id().into(),
            sequence,
            signed_expires_at_ms: lease.credential().not_after_ms,
            signed_bytes: sequence.to_be_bytes().to_vec(),
            signer_credential: lease.credential().clone(),
        },
        sessions,
        endpoints: vec![],
    }
}

async fn publish(
    store: &SqliteStore,
    lease: &ConnectionLease,
    sessions: Vec<SessionAdvertisement>,
) -> Result<SnapshotResult, StoreError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(1);
    store
        .replace_sessions(
            lease,
            manifest_fixture(lease, SEQUENCE.fetch_add(1, Ordering::Relaxed), sessions),
        )
        .await
}

fn receipt_fixture(
    lease: &ConnectionLease,
    id: impl Into<String>,
    status: MessageStatus,
    payload: &[u8],
) -> DeliveryReceipt {
    use sha2::{Digest, Sha256};
    DeliveryReceipt {
        lease: lease.clone(),
        proof: VerifiedRecipientProof {
            tenant_id: lease.tenant_id().into(),
            message_id: id.into(),
            origin_device_id: "sender".into(),
            recipient_device_id: lease.device_id().into(),
            to_session: "pi/recipient".into(),
            status,
            envelope_commitment: Sha256::digest(payload).into(),
            signed_bytes: vec![91, 173, 240],
        },
    }
}

// This Store test module stands in for the wire signature verifier.
fn reverify_fixture(input: &DeliveryReceipt, lease: &ConnectionLease) -> DeliveryReceipt {
    let proof = &input.proof;
    DeliveryReceipt {
        lease: lease.clone(),
        proof: VerifiedRecipientProof {
            tenant_id: proof.tenant_id.clone(),
            message_id: proof.message_id.clone(),
            origin_device_id: proof.origin_device_id.clone(),
            recipient_device_id: proof.recipient_device_id.clone(),
            to_session: proof.to_session.clone(),
            status: proof.status,
            envelope_commitment: proof.envelope_commitment,
            signed_bytes: proof.signed_bytes.clone(),
        },
    }
}

fn stored_proof_fixture(input: &DeliveryReceipt) -> StoredRecipientProof {
    let proof = &input.proof;
    StoredRecipientProof {
        tenant_id: proof.tenant_id.clone(),
        message_id: proof.message_id.clone(),
        origin_device_id: proof.origin_device_id.clone(),
        recipient_device_id: proof.recipient_device_id.clone(),
        to_session: proof.to_session.clone(),
        status: proof.status,
        envelope_commitment: proof.envelope_commitment,
        signed_bytes: proof.signed_bytes.clone(),
    }
}

fn receipt_for_attempt(
    lease: &ConnectionLease,
    attempt: &DeliveryAttempt,
    status: MessageStatus,
) -> DeliveryReceipt {
    let mut receipt = receipt_fixture(lease, &attempt.message_id, status, &attempt.payload);
    receipt.proof.to_session.clone_from(&attempt.to_session);
    receipt
        .proof
        .origin_device_id
        .clone_from(&attempt.origin_device_id);
    receipt
}

fn envelope_sender_fixture(lease: &ConnectionLease) -> VerifiedEnvelopeSender {
    VerifiedEnvelopeSender {
        tenant_id: lease.tenant_id().into(),
        device_id: lease.device_id().into(),
        credential: lease.credential().clone(),
    }
}

fn message(id: &str, to: &str, payload: &[u8]) -> NewMessage {
    NewMessage {
        id: id.into(),
        signed_sender_device_id: "sender".into(),
        envelope_sender: VerifiedEnvelopeSender {
            tenant_id: "tenant".into(),
            device_id: "sender".into(),
            credential: device("tenant", "sender", 10_000_000_000).credential,
        },
        expected_recipient_device_id: "recipient".into(),
        signed_created_at_ms: 1_000,
        signed_expires_at_ms: 1_000 + QUEUE_TTL_MS + CLOCK_SKEW_MS,
        to_session: to.into(),
        from_session: None,
        reply_to: None,
        from_mode: "session".into(),
        payload: payload.to_vec(),
    }
}

async fn confirm_submit(store: &SqliteStore, lease: &ConnectionLease, outcome: &SubmitOutcome) {
    if let Some(token) = outcome.initial_receipt_token.clone() {
        store.confirm_outbound(lease, token).await.unwrap();
    }
}

/// One connection's turn at the relay's writers, through the Store calls they
/// make: scan a page of candidates and claim each in order. Deliveries come
/// before receipts here. No policy denies a candidate and no session is paused.
impl SqliteStore {
    async fn claim_outbound(
        &self,
        lease: &ConnectionLease,
        limit: usize,
    ) -> Result<Vec<Outbound>, StoreError> {
        let relay = RelayStore::new(self.clone(), std::sync::Arc::new(Faults::default()));
        let mut outbound = Vec::new();
        let mut after = None;
        while outbound.len() < limit {
            let page = relay.delivery_candidates(lease, after, &[]).await?;
            after = page.last().cloned();
            if after.is_none() {
                break;
            }
            for candidate in page {
                if outbound.len() == limit {
                    break;
                }
                outbound.extend(relay.claim_delivery(lease, candidate).await?);
            }
        }
        let mut after = None;
        while outbound.len() < limit {
            let page = relay.receipt_candidates(lease, after).await?;
            let Some(last) = page.last() else { break };
            after = Some(last.event_id);
            for candidate in page {
                if outbound.len() == limit {
                    break;
                }
                outbound.extend(relay.claim_receipt(lease, candidate).await?);
            }
        }
        Ok(outbound)
    }
}

fn delivery_ids(outbound: Vec<Outbound>) -> Vec<MessageId> {
    outbound
        .into_iter()
        .map(|outbound| match outbound {
            Outbound::Delivery(delivery) => delivery.message_id,
            Outbound::Receipt(_) => panic!("unexpected receipt"),
        })
        .collect()
}

#[test]
fn store_debug_output_redacts_payloads_and_nonces() {
    let payload = vec![222, 173, 190, 239, 17, 34];
    let nonce = [
        71, 83, 101, 99, 114, 101, 116, 78, 111, 110, 99, 101, 33, 33, 33, 33,
    ];
    let token = OutboundToken {
        kind: TokenKind::Delivery,
        tenant_id: "tenant".into(),
        origin_device_id: "sender".into(),
        message_id: "message".into(),
        event_id: None,
        event_status: None,
        generation: 7,
        nonce,
    };
    let lease = ConnectionLease {
        tenant_id: "tenant".into(),
        device_id: "device".into(),
        credential: device("tenant", "device", 10_000).credential,
        generation: 7,
        nonce,
    };
    let new_message = message("message", "pi/target", &payload);
    let delivery = DeliveryAttempt {
        message_id: "message".into(),
        origin_device_id: "sender".into(),
        recipient_device_id: "recipient".into(),
        sender_credential: MemberCredentialEvidence {
            signed_bytes: payload.clone(),
            ..device("tenant", "sender", 10_000).credential
        },
        signed_created_at_ms: 1_000,
        signed_expires_at_ms: 2_000,
        dispatch_deadline_ms: 1_500,
        store_created_at_ms: 1_000,
        to_session: "pi/target".into(),
        from_session: None,
        reply_to: None,
        from_mode: "session".into(),
        payload: payload.clone(),
        token: token.clone(),
    };
    let payload_debug = format!("{payload:?}");
    let nonce_debug = format!("{nonce:?}");
    for debug in [
        format!("{new_message:?}"),
        format!("{delivery:?}"),
        format!("{lease:?}"),
        format!("{token:?}"),
    ] {
        assert!(!debug.contains(&payload_debug), "payload leaked: {debug}");
        assert!(!debug.contains(&nonce_debug), "nonce leaked: {debug}");
    }
}

#[tokio::test]
async fn sqlite_store_queues_offline_and_replays_on_reconnect() {
    let path = TestPath::new("queue");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient-1").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    store.disconnect(&recipient).await.unwrap();

    let outcome = store
        .submit(&sender, message("message-1", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    assert_eq!(outcome.status, MessageStatus::Queued);
    confirm_submit(&store, &sender, &outcome).await;

    let recipient = connect(&store, "tenant", "recipient", "recipient-2").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let claimed = store.claim_outbound(&recipient, 10).await.unwrap();
    assert_eq!(claimed.len(), 1);
    let Outbound::Delivery(delivery) = &claimed[0] else {
        panic!("expected delivery")
    };
    assert_eq!(delivery.message_id, "message-1");
    assert_eq!(delivery.payload, b"opaque");
}

#[tokio::test]
async fn sqlite_store_rejects_new_submissions_at_recipient_manifest_expiry() {
    let path = TestPath::new("expired-target-manifest");
    let clock = clock_at(1_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    let mut manifest = manifest_fixture(&recipient, 1, vec![session("pi/recipient")]);
    manifest.evidence.signed_expires_at_ms = 1_010;
    store.replace_sessions(&recipient, manifest).await.unwrap();
    store.disconnect(&recipient).await.unwrap();
    store
        .submit(&sender, message("before", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    clock.manual().unwrap().advance(10);
    assert_eq!(
        store
            .submit(&sender, message("at-expiry", "pi/recipient", b"opaque"))
            .await,
        Err(StoreError::NotFound)
    );
    let retry = store
        .submit(&sender, message("before", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    assert!(retry.deduplicated);
}

#[tokio::test]
async fn sqlite_store_backfills_delivered_receipt_after_sender_reconnect() {
    let path = TestPath::new("receipt");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender-1").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient-1").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let outcome = store
        .submit(&sender, message("message-1", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    confirm_submit(&store, &sender, &outcome).await;
    store.disconnect(&sender).await.unwrap();

    let claimed = store.claim_outbound(&recipient, 10).await.unwrap();
    let Outbound::Delivery(delivery) = claimed.into_iter().next().unwrap() else {
        panic!("expected delivery")
    };
    store
        .confirm_outbound(&recipient, delivery.token)
        .await
        .unwrap();
    store
        .acknowledge(
            &recipient,
            receipt_fixture(&recipient, "message-1", MessageStatus::Delivered, b"opaque"),
        )
        .await
        .unwrap();

    let sender = connect(&store, "tenant", "sender", "sender-2").await;
    let receipts = store.claim_outbound(&sender, 10).await.unwrap();
    assert_eq!(receipts.len(), 1);
    let Outbound::Receipt(receipt) = &receipts[0] else {
        panic!("expected receipt")
    };
    assert_eq!(receipt.message_id, "message-1");
    assert_eq!(receipt.status, MessageStatus::Delivered);
}

#[tokio::test]
async fn sqlite_store_expires_at_ttl_boundary_and_never_dispatches_expired() {
    let path = TestPath::new("ttl-expiry");
    let clock = clock_at(1_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient-1").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    store.disconnect(&recipient).await.unwrap();
    let outcome = store
        .submit(&sender, message("expires", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    confirm_submit(&store, &sender, &outcome).await;

    clock.manual().unwrap().advance(7 * 24 * 60 * 60 * 1_000);
    let recipient = connect(&store, "tenant", "recipient", "recipient-2").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    assert!(store
        .claim_outbound(&recipient, 10)
        .await
        .unwrap()
        .is_empty());
    // The scans only read. The sweep records the expiry the sender is owed.
    assert_eq!(store.maintain().await.unwrap().expired, 1);
    let receipt = store.claim_outbound(&sender, 10).await.unwrap();
    assert!(matches!(
        receipt.as_slice(),
        [Outbound::Receipt(ReceiptAttempt {
            status: MessageStatus::Expired,
            ..
        })]
    ));
}

#[tokio::test]
async fn relay_candidate_scan_defers_raw_time_to_exact_claim_and_persists_expiry() {
    let path = TestPath::new("candidate-floor");
    let clock = clock_at(1_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let outcome = store
        .submit(
            &sender,
            NewMessage {
                signed_expires_at_ms: 1_500,
                ..message("expires-after-scan", "pi/recipient", b"secret-payload")
            },
        )
        .await
        .unwrap();
    confirm_submit(&store, &sender, &outcome).await;
    let relay = RelayStore::new(store.clone(), std::sync::Arc::new(Faults::default()));

    clock.resume_at(1_500);
    let candidates = relay
        .delivery_candidates(&recipient, None, &[])
        .await
        .unwrap();
    assert_eq!(
        candidates.len(),
        1,
        "metadata scan sampled unpersisted raw time"
    );
    assert_eq!(candidates[0].message_id, "expires-after-scan");
    assert_eq!(candidates[0].origin_device_id, "sender");
    assert_eq!(candidates[0].to_session, "pi/recipient");
    let connection = rusqlite::Connection::open(&path.0).unwrap();
    assert_eq!(
        connection
            .query_row("SELECT floor_ms FROM trusted_store_time", [], |row| row
                .get::<_, i64>(0),)
            .unwrap(),
        1_000,
        "read-only candidate scan advanced trusted time"
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT status FROM messages WHERE message_id='expires-after-scan'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        "accepted",
        "metadata scan transitioned message state"
    );

    let candidate = candidates[0].clone();
    assert!(
        relay
            .claim_delivery(&recipient, candidate.clone())
            .await
            .unwrap()
            .is_none(),
        "authoritative claim returned an expired body"
    );
    assert_eq!(
        connection
            .query_row("SELECT floor_ms FROM trusted_store_time", [], |row| row
                .get::<_, i64>(0),)
            .unwrap(),
        1_500,
        "authoritative claim did not persist its raw time sample"
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT status FROM messages WHERE message_id='expires-after-scan'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        "expired"
    );

    clock.resume_at(1_000);
    assert!(
        relay
            .delivery_candidates(&recipient, None, &[])
            .await
            .unwrap()
            .is_empty(),
        "rollback revived an expired candidate"
    );
    assert!(
        relay
            .claim_delivery(&recipient, candidate)
            .await
            .unwrap()
            .is_none(),
        "rollback revived an expired exact claim"
    );
}

#[tokio::test]
async fn relay_claim_delivery_rejects_future_lease_without_mutating_claim_or_attempts() {
    let path = TestPath::new("future-lease-claim");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let outcome = store
        .submit(&sender, message("future-lease", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    confirm_submit(&store, &sender, &outcome).await;
    let relay = RelayStore::new(store, std::sync::Arc::new(Faults::default()));
    let candidate = relay
        .delivery_candidates(&recipient, None, &[])
        .await
        .unwrap()
        .pop()
        .unwrap();
    let mut future = recipient.clone();
    future.credential.not_before_ms = 1_001;

    assert_eq!(
        relay.claim_delivery(&future, candidate).await,
        Err(StoreError::CredentialExpired)
    );
    let connection = rusqlite::Connection::open(&path.0).unwrap();
    assert_eq!(
        connection
            .query_row(
                "SELECT attempts, delivery_claim_generation IS NULL, delivery_claim_nonce IS NULL
         FROM messages WHERE message_id='future-lease'",
                [],
                |row| Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?
                )),
            )
            .unwrap(),
        (0, true, true)
    );
}

#[tokio::test]
async fn relay_candidate_keysets_cross_page_boundaries_without_gaps_or_duplicates() {
    let path = TestPath::new("candidate-keysets");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender_a = connect(&store, "tenant", "sender-a", "sender-a").await;
    let sender_b = connect(&store, "tenant", "sender-b", "sender-b").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();

    // Admitted against the order the ids and the origins sort in.
    let ids = (0..65)
        .rev()
        .map(|index| format!("message-{index:03}"))
        .collect::<Vec<_>>();
    for id in &ids {
        for sender in [&sender_b, &sender_a] {
            let mut request = message(id, "pi/recipient", b"opaque");
            request.signed_sender_device_id = sender.device_id().into();
            request.envelope_sender = envelope_sender_fixture(sender);
            let outcome = store.submit(sender, request).await.unwrap();
            confirm_submit(&store, sender, &outcome).await;
            rusqlite::Connection::open(&path.0)
                .unwrap()
                .execute(
                    "INSERT INTO message_events(tenant_id, message_id, status, actor_device_id,
                    detail_json, at_ms, origin_device_id, recipient_proof)
                 VALUES ('tenant', ?1, 'held', NULL, '{}', 1000, ?2, NULL)",
                    rusqlite::params![id, sender.device_id()],
                )
                .unwrap();
        }
    }

    let relay = RelayStore::new(store.clone(), std::sync::Arc::new(Faults::default()));
    let mut delivery_after = None;
    let mut deliveries = Vec::new();
    loop {
        let page = relay
            .delivery_candidates(&recipient, delivery_after.clone(), &[])
            .await
            .unwrap();
        if page.is_empty() {
            break;
        }
        delivery_after = page.last().cloned();
        deliveries.extend(page.into_iter().map(|c| (c.message_id, c.origin_device_id)));
    }
    let expected = ids
        .iter()
        .flat_map(|id| ["sender-b", "sender-a"].map(|origin| (id.clone(), origin.to_owned())))
        .collect::<Vec<_>>();
    assert_eq!(deliveries, expected);

    let mut receipt_after = None;
    let mut receipt_ids = Vec::new();
    let mut receipt_messages = Vec::new();
    loop {
        let page = relay
            .receipt_candidates(&sender_a, receipt_after)
            .await
            .unwrap();
        if page.is_empty() {
            break;
        }
        receipt_after = page.last().map(|candidate| candidate.event_id);
        receipt_ids.extend(page.iter().map(|candidate| candidate.event_id));
        receipt_messages.extend(page.into_iter().map(|candidate| candidate.message_id));
    }
    assert!(receipt_ids.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(receipt_messages, ids);

    let mut connection = rusqlite::Connection::open(&path.0).unwrap();
    let tx = connection.transaction().unwrap();
    for position in 1..=130_i64 {
        let endpoint = format!("endpoint-{position:03}");
        tx.execute(
            "INSERT INTO endpoint_directory(tenant_id, owner_device_id, endpoint_id,
                endpoint_generation, expires_at_ms)
             VALUES ('tenant', 'recipient', ?1, 'generation', 5000)",
            [&endpoint],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO endpoint_inbox(position, tenant_id, owner_device_id, endpoint_id,
                endpoint_generation, origin_device_id, message_id, commitment, submission, expires_at_ms)
             VALUES (?1, 'tenant', 'recipient', ?2, 'generation', 'origin', ?3,
                zeroblob(32), '{}', 5000)",
            rusqlite::params![position, endpoint, format!("endpoint-message-{position:03}")],
        ).unwrap();
    }
    tx.commit().unwrap();
    drop(connection);

    let mut endpoint_after = None;
    let mut positions = Vec::new();
    loop {
        let page = store
            .endpoint_candidates(&recipient, endpoint_after)
            .await
            .unwrap();
        if page.is_empty() {
            break;
        }
        endpoint_after = page.last().map(|candidate| candidate.position);
        positions.extend(page.into_iter().map(|candidate| candidate.position));
    }
    assert_eq!(positions, (1..=130_i64).collect::<Vec<_>>());
}

#[tokio::test]
async fn sqlite_store_caps_expiry_at_sender_credential_not_after() {
    let path = TestPath::new("credential-expiry");
    let clock = clock_at(1_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let sender = store
        .connect(
            device("tenant", "sender", 1_500),
            ConnectionId("sender".into()),
        )
        .await
        .unwrap();
    let recipient = connect(&store, "tenant", "recipient", "recipient-1").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    store.disconnect(&recipient).await.unwrap();
    let outcome = store
        .submit(
            &sender,
            NewMessage {
                signed_expires_at_ms: 2_000,
                envelope_sender: envelope_sender_fixture(&sender),
                ..message("expires", "pi/recipient", b"opaque")
            },
        )
        .await
        .unwrap();
    confirm_submit(&store, &sender, &outcome).await;
    clock.manual().unwrap().advance(500);
    store.maintain().await.unwrap();
    let sender = store
        .connect(
            device("tenant", "sender", 5_000),
            ConnectionId("sender-renewed".into()),
        )
        .await
        .unwrap();
    let receipt = store.claim_outbound(&sender, 10).await.unwrap();
    assert!(matches!(
        receipt.as_slice(),
        [Outbound::Receipt(ReceiptAttempt {
            status: MessageStatus::Expired,
            ..
        })]
    ));
}

#[tokio::test]
async fn sqlite_store_rejects_submit_at_sender_expiry_equality() {
    let path = TestPath::new("credential-expiry-equality");
    let clock = clock_at(1_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let sender = store
        .connect(
            device("tenant", "sender", 1_500),
            ConnectionId("sender".into()),
        )
        .await
        .unwrap();
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    clock.manual().unwrap().advance(500);
    assert_eq!(
        store
            .submit(
                &sender,
                NewMessage {
                    signed_expires_at_ms: 2_000,
                    envelope_sender: envelope_sender_fixture(&sender),
                    ..message("at-boundary", "pi/recipient", b"opaque")
                }
            )
            .await,
        Err(StoreError::CredentialExpired)
    );
}

#[tokio::test]
async fn sqlite_store_rejects_directory_claim_and_confirm_after_lease_expiry() {
    let path = TestPath::new("live-lease-expiry");
    let clock = clock_at(1_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let sender = store
        .connect(
            device("tenant", "sender", 1_500),
            ConnectionId("sender".into()),
        )
        .await
        .unwrap();
    let recipient = store
        .connect(
            device("tenant", "recipient", 1_500),
            ConnectionId("recipient".into()),
        )
        .await
        .unwrap();
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let outcome = store
        .submit(
            &sender,
            NewMessage {
                signed_expires_at_ms: 2_000,
                envelope_sender: envelope_sender_fixture(&sender),
                ..message("lease-expiry", "pi/recipient", b"opaque")
            },
        )
        .await
        .unwrap();
    confirm_submit(&store, &sender, &outcome).await;
    let delivery = store.claim_outbound(&recipient, 1).await.unwrap();
    let Outbound::Delivery(delivery) = delivery.into_iter().next().unwrap() else {
        panic!("expected delivery")
    };

    clock.manual().unwrap().advance(500);
    assert_eq!(
        store.list_sessions(&sender).await,
        Err(StoreError::CredentialExpired)
    );
    assert_eq!(
        store.claim_outbound(&recipient, 1).await,
        Err(StoreError::CredentialExpired)
    );
    assert_eq!(
        store.confirm_outbound(&recipient, delivery.token).await,
        Err(StoreError::CredentialExpired)
    );
    assert_eq!(store.disconnect(&recipient).await, Ok(()));
}

#[tokio::test]
async fn sqlite_store_rejects_1001st_without_evicting_oldest() {
    let path = TestPath::new("cap");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient-1").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    store.disconnect(&recipient).await.unwrap();
    for index in 0..1000 {
        store
            .submit(
                &sender,
                message(&format!("message-{index:04}"), "pi/recipient", b"opaque"),
            )
            .await
            .unwrap();
    }
    let retry = store
        .submit(&sender, message("message-0000", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    assert!(retry.deduplicated);
    assert_eq!(
        store
            .submit(&sender, message("message-1000", "pi/recipient", b"opaque"))
            .await,
        Err(StoreError::Capacity)
    );
    let recipient = connect(&store, "tenant", "recipient", "recipient-2").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let first = store.claim_outbound(&recipient, 1).await.unwrap();
    let Outbound::Delivery(first) = &first[0] else {
        panic!("expected delivery")
    };
    assert_eq!(first.message_id, "message-0000");
}

#[tokio::test]
async fn sqlite_store_replays_fifo_by_admission_order_not_message_id() {
    let path = TestPath::new("fifo");
    let clock = clock_at(1_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient-1").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    store.disconnect(&recipient).await.unwrap();
    store
        .submit(&sender, message("zz-older", "pi/recipient", b"oldest"))
        .await
        .unwrap();
    clock.manual().unwrap().advance(1);
    // Same store time: the order of admission, not the message ID, decides.
    store
        .submit(
            &sender,
            message("m-inserted-first", "pi/recipient", b"middle"),
        )
        .await
        .unwrap();
    store
        .submit(
            &sender,
            message("z-inserted-second", "pi/recipient", b"last"),
        )
        .await
        .unwrap();
    store
        .submit(
            &sender,
            message("a-inserted-third", "pi/recipient", b"first"),
        )
        .await
        .unwrap();
    let same_store_time: i64 = rusqlite::Connection::open(&path.0)
        .unwrap()
        .query_row(
            "SELECT COUNT(DISTINCT created_at_ms) FROM messages WHERE message_id != 'zz-older'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(same_store_time, 1);
    let recipient = connect(&store, "tenant", "recipient", "recipient-2").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let claimed = store.claim_outbound(&recipient, 4).await.unwrap();
    assert_eq!(
        delivery_ids(claimed),
        [
            "zz-older",
            "m-inserted-first",
            "z-inserted-second",
            "a-inserted-third",
        ]
    );
}

/// After the wall clock steps back, every message is stored at the floor
/// until real time passes it again.
#[tokio::test]
async fn sqlite_store_delivers_in_admission_order_while_the_clock_is_behind_its_floor() {
    let path = TestPath::new("clock-behind-floor");
    let clock = clock_at(10_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient-1").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    store.disconnect(&recipient).await.unwrap();

    let admitted = ["run-e", "run-b", "run-d", "run-a", "run-c"];
    for (step, id) in (0..).zip(admitted) {
        // Real time goes on, still behind the floor.
        clock.resume_at(4_000 + step * 100);
        store
            .submit(&sender, message(id, "pi/recipient", b"opaque"))
            .await
            .unwrap();
    }
    let store_times = rusqlite::Connection::open(&path.0)
        .unwrap()
        .prepare("SELECT DISTINCT created_at_ms FROM messages")
        .unwrap()
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<_>>();
    assert_eq!(
        store_times,
        [10_000],
        "the floor did not pin the store time"
    );

    let recipient = connect(&store, "tenant", "recipient", "recipient-2").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    assert_eq!(
        delivery_ids(store.claim_outbound(&recipient, 10).await.unwrap()),
        admitted
    );
}

/// The sequence of a message that is gone is not given to a later one.
#[tokio::test]
async fn sqlite_store_never_hands_out_an_admission_sequence_twice() {
    let path = TestPath::new("admission-sequence-reuse");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let connection = rusqlite::Connection::open(&path.0).unwrap();
    connection
        .execute_batch("PRAGMA foreign_keys = ON;")
        .unwrap();
    let sequence = |id: &str| -> i64 {
        connection
            .query_row(
                "SELECT admission_seq FROM messages WHERE message_id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
    };
    for id in ["first", "second"] {
        store
            .submit(&sender, message(id, "pi/recipient", b"opaque"))
            .await
            .unwrap();
    }
    assert_eq!((sequence("first"), sequence("second")), (1, 2));

    // The newest message is collected, so no row holds the highest sequence.
    assert_eq!(
        connection
            .execute("DELETE FROM messages WHERE message_id = 'second'", [])
            .unwrap(),
        1
    );
    store
        .submit(&sender, message("third", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    assert_eq!(sequence("third"), 3);
}

/// The relay holds no message back for an earlier one that is unsettled. A
/// writer may pass over a candidate, and a claim that is released is offered
/// again, by then behind a later message that was already handed out.
#[tokio::test]
async fn relay_delivery_does_not_wait_for_an_earlier_unsettled_message() {
    let path = TestPath::new("no-session-blocking");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    for id in ["1-first", "2-second", "3-third"] {
        let outcome = store
            .submit(&sender, message(id, "pi/recipient", b"opaque"))
            .await
            .unwrap();
        confirm_submit(&store, &sender, &outcome).await;
    }
    let relay = RelayStore::new(store.clone(), std::sync::Arc::new(Faults::default()));
    let offered = relay
        .delivery_candidates(&recipient, None, &[])
        .await
        .unwrap();
    assert_eq!(
        offered
            .iter()
            .map(|candidate| candidate.message_id.as_str())
            .collect::<Vec<_>>(),
        ["1-first", "2-second", "3-third"]
    );

    // Passed over, as after a policy denial: "1-first" stays unclaimed.
    let second = relay
        .claim_delivery(&recipient, offered[1].clone())
        .await
        .unwrap()
        .map(|outbound| delivery_ids(vec![outbound]));
    assert_eq!(
        second,
        Some(vec!["2-second".to_owned()]),
        "an earlier unsettled message held the next one back"
    );

    // Claimed but never written, so released: offered again after "2-second".
    let first = store.claim_outbound(&recipient, 1).await.unwrap();
    let [Outbound::Delivery(first)] = first.as_slice() else {
        panic!("expected the message that was passed over")
    };
    assert_eq!(first.message_id, "1-first");
    relay
        .release_claim(&recipient, first.token.clone())
        .await
        .unwrap();
    assert_eq!(
        delivery_ids(store.claim_outbound(&recipient, 10).await.unwrap()),
        ["1-first", "3-third"]
    );
}

#[tokio::test]
async fn sqlite_store_dedups_identical_retry_and_rejects_conflicting_retry() {
    let path = TestPath::new("dedup");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let first = store
        .submit(&sender, message("same", "pi/recipient", b"original"))
        .await
        .unwrap();
    let retry = store
        .submit(&sender, message("same", "pi/recipient", b"original"))
        .await
        .unwrap();
    assert!(!first.deduplicated);
    assert!(retry.deduplicated);
    assert_eq!(
        store
            .submit(&sender, message("same", "pi/recipient", b"changed"))
            .await,
        Err(StoreError::MessageConflict)
    );
}

#[tokio::test]
async fn sqlite_store_wrong_tenant_and_bystander_cannot_send_ack_or_receive() {
    let path = TestPath::new("authorization");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant-a", "sender", "sender").await;
    let recipient = connect(&store, "tenant-a", "recipient", "recipient").await;
    let bystander = connect(&store, "tenant-a", "bystander", "bystander").await;
    let intruder = connect(&store, "tenant-b", "intruder", "intruder").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    publish(&store, &bystander, vec![session("pi/bystander")])
        .await
        .unwrap();
    assert_eq!(
        store
            .submit(
                &intruder,
                NewMessage {
                    signed_sender_device_id: "intruder".into(),
                    envelope_sender: envelope_sender_fixture(&intruder),
                    ..message("foreign", "pi/recipient", b"bad")
                }
            )
            .await,
        Err(StoreError::NotFound)
    );
    let mut spoofed = message("spoof", "pi/recipient", b"bad");
    spoofed.envelope_sender = envelope_sender_fixture(&sender);
    spoofed.from_session = Some("pi/bystander".into());
    assert_eq!(
        store.submit(&sender, spoofed).await,
        Err(StoreError::NotFound)
    );
    let outcome = store
        .submit(
            &sender,
            NewMessage {
                envelope_sender: envelope_sender_fixture(&sender),
                ..message("legit", "pi/recipient", b"good")
            },
        )
        .await
        .unwrap();
    confirm_submit(&store, &sender, &outcome).await;
    assert_eq!(
        store
            .acknowledge(
                &bystander,
                receipt_fixture(&bystander, "legit", MessageStatus::Delivered, b"good"),
            )
            .await,
        Err(StoreError::NotFound)
    );
    assert!(store
        .claim_outbound(&bystander, 10)
        .await
        .unwrap()
        .is_empty());
    assert!(store
        .claim_outbound(&intruder, 10)
        .await
        .unwrap()
        .is_empty());
    assert!(matches!(
        store
            .claim_outbound(&recipient, 10)
            .await
            .unwrap()
            .as_slice(),
        [Outbound::Delivery(_)]
    ));
}

#[tokio::test]
async fn sqlite_store_bystander_cannot_claim_another_origins_receipt() {
    let path = TestPath::new("bystander-receipt");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    let bystander = connect(&store, "tenant", "bystander", "bystander").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let outcome = store
        .submit(
            &sender,
            message("receipt-isolated", "pi/recipient", b"opaque"),
        )
        .await
        .unwrap();
    confirm_submit(&store, &sender, &outcome).await;
    let delivery = store.claim_outbound(&recipient, 1).await.unwrap();
    let Outbound::Delivery(delivery) = delivery.into_iter().next().unwrap() else {
        panic!("expected delivery")
    };
    store
        .acknowledge(
            &recipient,
            receipt_fixture(
                &recipient,
                delivery.message_id,
                MessageStatus::Delivered,
                b"opaque",
            ),
        )
        .await
        .unwrap();

    assert!(store
        .claim_outbound(&bystander, 10)
        .await
        .unwrap()
        .is_empty());
    assert!(matches!(
        store.claim_outbound(&sender, 10).await.unwrap().as_slice(),
        [Outbound::Receipt(ReceiptAttempt {
            message_id,
            status: MessageStatus::Delivered,
            ..
        })] if message_id == "receipt-isolated"
    ));
}

#[tokio::test]
async fn sqlite_store_retries_whole_transaction_after_busy() {
    let path = TestPath::new("busy-retry");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    store.disconnect(&recipient).await.unwrap();

    let competitor = rusqlite::Connection::open(&path.0).unwrap();
    competitor
        .execute_batch("PRAGMA busy_timeout = 0; BEGIN IMMEDIATE;")
        .unwrap();
    let submitting = {
        let store = store.clone();
        let sender = sender.clone();
        tokio::spawn(async move {
            store
                .submit(&sender, message("after-busy", "pi/recipient", b"opaque"))
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    competitor.execute_batch("COMMIT").unwrap();
    let outcome = submitting.await.unwrap().unwrap();
    assert_eq!(outcome.status, MessageStatus::Queued);
}

#[tokio::test]
async fn sqlite_store_concurrent_submissions_cannot_exceed_cap() {
    let path = TestPath::new("concurrent-cap");
    let clock = clock_at(1_000);
    const CAP: usize = 20;
    let policy = Policy {
        per_session_cap: CAP,
        ..Policy::default()
    };
    let store = SqliteStore::open(&path.0, clock.clone(), policy.clone())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(
        &store,
        &recipient,
        vec![session("pi/recipient"), session("pi/probe")],
    )
    .await
    .unwrap();
    store.disconnect(&recipient).await.unwrap();
    drop(store);

    let first = SqliteStore::open_unlocked_for_test(&path.0, clock.clone(), policy.clone())
        .await
        .unwrap();
    let second = SqliteStore::open_unlocked_for_test(&path.0, clock, policy)
        .await
        .unwrap();

    let competitor = rusqlite::Connection::open(&path.0).unwrap();
    competitor
        .execute_batch("PRAGMA busy_timeout = 0; BEGIN IMMEDIATE;")
        .unwrap();
    let probe = {
        let store = first.clone();
        let sender = sender.clone();
        tokio::spawn(async move {
            store
                .submit(
                    &sender,
                    NewMessage {
                        expected_recipient_device_id: "recipient".into(),
                        ..message("immediate-probe", "pi/probe", b"opaque")
                    },
                )
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    competitor.execute_batch("COMMIT").unwrap();
    assert!(
        probe.await.unwrap().is_ok(),
        "domain transaction did not wait at BEGIN IMMEDIATE"
    );

    // Race both independent writers for the last slot. With a full queue of
    // writes on each connection, one can monopolize the WAL writer lock across
    // enough slow FULL commits to exhaust the other's busy timeout.
    let submit = |index| {
        let store = if index % 2 == 0 { &first } else { &second };
        store.submit(
            &sender,
            message(&format!("concurrent-{index}"), "pi/recipient", b"opaque"),
        )
    };
    let last_slot = CAP - 1;
    for index in 0..last_slot {
        submit(index).await.unwrap();
    }
    let outcomes = futures_util::future::join_all((last_slot..2 * CAP).map(submit)).await;
    let mut admitted = 0;
    let mut rejected = 0;
    for (index, outcome) in (last_slot..).zip(outcomes) {
        match outcome {
            Ok(_) => admitted += 1,
            Err(StoreError::Capacity) => rejected += 1,
            Err(e) => panic!("unexpected error for concurrent-{index}: {e:?}"),
        }
    }
    assert_eq!((admitted, rejected), (1, CAP));
}

#[tokio::test]
async fn sqlite_store_requeues_claimed_delivery_after_reopen() {
    let path = TestPath::new("delivery-recovery");
    let clock = clock_at(1_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient-1").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let outcome = store
        .submit(&sender, message("recover", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    confirm_submit(&store, &sender, &outcome).await;
    assert!(matches!(
        store
            .claim_outbound(&recipient, 1)
            .await
            .unwrap()
            .as_slice(),
        [Outbound::Delivery(_)]
    ));
    drop(store);

    let store = SqliteStore::open(&path.0, clock, Policy::default())
        .await
        .unwrap();
    let recipient = connect(&store, "tenant", "recipient", "recipient-2").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    assert!(matches!(
        store.claim_outbound(&recipient, 1).await.unwrap().as_slice(),
        [Outbound::Delivery(DeliveryAttempt { message_id, .. })] if message_id == "recover"
    ));
}

#[tokio::test]
async fn sqlite_store_replays_unconfirmed_receipt_after_reopen() {
    let path = TestPath::new("receipt-recovery");
    let clock = clock_at(1_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender-1").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let outcome = store
        .submit(&sender, message("recover", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    confirm_submit(&store, &sender, &outcome).await;
    let delivery = store.claim_outbound(&recipient, 1).await.unwrap();
    let Outbound::Delivery(delivery) = delivery.into_iter().next().unwrap() else {
        panic!("expected delivery")
    };
    store
        .confirm_outbound(&recipient, delivery.token)
        .await
        .unwrap();
    store
        .acknowledge(
            &recipient,
            receipt_fixture(&recipient, "recover", MessageStatus::Delivered, b"opaque"),
        )
        .await
        .unwrap();
    assert!(matches!(
        store.claim_outbound(&sender, 1).await.unwrap().as_slice(),
        [Outbound::Receipt(_)]
    ));
    drop(store);

    let store = SqliteStore::open(&path.0, clock, Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender-2").await;
    assert!(matches!(
        store.claim_outbound(&sender, 1).await.unwrap().as_slice(),
        [Outbound::Receipt(ReceiptAttempt { message_id, status: MessageStatus::Delivered, .. })]
            if message_id == "recover"
    ));
}

#[tokio::test]
async fn sqlite_store_retries_busy_database_configuration() {
    let path = TestPath::new("busy-configuration");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    drop(store);
    let competitor = rusqlite::Connection::open(&path.0).unwrap();
    competitor
        .execute_batch("PRAGMA journal_mode = DELETE; PRAGMA busy_timeout = 0; BEGIN EXCLUSIVE;")
        .unwrap();
    let opening = {
        let path = path.0.clone();
        tokio::spawn(
            async move { SqliteStore::open(path, clock_at(1_000), Policy::default()).await },
        )
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    competitor.execute_batch("COMMIT").unwrap();
    opening.await.unwrap().unwrap();
}

#[tokio::test]
async fn sqlite_store_retries_busy_startup_migration() {
    let path = TestPath::new("busy-migration");
    legacy_schema_fixture(&path, 2, false);
    let competitor = rusqlite::Connection::open(&path.0).unwrap();
    competitor
        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA busy_timeout = 0; BEGIN IMMEDIATE;")
        .unwrap();
    let opening = {
        let path = path.0.clone();
        tokio::spawn(
            async move { SqliteStore::open(path, clock_at(1_000), Policy::default()).await },
        )
    };
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    competitor.execute_batch("COMMIT").unwrap();
    let reopened = opening.await.unwrap().unwrap();
    drop(reopened);
    let version: i64 = competitor
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(version, 8);
}

#[tokio::test]
async fn sqlite_store_retries_busy_startup_recovery() {
    let path = TestPath::new("busy-recovery");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let outcome = store
        .submit(&sender, message("claimed", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    confirm_submit(&store, &sender, &outcome).await;
    assert!(matches!(
        store
            .claim_outbound(&recipient, 1)
            .await
            .unwrap()
            .as_slice(),
        [Outbound::Delivery(_)]
    ));
    drop(store);

    let competitor = rusqlite::Connection::open(&path.0).unwrap();
    competitor
        .execute_batch("PRAGMA busy_timeout = 0; BEGIN IMMEDIATE;")
        .unwrap();
    let opening = {
        let path = path.0.clone();
        tokio::spawn(
            async move { SqliteStore::open(path, clock_at(1_000), Policy::default()).await },
        )
    };
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    competitor.execute_batch("COMMIT").unwrap();
    let reopened = opening.await.unwrap().unwrap();
    let online_devices: i64 = competitor
        .query_row(
            "SELECT COUNT(*) FROM devices WHERE online != 0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let online_sessions: i64 = competitor
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE online != 0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let delivery_claims: i64 = competitor
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE delivery_claim_generation IS NOT NULL OR delivery_claim_nonce IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        (online_devices, online_sessions, delivery_claims),
        (0, 0, 0)
    );
    drop(reopened);
}

#[tokio::test]
async fn sqlite_store_global_maintenance_queries_use_global_indexes() {
    let path = TestPath::new("maintenance-indexes");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    drop(store);
    let connection = rusqlite::Connection::open(&path.0).unwrap();
    let explain = |sql: &str, params: &[i64]| {
        let sql = format!("EXPLAIN QUERY PLAN {sql}");
        let mut statement = connection.prepare(&sql).unwrap();
        statement
            .query_map(rusqlite::params_from_iter(params), |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let explain_raw = |sql: &str| explain(sql, &[]);
    let expiry = explain(super::sqlite::EXPIRY_SQL, &[1_000, 64]);
    assert!(expiry.contains("messages_expiry"), "{expiry}");
    let gc = explain(super::sqlite::GC_SQL, &[1_000, 64, 1_000]);
    assert!(gc.contains("messages_gc"), "{gc}");
    let endpoint_expiry = explain_raw(
        "SELECT position FROM endpoint_inbox
         WHERE expires_at_ms <= 1000 AND submission IS NOT NULL
         ORDER BY expires_at_ms LIMIT 64",
    );
    assert!(
        endpoint_expiry.contains("endpoint_inbox_expiry_live"),
        "{endpoint_expiry}"
    );
    let delivery_claims = explain_raw(
        "SELECT message_id FROM messages
         WHERE tenant_id='tenant' AND to_device_id='device'
           AND delivery_claim_generation IS NOT NULL",
    );
    assert!(
        delivery_claims.contains("messages_active_delivery_claim"),
        "{delivery_claims}"
    );
    let receipt_claims = explain_raw(
        "SELECT id FROM message_events
         WHERE tenant_id='tenant' AND origin_device_id='device'
           AND receipt_claim_generation IS NOT NULL",
    );
    assert!(
        receipt_claims.contains("message_events_active_receipt_claim"),
        "{receipt_claims}"
    );
    let unclaimed_receipts = explain_raw(
        "SELECT id FROM message_events
         WHERE tenant_id='tenant' AND origin_device_id='device'
           AND receipt_claim_generation IS NULL ORDER BY id LIMIT 1",
    );
    assert!(
        unclaimed_receipts.contains("message_events_unclaimed_receipt"),
        "{unclaimed_receipts}"
    );
}

#[tokio::test]
async fn sqlite_store_candidate_continuations_use_index_seek_bounds() {
    let path = TestPath::new("candidate-seek-bounds");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    drop(store);
    let connection = rusqlite::Connection::open(&path.0).unwrap();

    let delivery_sql = super::sqlite::relay_connect::delivery_candidates_sql(true);
    assert!(!delivery_sql.contains("(?4 IS NULL OR"), "{delivery_sql}");
    let delivery = explain_query_plan(
        &connection,
        delivery_sql,
        rusqlite::params!["tenant", "device", 1_000_i64, 1_i64, 64_i64, "[]"],
    );
    // The paused list is read once, not for every message.
    assert!(!delivery.contains("CORRELATED"), "{delivery}");
    assert!(!delivery.contains("TEMP B-TREE"), "{delivery}");
    assert!(delivery.contains("messages_replay_device"), "{delivery}");
    assert!(delivery.contains("admission_seq>?"), "{delivery}");
    let first_page = explain_query_plan(
        &connection,
        super::sqlite::relay_connect::delivery_candidates_sql(false),
        rusqlite::params!["tenant", "device", 1_000_i64, 64_i64, "[]"],
    );
    assert!(!first_page.contains("TEMP B-TREE"), "{first_page}");
    assert!(
        first_page.contains("messages_replay_device"),
        "{first_page}"
    );

    let receipt_sql = super::sqlite::relay_connect::receipt_candidates_sql(true);
    assert!(!receipt_sql.contains("(?4 IS NULL OR"), "{receipt_sql}");
    let receipt = explain_query_plan(
        &connection,
        receipt_sql,
        rusqlite::params!["tenant", "origin", 1_000_i64, 1_i64, 64_i64],
    );
    assert!(
        receipt.contains("message_events_unclaimed_receipt"),
        "{receipt}"
    );
    assert!(receipt.contains("id>?"), "{receipt}");

    let endpoint_sql = super::sqlite::endpoints::endpoint_candidates_sql(true);
    assert!(!endpoint_sql.contains("(?7 IS NULL OR"), "{endpoint_sql}");
    let endpoint = explain_query_plan(
        &connection,
        endpoint_sql,
        rusqlite::params![
            "tenant",
            "owner",
            1_000_i64,
            1_i64,
            &[0_u8; 16],
            b"credential",
            1_i64,
            64_i64,
        ],
    );
    assert!(
        endpoint.contains("endpoint_inbox_replay_owner"),
        "{endpoint}"
    );
    assert!(endpoint.contains("position>?"), "{endpoint}");
}

#[tokio::test]
async fn sqlite_store_event_proof_constraint_matches_status_contract() {
    let path = TestPath::new("event-proof-constraint");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let outcome = store
        .submit(&sender, message("constraint", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    confirm_submit(&store, &sender, &outcome).await;

    let connection = rusqlite::Connection::open(&path.0).unwrap();
    for status in ["held", "unknown", "denied", "dropped"] {
        connection
            .execute(
                "INSERT INTO message_events(tenant_id,message_id,status,actor_device_id,
                    detail_json,at_ms,origin_device_id,recipient_proof)
                 VALUES ('tenant','constraint',?1,NULL,'{}',1000,'sender',NULL)",
                [status],
            )
            .unwrap();
    }
    assert!(connection
        .execute(
            "INSERT INTO message_events(tenant_id,message_id,status,actor_device_id,
                detail_json,at_ms,origin_device_id,recipient_proof)
             VALUES ('tenant','constraint','delivered',NULL,'{}',1000,'sender',NULL)",
            [],
        )
        .is_err());
    for status in ["delivered", "refused"] {
        assert!(connection
            .execute(
                "INSERT INTO message_events(tenant_id,message_id,status,actor_device_id,
                    detail_json,at_ms,origin_device_id,recipient_proof)
                 VALUES ('tenant','constraint',?1,NULL,'{}',1000,'sender',NULL)",
                [status],
            )
            .is_err());
        connection
            .execute(
                "INSERT INTO message_events(tenant_id,message_id,status,actor_device_id,
                    detail_json,at_ms,origin_device_id,recipient_proof)
                 VALUES ('tenant','constraint',?1,NULL,'{}',1000,'sender',X'01')",
                [status],
            )
            .unwrap();
    }
}

#[test]
fn sqlite_store_v3_refused_events_require_recipient_proof() {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    connection
        .execute_batch(include_str!("migrations/001_initial.sql"))
        .unwrap();
    connection
        .execute_batch(include_str!(
            "migrations/002_global_maintenance_indexes.sql"
        ))
        .unwrap();
    connection
        .execute_batch(include_str!("migrations/003_origin_scoped_messages.sql"))
        .unwrap();
    connection
        .execute_batch(
            "INSERT INTO tenants VALUES ('tenant', 0);
             INSERT INTO devices(
                tenant_id, device_id, credential_not_after_ms, last_seen_at_ms
             ) VALUES
                ('tenant', 'sender', 10000, 0),
                ('tenant', 'recipient', 10000, 0);
             INSERT INTO sessions(
                tenant_id, session_id, owner_device_id, name, harness,
                metadata_json, online, last_seen_at_ms
             ) VALUES ('tenant', 'pi/recipient', 'recipient', NULL, 'pi', '{}', 1, 0);
             INSERT INTO messages(
                tenant_id, message_id, origin_device_id, to_session_id,
                to_device_id, from_mode, payload, status, sender_not_after_ms,
                sender_not_before_ms, sender_credential, signed_created_at_ms,
                signed_expires_at_ms, receipt_deadline_ms, envelope_commitment,
                created_at_ms, updated_at_ms, expires_at_ms
             ) VALUES (
                'tenant', 'refused-event', 'sender', 'pi/recipient', 'recipient',
                'session', X'41', 'refused', 10000, 0, X'01', 1000, 5000, 5000,
                zeroblob(32), 1000, 1000, 5000
             );",
        )
        .unwrap();
    assert!(connection
        .execute(
            "INSERT INTO message_events(
                tenant_id,message_id,status,actor_device_id,detail_json,at_ms,
                origin_device_id,recipient_proof
             ) VALUES ('tenant','refused-event','refused',NULL,'{}',1000,'sender',NULL)",
            [],
        )
        .is_err());
    connection
        .execute(
            "INSERT INTO message_events(
                tenant_id,message_id,status,actor_device_id,detail_json,at_ms,
                origin_device_id,recipient_proof
             ) VALUES ('tenant','refused-event','refused',NULL,'{}',1000,'sender',X'01')",
            [],
        )
        .unwrap();
}

// migration safety: build the deployed v4 schema from migrations 1-4 rather
// than relabeling a database whose tables and indexes were already rebuilt by v5.
#[tokio::test]
async fn sqlite_store_v5_migrates_a_real_v4_schema() {
    let path = TestPath::new("v5-event-migration");
    let connection = rusqlite::Connection::open(&path.0).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE schema_migrations(
                version INTEGER PRIMARY KEY,
                applied_at_ms INTEGER NOT NULL
             );
             INSERT INTO schema_migrations VALUES (1, 0);",
        )
        .unwrap();
    connection
        .execute_batch(include_str!("migrations/001_initial.sql"))
        .unwrap();
    connection
        .execute_batch(include_str!(
            "migrations/002_global_maintenance_indexes.sql"
        ))
        .unwrap();
    connection
        .execute("INSERT INTO schema_migrations VALUES (2, 0)", [])
        .unwrap();
    connection
        .execute_batch(include_str!("migrations/003_origin_scoped_messages.sql"))
        .unwrap();
    connection
        .execute("INSERT INTO schema_migrations VALUES (3, 0)", [])
        .unwrap();
    connection
        .execute_batch(include_str!("migrations/004_endpoint_inbox.sql"))
        .unwrap();
    connection
        .execute("INSERT INTO schema_migrations VALUES (4, 0)", [])
        .unwrap();
    assert_eq!(
        connection
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        4
    );

    connection
        .execute_batch(
            "INSERT INTO tenants VALUES ('tenant', 0);
             INSERT INTO devices(
                tenant_id, device_id, credential_not_after_ms, last_seen_at_ms
             ) VALUES
                ('tenant', 'sender', 10000, 0),
                ('tenant', 'recipient', 10000, 0);
             INSERT INTO sessions(
                tenant_id, session_id, owner_device_id, name, harness,
                metadata_json, online, last_seen_at_ms
             ) VALUES ('tenant', 'pi/recipient', 'recipient', NULL, 'pi', '{}', 1, 0);
             INSERT INTO messages(
                tenant_id, message_id, origin_device_id, to_session_id,
                to_device_id, from_mode, payload, status, sender_not_after_ms,
                sender_not_before_ms, sender_credential, signed_created_at_ms,
                signed_expires_at_ms, receipt_deadline_ms, envelope_commitment,
                created_at_ms, updated_at_ms, expires_at_ms
             ) VALUES (
                'tenant', 'legacy-event', 'sender', 'pi/recipient', 'recipient',
                'session', X'41', 'held', 10000, 0, X'01', 1000, 5000, 5000,
                zeroblob(32), 1000, 1000, 5000
             );
             PRAGMA ignore_check_constraints = ON;
             INSERT INTO message_events(
                tenant_id, message_id, status, actor_device_id, detail_json,
                at_ms, origin_device_id, recipient_proof
             ) VALUES (
                'tenant', 'legacy-event', 'held', NULL, '{}', 1000, 'sender', X'01'
             );
             PRAGMA ignore_check_constraints = OFF;
             INSERT INTO endpoint_inbox(
                position, tenant_id, owner_device_id, endpoint_id,
                endpoint_generation, origin_device_id, message_id, commitment,
                submission, expires_at_ms
             ) VALUES (
                1, 'tenant', 'recipient', 'ep', 'generation', 'sender',
                'endpoint-message', zeroblob(32), '{}', 5000
             );",
        )
        .unwrap();
    drop(connection);

    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    drop(store);

    let connection = rusqlite::Connection::open(&path.0).unwrap();
    assert_eq!(
        connection
            .query_row(
                "SELECT COUNT(*) FROM endpoint_inbox WHERE message_id='endpoint-message'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
        1
    );
    assert!(connection
        .query_row(
            "SELECT recipient_proof IS NULL FROM message_events
             WHERE message_id='legacy-event' AND status='held'",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap());
    assert!(connection
        .execute(
            "INSERT INTO message_events(
                tenant_id,message_id,status,actor_device_id,detail_json,at_ms,
                origin_device_id,recipient_proof
             ) VALUES ('tenant','legacy-event','held',NULL,'{}',1000,'sender',X'01')",
            [],
        )
        .is_err());
    assert!(connection
        .execute(
            "INSERT INTO message_events(
                tenant_id,message_id,status,actor_device_id,detail_json,at_ms,
                origin_device_id,recipient_proof
             ) VALUES ('tenant','legacy-event','refused',NULL,'{}',1000,'sender',NULL)",
            [],
        )
        .is_err());
    connection
        .execute(
            "INSERT INTO message_events(
                tenant_id,message_id,status,actor_device_id,detail_json,at_ms,
                origin_device_id,recipient_proof
             ) VALUES ('tenant','legacy-event','refused',NULL,'{}',1000,'sender',X'01')",
            [],
        )
        .unwrap();

    for (name, predicate) in [
        (
            "message_events_by_message",
            "message_events(tenant_id,origin_device_id,message_id,id)",
        ),
        (
            "message_events_active_receipt_claim",
            "wherereceipt_claim_generationisnotnull",
        ),
        (
            "message_events_unclaimed_receipt",
            "wherereceipt_claim_generationisnull",
        ),
        (
            "messages_active_delivery_claim",
            "wheredelivery_claim_generationisnotnull",
        ),
        ("endpoint_inbox_expiry_live", "wheresubmissionisnotnull"),
        (
            "endpoint_inbox_replay_owner",
            "endpoint_inbox(tenant_id,owner_device_id,position)",
        ),
    ] {
        let sql: String = connection
            .query_row(
                "SELECT lower(replace(replace(sql, char(10), ''), ' ', ''))
                 FROM sqlite_master WHERE type='index' AND name=?1",
                [name],
                |row| row.get(0),
            )
            .unwrap();
        assert!(sql.contains(predicate), "unexpected {name}: {sql}");
    }
    assert_eq!(
        connection
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        8
    );
}

#[tokio::test]
async fn sqlite_store_v6_migration_materializes_live_explicit_endpoint_unknown() {
    let path = TestPath::new("v6-endpoint-unknown-migration");
    let connection = deployed_schema_fixture(&path, 5);
    connection
        .execute_batch(
            "INSERT INTO endpoint_inbox(tenant_id,owner_device_id,endpoint_id,endpoint_generation,
                origin_device_id,message_id,commitment,submission,expires_at_ms,receipt)
            VALUES ('tenant','owner','webhook/hook','00000000-0000-0000-0000-000000000001',
                'origin','legacy-unknown',zeroblob(32),NULL,2000,NULL);",
        )
        .unwrap();
    drop(connection);

    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    drop(store);
    let connection = rusqlite::Connection::open(&path.0).unwrap();
    assert!(connection
        .query_row(
            "SELECT unknown != 0 FROM endpoint_inbox WHERE message_id='legacy-unknown'",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap());
}

/// The schema a relay at `version` had deployed, built from the migration
/// files rather than by undoing later migrations on a current database.
fn deployed_schema_fixture(path: &TestPath, version: usize) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(&path.0).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE schema_migrations(
                version INTEGER PRIMARY KEY,
                applied_at_ms INTEGER NOT NULL
             );",
        )
        .unwrap();
    let migrations = [
        include_str!("migrations/001_initial.sql"),
        include_str!("migrations/002_global_maintenance_indexes.sql"),
        include_str!("migrations/003_origin_scoped_messages.sql"),
        include_str!("migrations/004_endpoint_inbox.sql"),
        include_str!("migrations/005_store_hardening.sql"),
        include_str!("migrations/006_endpoint_unknown.sql"),
        include_str!("migrations/007_candidate_seek_indexes.sql"),
    ];
    for (applied, migration) in (1_i64..).zip(migrations.into_iter().take(version)) {
        connection.execute_batch(migration).unwrap();
        connection
            .execute("INSERT INTO schema_migrations VALUES (?1, 0)", [applied])
            .unwrap();
    }
    connection
}

// migration safety: a relay that upgrades with messages waiting offers them in
// the order it would have before, and everything admitted later comes after.
#[tokio::test]
async fn sqlite_store_v8_migration_keeps_the_queued_order_and_continues_the_sequence() {
    let path = TestPath::new("v8-admission-order-migration");
    let connection = deployed_schema_fixture(&path, 7);
    connection
        .execute_batch(
            "INSERT INTO tenants VALUES ('tenant', 0);
             INSERT INTO devices(
                tenant_id, device_id, credential_not_after_ms, last_seen_at_ms
             ) VALUES
                ('tenant', 'sender', 10000000000, 0),
                ('tenant', 'recipient', 10000000000, 0);
             INSERT INTO sessions(
                tenant_id, session_id, owner_device_id, name, harness,
                metadata_json, online, last_seen_at_ms
             ) VALUES ('tenant', 'pi/recipient', 'recipient', NULL, 'pi', '{}', 0, 0);
             UPDATE trusted_store_time SET floor_ms = 2000;",
        )
        .unwrap();
    // Not written in the order they were offered in.
    for (id, status, created_at_ms) in [
        ("c-late", "queued", 2_000),
        ("b-tie", "queued", 1_000),
        ("a-tie", "queued", 1_000),
        ("d-settled", "expired", 500),
    ] {
        connection
            .execute(
                "INSERT INTO messages(
                    tenant_id, message_id, origin_device_id, to_session_id,
                    to_device_id, from_mode, payload, status, sender_not_after_ms,
                    sender_not_before_ms, sender_credential, signed_created_at_ms,
                    signed_expires_at_ms, receipt_deadline_ms, envelope_commitment,
                    created_at_ms, updated_at_ms, expires_at_ms
                 ) VALUES (
                    'tenant', ?1, 'sender', 'pi/recipient', 'recipient', 'session',
                    X'41', ?2, 10000000000, 0, X'01', 1000, 9000000, 9000000,
                    zeroblob(32), ?3, ?3, 9000000
                 )",
                rusqlite::params![id, status, created_at_ms],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message_events(
                    tenant_id, message_id, status, actor_device_id, detail_json,
                    at_ms, origin_device_id
                 ) VALUES ('tenant', ?1, ?2, NULL, '{\"before\":8}', ?3, 'sender')",
                rusqlite::params![id, status, created_at_ms],
            )
            .unwrap();
    }
    drop(connection);

    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    // Stored at the floor, the store time of "c-late", under an id that sorts
    // before every queued one.
    store
        .submit(&sender, message("0-new", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    assert_eq!(
        delivery_ids(store.claim_outbound(&recipient, 10).await.unwrap()),
        ["a-tie", "b-tie", "c-late", "0-new"]
    );
    drop(store);

    let connection = rusqlite::Connection::open(&path.0).unwrap();
    let sequences = connection
        .prepare("SELECT message_id, admission_seq FROM messages ORDER BY admission_seq")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<_>>();
    assert_eq!(
        sequences,
        [
            ("d-settled".to_owned(), 1),
            ("a-tie".to_owned(), 2),
            ("b-tie".to_owned(), 3),
            ("c-late".to_owned(), 4),
            ("0-new".to_owned(), 5),
        ]
    );
    let (last_seq, version, legacy_events): (i64, i64, i64) = connection
        .query_row(
            "SELECT (SELECT last_seq FROM message_admission),
                    (SELECT MAX(version) FROM schema_migrations),
                    (SELECT COUNT(*) FROM message_events WHERE detail_json = '{\"before\":8}')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!((last_seq, version, legacy_events), (5, 8, 4));
    let indexes = connection
        .prepare(
            "SELECT name, lower(replace(replace(sql, char(10), ''), ' ', ''))
             FROM sqlite_master WHERE type = 'index' AND name IN
                ('messages_admission_seq', 'messages_replay_device', 'messages_fifo_session')
             ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<_>>();
    let [(unique, unique_sql), (replay, replay_sql)] = indexes.as_slice() else {
        panic!("unexpected indexes: {indexes:?}")
    };
    assert_eq!(
        (unique.as_str(), replay.as_str()),
        ("messages_admission_seq", "messages_replay_device")
    );
    assert!(
        unique_sql.starts_with("createuniqueindex"),
        "unexpected {unique}: {unique_sql}"
    );
    assert!(
        replay_sql.contains("messages(tenant_id,to_device_id,admission_seq)where"),
        "unexpected {replay}: {replay_sql}"
    );
}

#[tokio::test]
async fn sqlite_store_migration_is_idempotent_and_rejects_newer_schema() {
    let failed = TestPath::new("failed-migration");
    let connection = rusqlite::Connection::open(&failed.0).unwrap();
    connection
        .execute("CREATE TABLE tenants(bad INTEGER)", [])
        .unwrap();
    drop(connection);
    assert!(matches!(
        SqliteStore::open(&failed.0, clock_at(1_000), Policy::default()).await,
        Err(StoreError::Migration)
    ));
    let connection = rusqlite::Connection::open(&failed.0).unwrap();
    let migration_table: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!migration_table, "failed migration leaked partial schema");
    connection.execute("DROP TABLE tenants", []).unwrap();
    drop(connection);
    SqliteStore::open(&failed.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();

    let path = TestPath::new("migration");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    drop(store);
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    drop(store);
    let connection = rusqlite::Connection::open(&path.0).unwrap();
    connection
        .execute(
            "INSERT INTO schema_migrations(version, applied_at_ms) VALUES (9, 0)",
            [],
        )
        .unwrap();
    drop(connection);
    assert!(matches!(
        SqliteStore::open(&path.0, clock_at(1_000), Policy::default()).await,
        Err(StoreError::SchemaTooNew)
    ));
}

#[tokio::test]
async fn sqlite_store_reserves_submit_receipt_and_enforces_cursor_order() {
    let path = TestPath::new("receipt-order");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let outcome = store
        .submit(&sender, message("ordered", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    assert!(store.claim_outbound(&sender, 10).await.unwrap().is_empty());
    confirm_submit(&store, &sender, &outcome).await;
    let delivery = store.claim_outbound(&recipient, 1).await.unwrap();
    let Outbound::Delivery(delivery) = delivery.into_iter().next().unwrap() else {
        panic!("expected delivery")
    };
    store
        .acknowledge(
            &recipient,
            receipt_fixture(
                &recipient,
                delivery.message_id,
                MessageStatus::Delivered,
                b"opaque",
            ),
        )
        .await
        .unwrap();
    let receipts = store.claim_outbound(&sender, 1).await.unwrap();
    let Outbound::Receipt(first) = receipts.into_iter().next().unwrap() else {
        panic!("expected receipt")
    };
    assert_eq!(first.status, MessageStatus::Delivered);
    let mut skipped = first.token.clone();
    skipped.event_id = skipped.event_id.map(|id| id + 1);
    assert_eq!(
        store.confirm_outbound(&sender, skipped).await,
        Err(StoreError::InvalidTransition)
    );
    let mut wrong_status = first.token.clone();
    wrong_status.event_status = Some(MessageStatus::Read);
    assert_eq!(
        store.confirm_outbound(&sender, wrong_status).await,
        Err(StoreError::InvalidTransition)
    );
    store.confirm_outbound(&sender, first.token).await.unwrap();
}

#[tokio::test]
async fn sqlite_store_dedup_does_not_borrow_same_lease_backfill_token() {
    let path = TestPath::new("dedup-backfill");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender-1").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    store.disconnect(&recipient).await.unwrap();
    let request = message("interleaved", "pi/recipient", b"opaque");
    let initial = store.submit(&sender, request.clone()).await.unwrap();
    assert_eq!(initial.status, MessageStatus::Queued);
    store.disconnect(&sender).await.unwrap();
    let sender = connect(&store, "tenant", "sender", "sender-2").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient-2").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    assert_eq!(store.claim_outbound(&recipient, 1).await.unwrap().len(), 1);
    let Outbound::Receipt(backfill) = store
        .claim_outbound(&sender, 1)
        .await
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!("expected receipt")
    };
    assert_eq!(backfill.status, MessageStatus::Queued);
    let retry = store.submit(&sender, request).await.unwrap();
    assert_eq!(retry.status, MessageStatus::Accepted);
    assert!(
        retry.initial_receipt_token.is_none(),
        "dedup ACK must not confirm a different event"
    );
    assert!(store.claim_outbound(&sender, 1).await.unwrap().is_empty());
    store
        .confirm_outbound(&sender, backfill.token)
        .await
        .unwrap();
    // The acceptance is not pushed: the reply to the retry carried it.
    assert!(store.claim_outbound(&sender, 1).await.unwrap().is_empty());
}

#[tokio::test]
async fn sqlite_store_snapshot_omit_and_readd_releases_delivery_claim() {
    let path = TestPath::new("snapshot-reclaim");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let outcome = store
        .submit(&sender, message("reclaim", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    confirm_submit(&store, &sender, &outcome).await;
    assert!(matches!(
        store
            .claim_outbound(&recipient, 1)
            .await
            .unwrap()
            .as_slice(),
        [Outbound::Delivery(_)]
    ));
    publish(&store, &recipient, vec![]).await.unwrap();
    assert!(
        store
            .claim_outbound(&recipient, 1)
            .await
            .unwrap()
            .is_empty(),
        "an omitted target session remained dispatchable"
    );
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    assert!(matches!(
        store.claim_outbound(&recipient, 1).await.unwrap().as_slice(),
        [Outbound::Delivery(DeliveryAttempt { message_id, .. })] if message_id == "reclaim"
    ));
}

#[tokio::test]
async fn sqlite_store_credential_renewal_does_not_extend_existing_message() {
    let path = TestPath::new("renewal-expiry");
    let clock = clock_at(1_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let sender = store
        .connect(
            device("tenant", "sender", 1_500),
            ConnectionId("sender-1".into()),
        )
        .await
        .unwrap();
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    store.disconnect(&recipient).await.unwrap();
    let outcome = store
        .submit(
            &sender,
            NewMessage {
                signed_expires_at_ms: 2_000,
                envelope_sender: envelope_sender_fixture(&sender),
                ..message("renewal", "pi/recipient", b"opaque")
            },
        )
        .await
        .unwrap();
    confirm_submit(&store, &sender, &outcome).await;
    let sender = store
        .connect(
            device("tenant", "sender", 10_000),
            ConnectionId("sender-2".into()),
        )
        .await
        .unwrap();
    clock.manual().unwrap().advance(500);
    store.maintain().await.unwrap();
    assert!(matches!(
        store.claim_outbound(&sender, 1).await.unwrap().as_slice(),
        [Outbound::Receipt(ReceiptAttempt {
            status: MessageStatus::Expired,
            ..
        })]
    ));
}

#[tokio::test]
async fn sqlite_store_submit_pins_expected_recipient_and_round_trips_signed_metadata() {
    let path = TestPath::new("pin-provenance");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let original = device("tenant", "sender", 8_000).credential;
    assert_ne!(sender.credential(), &original);
    publish(&store, &sender, vec![session("pi/sender")])
        .await
        .unwrap();
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    let stale = connect(&store, "tenant", "stale", "stale").await;
    let mut request = message("pin", "pi/recipient", b"opaque evidence");
    request.expected_recipient_device_id = stale.device_id().into();
    request.envelope_sender.credential = original.clone();
    request.signed_created_at_ms = 900;
    request.signed_expires_at_ms = 9_000;
    request.from_session = Some("pi/sender".into());
    request.reply_to = Some("pi/return".into());
    // Order 1: submission comes first, while ownership is still absent.
    assert_eq!(
        store.submit(&sender, request.clone()).await,
        Err(StoreError::NotFound)
    );
    assert_eq!(
        publish(&store, &recipient, vec![session("pi/recipient")])
            .await
            .unwrap()
            .applied,
        ["pi/recipient"]
    );
    // Order 2: ownership already exists, but the expected device is wrong.
    // A losing publisher cannot transfer the winner's durable ownership.
    assert_eq!(
        publish(&store, &stale, vec![session("pi/recipient")])
            .await
            .unwrap()
            .conflicts,
        ["pi/recipient"]
    );
    assert_eq!(
        store.submit(&sender, request.clone()).await,
        Err(StoreError::NotFound)
    );
    request.expected_recipient_device_id = recipient.device_id().into();
    let mut online = request.clone();
    online.id = "positive-online".into();
    assert_eq!(
        store.submit(&sender, online).await.unwrap().status,
        MessageStatus::Accepted
    );
    store.disconnect(&recipient).await.unwrap();
    let accepted = store.submit(&sender, request.clone()).await.unwrap();
    assert_eq!(accepted.status, MessageStatus::Queued);
    let mut different = request.clone();
    different.expected_recipient_device_id = stale.device_id().into();
    assert_eq!(
        store.submit(&sender, different).await,
        Err(StoreError::MessageConflict)
    );
    let mut different = request.clone();
    different.signed_expires_at_ms += 1;
    assert_eq!(
        store.submit(&sender, different).await,
        Err(StoreError::MessageConflict)
    );
    let mut different = request.clone();
    different.signed_created_at_ms -= 1;
    assert_eq!(
        store.submit(&sender, different).await,
        Err(StoreError::MessageConflict)
    );
    let renewed = store
        .connect(
            device("tenant", "sender", 20_000_000_000),
            ConnectionId("renewed".into()),
        )
        .await
        .unwrap();
    let retry = store.submit(&renewed, request.clone()).await.unwrap();
    assert!(retry.deduplicated);
    assert_eq!(retry.status, MessageStatus::Queued);
    assert!(retry.initial_receipt_token.is_none());
    let mut changed_payload = request.clone();
    changed_payload.payload.push(0);
    assert_eq!(
        store.submit(&renewed, changed_payload).await,
        Err(StoreError::MessageConflict)
    );
    let mut changed_credential = request.clone();
    changed_credential
        .envelope_sender
        .credential
        .signed_bytes
        .push(0);
    assert_eq!(
        store.submit(&renewed, changed_credential).await,
        Err(StoreError::MessageConflict)
    );
    drop(store);

    let store = SqliteStore::open(&path.0, clock_at(7_999), Policy::default())
        .await
        .unwrap();
    let recipient = connect(&store, "tenant", "recipient", "reopened").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let delivered = store.claim_outbound(&recipient, 2).await.unwrap();
    assert_eq!(delivered.len(), 2);
    let attempt = delivered
        .iter()
        .find_map(|outbound| match outbound {
            Outbound::Delivery(attempt) if attempt.message_id == request.id => Some(attempt),
            _ => None,
        })
        .expect("offline admission did not reopen to the pinned recipient");
    assert_eq!(attempt.message_id, request.id);
    assert_eq!(attempt.origin_device_id, "sender");
    assert_eq!(attempt.recipient_device_id, "recipient");
    assert_eq!(attempt.sender_credential, original);
    assert_eq!(attempt.store_created_at_ms, 1_000);
    assert_eq!(attempt.signed_created_at_ms, 900);
    assert_eq!(attempt.signed_expires_at_ms, 9_000);
    assert_eq!(attempt.dispatch_deadline_ms, 8_000);
    assert_eq!(attempt.to_session, request.to_session);
    assert_eq!(attempt.from_session, request.from_session);
    assert_eq!(attempt.reply_to, request.reply_to);
    assert_eq!(attempt.from_mode, request.from_mode);
    assert_eq!(attempt.payload, request.payload);
    drop(store);

    let store = SqliteStore::open(&path.0, clock_at(8_000), Policy::default())
        .await
        .unwrap();
    let recipient = connect(&store, "tenant", "recipient", "at-deadline").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    assert!(store
        .claim_outbound(&recipient, 1)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn sqlite_store_checks_every_signed_time_bound_and_sender_identity() {
    let path = TestPath::new("signed-bounds");
    let now = 1_000_000;
    let clock = clock_at(now);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let mut auth = device("tenant", "sender", 2_000_000_000);
    auth.credential.not_before_ms = now - 100;
    let sender = store
        .connect(auth, ConnectionId("sender".into()))
        .await
        .unwrap();
    let request = |sender: &ConnectionLease, created, expiry| NewMessage {
        envelope_sender: envelope_sender_fixture(sender),
        signed_created_at_ms: created,
        signed_expires_at_ms: expiry,
        ..message("signed-bounds", "pi/recipient", b"opaque")
    };
    let check = |req, expected| async {
        assert_eq!(store.submit(&sender, req).await, Err(expected));
    };
    check(request(&sender, now + 2, now + 1), StoreError::InvalidInput).await;
    check(
        request(&sender, now, now + QUEUE_TTL_MS + CLOCK_SKEW_MS + 1),
        StoreError::InvalidInput,
    )
    .await;
    check(
        request(&sender, now - 101 - CLOCK_SKEW_MS, now + 1),
        StoreError::InvalidInput,
    )
    .await;
    check(
        request(&sender, now - 100, now),
        StoreError::CredentialExpired,
    )
    .await;
    check(
        NewMessage {
            signed_sender_device_id: "other".into(),
            ..request(&sender, now, now + 1)
        },
        StoreError::InvalidInput,
    )
    .await;
    let sender = store
        .connect(
            device("tenant", "sender", now + 100),
            ConnectionId("short".into()),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .submit(
                &sender,
                request(&sender, now, now + 100 + CLOCK_SKEW_MS + 1)
            )
            .await,
        Err(StoreError::InvalidInput)
    );
    assert!(store
        .submit(&sender, request(&sender, now, now + 100 + CLOCK_SKEW_MS))
        .await
        .is_ok());
    let batch = store.claim_outbound(&recipient, 1).await.unwrap();
    let [Outbound::Delivery(attempt)] = batch.as_slice() else {
        panic!("expected one delivery")
    };
    assert_eq!(attempt.dispatch_deadline_ms, now + 100);
    assert_eq!(attempt.signed_expires_at_ms, now + 100 + CLOCK_SKEW_MS);
    clock.manual().unwrap().advance(100);
    let mut new = request(&sender, now, now + 101);
    new.id = "current-time".into();
    assert_eq!(
        store.submit(&sender, new).await,
        Err(StoreError::CredentialExpired)
    );
    assert_eq!(
        store
            .submit(&sender, request(&sender, now, now + 100 + CLOCK_SKEW_MS))
            .await,
        Err(StoreError::CredentialExpired)
    );
}

#[tokio::test]
async fn sqlite_store_rejects_unrepresentable_signed_window_arithmetic() {
    let path = TestPath::new("signed-overflow");
    let limit = i64::MAX as u64;
    let high_now = limit - QUEUE_TTL_MS - 2 * CLOCK_SKEW_MS;
    let clock = clock_at(high_now);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let recipient = store
        .connect(
            device("tenant", "recipient", limit),
            ConnectionId("recipient".into()),
        )
        .await
        .unwrap();
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    // Each checked operation gets past all the others, including the future
    // check. The TTL-overflow case needs creation to be within skew of now.
    clock.resume_at(limit - QUEUE_TTL_MS - CLOCK_SKEW_MS + 1);
    let request = |sender: &ConnectionLease, created, expiry| NewMessage {
        envelope_sender: envelope_sender_fixture(sender),
        signed_created_at_ms: created,
        signed_expires_at_ms: expiry,
        ..message("signed-overflow", "pi/recipient", b"opaque")
    };
    let sender = store
        .connect(
            device("tenant", "sender", limit - CLOCK_SKEW_MS),
            ConnectionId("large".into()),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .submit(
                &sender,
                request(&sender, limit - QUEUE_TTL_MS + 1, limit - CLOCK_SKEW_MS)
            )
            .await,
        Err(StoreError::InvalidInput),
        "created + TTL overflow"
    );
    assert_eq!(
        store
            .submit(
                &sender,
                request(&sender, limit - QUEUE_TTL_MS, limit - CLOCK_SKEW_MS)
            )
            .await,
        Err(StoreError::InvalidInput)
    );
    assert_eq!(
        store
            .submit(
                &sender,
                request(&sender, limit - QUEUE_TTL_MS - CLOCK_SKEW_MS, limit)
            )
            .await,
        Err(StoreError::InvalidInput)
    );
    let sender = store
        .connect(
            device("tenant", "sender", limit),
            ConnectionId("overflow".into()),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .submit(
                &sender,
                request(&sender, clock.now_ms() - 1, clock.now_ms() + 1)
            )
            .await,
        Err(StoreError::InvalidInput)
    );
}

#[tokio::test]
async fn sqlite_store_rejects_creation_at_envelope_credential_exclusive_upper_bound() {
    let path = TestPath::new("signed-credential-upper");
    let now = 1_000_000;
    let store = SqliteStore::open(&path.0, clock_at(now), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let mut request = message("upper", "pi/recipient", b"opaque");
    request.envelope_sender.credential.not_after_ms = now;
    request.signed_created_at_ms = now + CLOCK_SKEW_MS;
    request.signed_expires_at_ms = now + CLOCK_SKEW_MS;
    // Without the creation check, this reaches the distinct (no queue lifetime)
    // CredentialExpired branch. The admitted lease itself is still valid.
    assert_eq!(
        store.submit(&sender, request).await,
        Err(StoreError::InvalidInput)
    );
}

/// Every pair of the message status machine: the statuses `permits` lets
/// each status change to. It also permits a status to repeat, and refuses
/// every other pair.
#[test]
fn message_status_permits_only_the_listed_transitions() {
    use MessageStatus::*;
    const STATUSES: [MessageStatus; 10] = [
        Queued, Accepted, Held, Unknown, Delivered, Read, Refused, Denied, Dropped, Expired,
    ];
    const CHANGES: [(MessageStatus, &[MessageStatus]); 10] = [
        // Never dispatched, so there is nothing a recipient delivered or read.
        (Queued, &[Refused, Denied, Dropped]),
        (
            Accepted,
            &[Held, Unknown, Delivered, Read, Refused, Denied, Dropped],
        ),
        (Held, &[Delivered, Read, Refused, Denied, Dropped]),
        (Unknown, &[Delivered, Read, Refused, Denied, Dropped]),
        (Delivered, &[Read]),
        (Read, &[]),
        (Refused, &[]),
        (Denied, &[]),
        (Dropped, &[]),
        // A late delivered or read proof leaves it, by a rule of its own.
        (Expired, &[]),
    ];
    assert_eq!(CHANGES.map(|(from, _)| from), STATUSES);
    for status in STATUSES {
        // Exhaustive on purpose: a new status needs a row of its own above.
        match status {
            Queued | Accepted | Held | Unknown | Delivered | Read | Refused | Denied | Dropped
            | Expired => {}
        }
    }
    let mut wrong = Vec::new();
    for (from, changes) in CHANGES {
        for to in STATUSES {
            if from.permits(to) != (from == to || changes.contains(&to)) {
                let answer = if from.permits(to) {
                    "permitted"
                } else {
                    "refused"
                };
                wrong.push(format!("{from:?} -> {to:?} is {answer}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// What a verified receipt does to a message in each status. A `true` is a
/// receipt the Store records, or has already; a `false` is one it refuses
/// with `InvalidTransition`, which leaves the message as it was.
#[tokio::test]
async fn sqlite_store_answers_each_receipt_by_the_status_of_its_message() {
    use MessageStatus::*;
    const RECEIPTS: [MessageStatus; 3] = [Delivered, Read, Refused];
    const RECORDED: [(MessageStatus, [bool; 3]); 10] = [
        (Queued, [false, false, true]),
        (Accepted, [true, true, true]),
        (Held, [true, true, true]),
        (Unknown, [true, true, true]),
        (Delivered, [true, true, false]),
        (Read, [false, true, false]),
        (Refused, [false, false, true]),
        (Denied, [false, false, false]),
        (Dropped, [false, false, false]),
        // Until its receipt deadline.
        (Expired, [true, true, false]),
    ];
    let path = TestPath::new("receipt-answers");
    let clock = clock_at(1_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let relay = RelayStore::new(store.clone(), std::sync::Arc::new(Faults::default()));
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    let cases: Vec<(MessageStatus, MessageStatus, bool)> = RECORDED
        .iter()
        .flat_map(|(from, recorded)| {
            RECEIPTS
                .iter()
                .zip(recorded)
                .map(move |(receipt, recorded)| (*from, *receipt, *recorded))
        })
        .collect();
    let name = |from: MessageStatus, receipt: MessageStatus| {
        format!("{}-then-{}", from.as_str(), receipt.as_str())
    };
    // A session for each case: a message with nothing ahead of it is accepted.
    let sessions = cases
        .iter()
        .map(|(from, receipt, _)| session(&format!("pi/{}", name(*from, *receipt))))
        .collect();
    publish(&store, &recipient, sessions).await.unwrap();
    let rows = rusqlite::Connection::open(&path.0).unwrap();
    let mut wrong = Vec::new();
    for (from, receipt, recorded) in cases {
        let id = name(from, receipt);
        let target = format!("pi/{id}");
        let proof = |status| {
            let mut proof = receipt_fixture(&recipient, id.as_str(), status, b"opaque");
            proof.proof.to_session.clone_from(&target);
            proof
        };
        if from == Queued {
            let ahead = message(&format!("{id}-ahead"), &target, b"opaque");
            store.submit(&sender, ahead).await.unwrap();
        }
        let mut request = message(&id, &target, b"opaque");
        if from == Expired {
            request.signed_expires_at_ms = clock.now_ms() + 1;
        }
        let submitted = store.submit(&sender, request).await.unwrap().status;
        assert_eq!(submitted, if from == Queued { Queued } else { Accepted });
        match from {
            Queued => {}
            Accepted | Delivered | Read | Refused => {
                let dispatched = relay
                    .delivery_candidates(&recipient, None, &[])
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|candidate| candidate.message_id == id)
                    .unwrap();
                let claimed = relay.claim_delivery(&recipient, dispatched).await;
                assert!(matches!(claimed, Ok(Some(Outbound::Delivery(_)))), "{id}");
                if from == Read {
                    store
                        .acknowledge(&recipient, proof(Delivered))
                        .await
                        .unwrap();
                }
                if from != Accepted {
                    store.acknowledge(&recipient, proof(from)).await.unwrap();
                }
            }
            Expired => {
                clock.manual().unwrap().advance(1);
                assert_eq!(store.maintain().await.unwrap().expired, 1, "{id}");
            }
            // The schema has these statuses and nothing writes them yet.
            Held | Unknown | Denied | Dropped => {
                let changed = rows
                    .execute(
                        "UPDATE messages SET status = ?1 WHERE message_id = ?2",
                        [from.as_str(), id.as_str()],
                    )
                    .unwrap();
                assert_eq!(changed, 1, "{id}");
            }
        }
        let stored = || -> (String, i64) {
            rows.query_row(
                "SELECT status, (SELECT COUNT(*) FROM message_events events
                   WHERE events.message_id = messages.message_id
                     AND events.recipient_proof IS NOT NULL)
                 FROM messages WHERE message_id = ?1",
                [id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        };
        let (before, proofs) = stored();
        assert_eq!(before, from.as_str(), "{id}");
        let expected = if recorded {
            let added = i64::from(from != receipt);
            (Ok(()), receipt.as_str().to_owned(), proofs + added)
        } else {
            (Err(StoreError::InvalidTransition), before, proofs)
        };
        let answer = store.acknowledge(&recipient, proof(receipt)).await;
        let (after, proofs) = stored();
        let observed = (answer, after, proofs);
        if observed != expected {
            wrong.push(format!("{id}: {observed:?}, expected {expected:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn sqlite_store_rejected_late_proof_closes_window_across_rollback_and_reopen() {
    let path = TestPath::new("proof-watermark");
    let clock = clock_at(1_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let expiry = 2_000;
    let deadline = expiry + CLOCK_SKEW_MS;
    for (id, signed_expires_at_ms) in [
        ("direct-read", expiry),
        ("too-late", expiry),
        ("not-dispatchable", deadline + 1),
    ] {
        let outcome = store
            .submit(
                &sender,
                NewMessage {
                    signed_expires_at_ms,
                    ..message(id, "pi/recipient", b"opaque")
                },
            )
            .await
            .unwrap();
        confirm_submit(&store, &sender, &outcome).await;
    }
    clock.resume_at(expiry);
    assert_eq!(store.maintain().await.unwrap().expired, 2);

    clock.resume_at(deadline);
    for invalid in [
        MessageStatus::Refused,
        MessageStatus::Denied,
        MessageStatus::Dropped,
    ] {
        assert_eq!(
            store
                .acknowledge(
                    &recipient,
                    receipt_fixture(&recipient, "direct-read", invalid, b"opaque")
                )
                .await,
            Err(StoreError::InvalidTransition)
        );
    }
    // A real recipient read is sufficient; no prior Delivered is needed.
    store
        .acknowledge(
            &recipient,
            receipt_fixture(&recipient, "direct-read", MessageStatus::Read, b"opaque"),
        )
        .await
        .unwrap();
    let attempts = store.claim_outbound(&sender, 2).await.unwrap();
    assert!(attempts.iter().any(|outbound| matches!(outbound, Outbound::Receipt(ReceiptAttempt { message_id, status: MessageStatus::Read, proof: Some(_), .. }) if message_id == "direct-read")));
    clock.resume_at(deadline + 1);
    assert_eq!(
        store
            .acknowledge(
                &recipient,
                receipt_fixture(&recipient, "too-late", MessageStatus::Read, b"opaque")
            )
            .await,
        Err(StoreError::InvalidTransition)
    );
    drop(store);

    clock.resume_at(deadline - 1);
    let store = SqliteStore::open(&path.0, clock, Policy::default())
        .await
        .unwrap();
    let recipient = connect(&store, "tenant", "recipient", "reopened").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    assert_eq!(
        store
            .acknowledge(
                &recipient,
                receipt_fixture(&recipient, "too-late", MessageStatus::Read, b"opaque")
            )
            .await,
        Err(StoreError::InvalidTransition)
    );
    assert!(
        store
            .claim_outbound(&recipient, 1)
            .await
            .unwrap()
            .is_empty(),
        "rollback revived dispatch eligibility"
    );
}

#[tokio::test]
async fn sqlite_store_late_proof_supersedes_unclaimed_expiry_through_skew_equality() {
    let path = TestPath::new("late-proof");
    let clock = clock_at(1_000);
    let policy = Policy {
        queue_ttl: Duration::from_millis(500),
        ..Policy::default()
    };
    let store = SqliteStore::open(&path.0, clock.clone(), policy.clone())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    let bystander = connect(&store, "tenant", "bystander", "bystander").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    for (id, expiry) in [
        ("02-late", 2_000),
        ("00-past", 1_999),
        ("01-in-flight", 2_000),
    ] {
        let request = NewMessage {
            signed_expires_at_ms: expiry,
            ..message(id, "pi/recipient", b"opaque")
        };
        let outcome = store.submit(&sender, request).await.unwrap();
        confirm_submit(&store, &sender, &outcome).await;
    }
    let deliveries = store.claim_outbound(&recipient, 3).await.unwrap();
    // Claiming the queued rows recorded acceptances. Those are not pushed.
    assert!(store.claim_outbound(&sender, 3).await.unwrap().is_empty());
    assert_eq!(deliveries.len(), 3);
    for attempt in &deliveries {
        let Outbound::Delivery(attempt) = attempt else {
            panic!("expected delivery")
        };
        assert_eq!(attempt.dispatch_deadline_ms, 1_500);
        assert!(attempt.signed_expires_at_ms > attempt.dispatch_deadline_ms);
    }
    clock.manual().unwrap().advance(1_000);
    assert_eq!(store.maintain().await.unwrap().expired, 3);
    let Outbound::Receipt(expired) = store
        .claim_outbound(&sender, 1)
        .await
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!("expected receipt")
    };
    assert_eq!(expired.message_id, "00-past");
    assert_eq!(expired.status, MessageStatus::Expired);
    store
        .confirm_outbound(&sender, expired.token)
        .await
        .unwrap();
    let Outbound::Receipt(in_flight) = store
        .claim_outbound(&sender, 1)
        .await
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!("expected expiry")
    };
    assert_eq!(in_flight.message_id, "01-in-flight");
    clock.manual().unwrap().advance(CLOCK_SKEW_MS);

    let late = receipt_fixture(&recipient, "02-late", MessageStatus::Delivered, b"opaque");
    assert_eq!(
        store
            .acknowledge(&bystander, reverify_fixture(&late, &recipient))
            .await,
        Err(StoreError::NotFound)
    );
    let mut bad = reverify_fixture(&late, &recipient);
    bad.proof.envelope_commitment[0] ^= 1;
    assert_eq!(
        store.acknowledge(&recipient, bad).await,
        Err(StoreError::InvalidInput)
    );
    let mut bad = reverify_fixture(&late, &recipient);
    bad.proof.to_session = "pi/wrong".into();
    assert_eq!(
        store.acknowledge(&recipient, bad).await,
        Err(StoreError::InvalidInput)
    );
    let mut bad = reverify_fixture(&late, &recipient);
    bad.proof.origin_device_id = "bystander".into();
    assert_eq!(
        store.acknowledge(&recipient, bad).await,
        Err(StoreError::NotFound)
    );
    let mut bad = reverify_fixture(&late, &recipient);
    bad.proof.recipient_device_id = "bystander".into();
    assert_eq!(
        store.acknowledge(&recipient, bad).await,
        Err(StoreError::InvalidInput)
    );
    assert_eq!(
        store
            .acknowledge(
                &recipient,
                receipt_fixture(&recipient, "00-past", MessageStatus::Delivered, b"opaque")
            )
            .await,
        Err(StoreError::InvalidTransition)
    );
    store
        .acknowledge(&recipient, reverify_fixture(&late, &recipient))
        .await
        .unwrap();
    let read = receipt_fixture(&recipient, "01-in-flight", MessageStatus::Read, b"opaque");
    store
        .acknowledge(&recipient, reverify_fixture(&read, &recipient))
        .await
        .unwrap();

    // An expiry already handed to the writer keeps its exact event token.
    store
        .confirm_outbound(&sender, in_flight.token)
        .await
        .unwrap();
    let attempts = store.claim_outbound(&sender, 2).await.unwrap();
    let [Outbound::Receipt(delivered), Outbound::Receipt(read_attempt)] = attempts.as_slice()
    else {
        panic!("expected proven delivery and read")
    };
    assert_eq!(delivered.proof.as_ref(), Some(&stored_proof_fixture(&late)));
    assert_eq!(
        read_attempt.proof.as_ref(),
        Some(&stored_proof_fixture(&read))
    );
    drop(store);

    let store = SqliteStore::open(&path.0, clock, policy).await.unwrap();
    let sender = connect(&store, "tenant", "sender", "sender-reopened").await;
    let replay = store.claim_outbound(&sender, 2).await.unwrap();
    let [Outbound::Receipt(delivered), Outbound::Receipt(read_attempt)] = replay.as_slice() else {
        panic!("expected proof backfill")
    };
    assert_eq!(delivered.proof.as_ref(), Some(&stored_proof_fixture(&late)));
    assert_eq!(
        read_attempt.proof.as_ref(),
        Some(&stored_proof_fixture(&read))
    );
    store
        .confirm_outbound(&sender, delivered.token.clone())
        .await
        .unwrap();
    store
        .confirm_outbound(&sender, read_attempt.token.clone())
        .await
        .unwrap();
    assert!(store.claim_outbound(&sender, 2).await.unwrap().is_empty());
}

#[tokio::test]
async fn sqlite_store_two_origins_can_send_same_id_to_same_target() {
    let path = TestPath::new("origin-key");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let first = connect(&store, "tenant", "sender", "sender").await;
    let second = connect(&store, "tenant", "z-second", "second").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let a = store
        .submit(&first, message("same", "pi/recipient", b"first"))
        .await
        .unwrap();
    let b = store
        .submit(
            &second,
            NewMessage {
                signed_sender_device_id: second.device_id().into(),
                envelope_sender: envelope_sender_fixture(&second),
                ..message("same", "pi/recipient", b"second")
            },
        )
        .await
        .unwrap();
    assert!(!a.deduplicated && !b.deduplicated);
    confirm_submit(&store, &first, &a).await;
    confirm_submit(&store, &second, &b).await;
    let batch = store.claim_outbound(&recipient, 2).await.unwrap();
    let [Outbound::Delivery(a), Outbound::Delivery(b)] = batch.as_slice() else {
        panic!("expected two deliveries")
    };
    assert_eq!(a.payload, b"first");
    assert_eq!(b.payload, b"second");
    let proof_a = receipt_for_attempt(&recipient, a, MessageStatus::Delivered);
    let proof_b = receipt_for_attempt(&recipient, b, MessageStatus::Delivered);
    let mut swapped = reverify_fixture(&proof_a, &recipient);
    swapped.proof.origin_device_id = proof_b.proof.origin_device_id.clone();
    assert_eq!(
        store.acknowledge(&recipient, swapped).await,
        Err(StoreError::InvalidInput)
    );
    let renewed = store
        .connect(
            device("tenant", "recipient", 20_000_000_000),
            ConnectionId("renewed".into()),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .acknowledge(&renewed, reverify_fixture(&proof_a, &recipient))
            .await,
        Err(StoreError::StaleConnection)
    );
    store
        .acknowledge(&renewed, reverify_fixture(&proof_a, &renewed))
        .await
        .unwrap();
    store
        .acknowledge(&renewed, reverify_fixture(&proof_b, &renewed))
        .await
        .unwrap();

    let for_a = store.claim_outbound(&first, 1).await.unwrap();
    let for_b = store.claim_outbound(&second, 1).await.unwrap();
    assert!(
        matches!(for_a.as_slice(), [Outbound::Receipt(a)] if a.proof.as_ref() == Some(&stored_proof_fixture(&proof_a)))
    );
    // B was queued by A's older row. The acceptance that followed is not
    // pushed: B's first push is its own proof, and confirming that steps
    // over the acceptance.
    let [Outbound::Receipt(delivered)] = for_b.as_slice() else {
        panic!("expected origin B's proof")
    };
    assert_eq!(
        delivered.proof.as_ref(),
        Some(&stored_proof_fixture(&proof_b))
    );
    store
        .confirm_outbound(&second, delivered.token.clone())
        .await
        .unwrap();
    assert!(store.claim_outbound(&second, 1).await.unwrap().is_empty());
}

fn legacy_schema_fixture(path: &TestPath, version: i64, populated: bool) {
    let db = rusqlite::Connection::open(&path.0).unwrap();
    db.execute_batch("CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY, applied_at_ms INTEGER NOT NULL);
        INSERT INTO schema_migrations VALUES (1, 0);").unwrap();
    db.execute_batch(include_str!("migrations/001_initial.sql"))
        .unwrap();
    if version == 2 {
        db.execute_batch(include_str!(
            "migrations/002_global_maintenance_indexes.sql"
        ))
        .unwrap();
        db.execute("INSERT INTO schema_migrations VALUES (2, 0)", [])
            .unwrap();
    }
    if populated {
        db.execute_batch("INSERT INTO tenants VALUES ('t', 0);
            INSERT INTO devices(tenant_id, device_id, credential_not_after_ms, last_seen_at_ms) VALUES ('t', 'd', 5000, 0);
            INSERT INTO sessions VALUES ('t', 's', 'd', NULL, 'pi', '{}', 1, 0);").unwrap();
        db.execute_batch("INSERT INTO messages(tenant_id, message_id, origin_device_id, to_session_id, to_device_id,
                from_mode, payload, status, sender_not_after_ms, created_at_ms, updated_at_ms, expires_at_ms)
            VALUES ('t', 'm', 'd', 's', 'd', 'session', X'41', 'queued', 5000, 0, 0, 5000);").unwrap();
    }
}

#[tokio::test]
async fn sqlite_store_refuses_populated_schema_v1_without_touching_its_rows() {
    populated_legacy_schema_is_refused(1).await;
}

#[tokio::test]
async fn sqlite_store_refuses_populated_legacy_schema_without_touching_its_rows() {
    populated_legacy_schema_is_refused(2).await;
}

async fn populated_legacy_schema_is_refused(version: i64) {
    let path = TestPath::new("old-populated");
    legacy_schema_fixture(&path, version, true);
    assert!(matches!(
        SqliteStore::open(&path.0, clock_at(1_000), Policy::default()).await,
        Err(StoreError::Migration)
    ));
    let db = rusqlite::Connection::open(&path.0).unwrap();
    assert_eq!(
        db.query_row("SELECT MAX(version) FROM schema_migrations", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        version
    );
    assert_eq!(
        db.query_row("SELECT online FROM sessions", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        db.query_row("SELECT payload FROM messages", [], |r| r
            .get::<_, Vec<u8>>(0))
            .unwrap(),
        b"A"
    );
}

#[tokio::test]
async fn sqlite_store_upgrades_empty_legacy_schema() {
    let path = TestPath::new("old-empty");
    legacy_schema_fixture(&path, 2, false);
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let lease = connect(&store, "tenant", "recipient", "recipient").await;
    assert!(store
        .list_sessions(&lease)
        .await
        .unwrap()
        .sessions
        .is_empty());
    drop(store);
    let db = rusqlite::Connection::open(&path.0).unwrap();
    assert_eq!(
        db.query_row("SELECT MAX(version) FROM schema_migrations", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        8
    );
}

#[tokio::test]
async fn sqlite_store_tenants_can_reuse_session_and_message_ids() {
    let path = TestPath::new("tenant-reuse");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let a_sender = connect(&store, "tenant-a", "sender", "a-sender").await;
    let a_recipient = connect(&store, "tenant-a", "recipient", "a-recipient").await;
    let b_sender = connect(&store, "tenant-b", "sender", "b-sender").await;
    let b_recipient = connect(&store, "tenant-b", "recipient", "b-recipient").await;
    publish(&store, &a_recipient, vec![session("pi/shared")])
        .await
        .unwrap();
    publish(&store, &b_recipient, vec![session("pi/shared")])
        .await
        .unwrap();
    store
        .submit(
            &a_sender,
            NewMessage {
                envelope_sender: envelope_sender_fixture(&a_sender),
                ..message("shared-id", "pi/shared", b"tenant-a")
            },
        )
        .await
        .unwrap();
    store
        .submit(
            &b_sender,
            NewMessage {
                envelope_sender: envelope_sender_fixture(&b_sender),
                ..message("shared-id", "pi/shared", b"tenant-b")
            },
        )
        .await
        .unwrap();
    let a = store.claim_outbound(&a_recipient, 1).await.unwrap();
    let b = store.claim_outbound(&b_recipient, 1).await.unwrap();
    assert!(
        matches!(a.as_slice(), [Outbound::Delivery(DeliveryAttempt { payload, .. })] if payload == b"tenant-a")
    );
    assert!(
        matches!(b.as_slice(), [Outbound::Delivery(DeliveryAttempt { payload, .. })] if payload == b"tenant-b")
    );
}

#[tokio::test]
async fn sqlite_store_reports_endpoint_maintenance_batches() {
    let path = TestPath::new("endpoint-maintenance-counts");
    let store = SqliteStore::open(&path.0, clock_at(2_000), Policy::default())
        .await
        .unwrap();
    let mut connection = rusqlite::Connection::open(&path.0).unwrap();
    let tx = connection.transaction().unwrap();
    for position in 1..=70_i64 {
        tx.execute(
            "INSERT INTO endpoint_inbox(position, tenant_id, owner_device_id, endpoint_id,
                endpoint_generation, origin_device_id, message_id, commitment, submission, expires_at_ms)
             VALUES (?1, 'tenant', 'owner', 'endpoint', 'generation', 'origin', ?2, ?3, '{}', 1_500)",
            rusqlite::params![position, format!("message-{position}"), &[7_u8; 32]],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    drop(connection);

    let first = store.maintain().await.unwrap();
    assert_eq!((first.expired, first.collected), (64, 0));
    let second = store.maintain().await.unwrap();
    assert_eq!((second.expired, second.collected), (6, 0));
    let third = store.maintain().await.unwrap();
    assert_eq!((third.expired, third.collected), (0, 0));
}

#[tokio::test]
async fn sqlite_store_transitions_expiry_in_exact_bounded_batches() {
    let path = TestPath::new("bounded-expiry-transitions");
    let clock = clock_at(1_000);
    let policy = Policy {
        queue_ttl: std::time::Duration::from_millis(500),
        ..Policy::default()
    };
    let store = SqliteStore::open(&path.0, clock.clone(), policy)
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    let sessions = (0..130)
        .map(|index| session(&format!("pi/recipient-{index:03}")))
        .collect();
    publish(&store, &recipient, sessions).await.unwrap();
    for index in 0..130 {
        let outcome = store
            .submit(
                &sender,
                message(
                    &format!("message-{index:03}"),
                    &format!("pi/recipient-{index:03}"),
                    b"opaque",
                ),
            )
            .await
            .unwrap();
        confirm_submit(&store, &sender, &outcome).await;
    }
    clock.manual().unwrap().advance(500);

    for (expected_batch, expected_total) in [(64, 64), (64, 128), (2, 130), (0, 130)] {
        assert_eq!(store.maintain().await.unwrap().expired, expected_batch);
        let connection = rusqlite::Connection::open(&path.0).unwrap();
        let expired_messages: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE status = 'expired'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let expired_events: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM message_events WHERE status = 'expired'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(expired_messages, expected_total);
        assert_eq!(expired_events, expected_total);
    }
}

#[tokio::test]
async fn sqlite_store_unswept_due_rows_do_not_affect_reads_or_dedup() {
    let path = TestPath::new("unswept-expiry");
    let clock = clock_at(1_000);
    let policy = Policy {
        queue_ttl: std::time::Duration::from_millis(500),
        per_session_cap: 1,
        ..Policy::default()
    };
    let store = SqliteStore::open(&path.0, clock.clone(), policy)
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    let mut sessions: Vec<_> = (0..330)
        .map(|index| session(&format!("pi/filler-{index:03}")))
        .collect();
    sessions.push(session("pi/target"));
    publish(&store, &recipient, sessions).await.unwrap();
    for index in 0..330 {
        let outcome = store
            .submit(
                &sender,
                message(
                    &format!("a-{index:03}"),
                    &format!("pi/filler-{index:03}"),
                    b"opaque",
                ),
            )
            .await
            .unwrap();
        confirm_submit(&store, &sender, &outcome).await;
    }
    let old = store
        .submit(&sender, message("zz-old", "pi/target", b"old"))
        .await
        .unwrap();
    confirm_submit(&store, &sender, &old).await;
    clock.manual().unwrap().advance(500);
    assert_eq!(store.maintain().await.unwrap().expired, 64);

    let replacement = store
        .submit(&sender, message("replacement", "pi/target", b"replacement"))
        .await
        .unwrap();
    assert_eq!(replacement.status, MessageStatus::Accepted);
    confirm_submit(&store, &sender, &replacement).await;
    let claimed = store.claim_outbound(&recipient, 10).await.unwrap();
    assert!(matches!(
        claimed.as_slice(),
        [Outbound::Delivery(DeliveryAttempt { message_id, .. })] if message_id == "replacement"
    ));

    let connection = rusqlite::Connection::open(&path.0).unwrap();
    let old_status: String = connection
        .query_row(
            "SELECT status FROM messages WHERE tenant_id = 'tenant' AND message_id = 'zz-old'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        old_status, "accepted",
        "targeted due row was swept too early"
    );
    drop(connection);

    let due = store
        .submit(&sender, message("zz-old", "pi/target", b"old"))
        .await
        .unwrap();
    assert!(due.deduplicated);
    assert_eq!(due.status, MessageStatus::Expired);
    let connection = rusqlite::Connection::open(&path.0).unwrap();
    let expired_events: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM message_events WHERE tenant_id = 'tenant' AND message_id = 'zz-old' AND status = 'expired'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(expired_events, 1);
}

#[tokio::test]
async fn sqlite_store_requires_retention_to_cover_queue_and_double_skew() {
    let path = TestPath::new("short-retention");
    let ttl = 500;
    let minimum = ttl + 2 * CLOCK_SKEW_MS;
    let make_policy = |retention| Policy {
        queue_ttl: Duration::from_millis(ttl),
        terminal_retention: Duration::from_millis(retention),
        ..Policy::default()
    };
    assert!(matches!(
        SqliteStore::open(&path.0, clock_at(1_000), make_policy(minimum - 1)).await,
        Err(StoreError::InvalidInput)
    ));
    assert!(!path.0.exists());
    assert!(
        SqliteStore::open(&path.0, clock_at(1_000), make_policy(minimum))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn sqlite_store_rechecks_original_envelope_sender_bindings_and_validity() {
    let path = TestPath::new("envelope-signer");
    let clock = clock_at(1_000_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let now = clock.now_ms();
    let mut req = NewMessage {
        signed_created_at_ms: now,
        signed_expires_at_ms: now + 100,
        ..message("credential-bound", "pi/recipient", b"opaque")
    };
    let mut wrong = req.clone();
    wrong.envelope_sender.tenant_id = "other-root".into();
    assert_eq!(
        store.submit(&sender, wrong).await,
        Err(StoreError::InvalidInput)
    );
    let mut wrong = req.clone();
    wrong.envelope_sender.device_id = "other-signer".into();
    assert_eq!(
        store.submit(&sender, wrong).await,
        Err(StoreError::InvalidInput)
    );

    req.envelope_sender.credential.not_before_ms = now + CLOCK_SKEW_MS + 1;
    req.signed_created_at_ms = now + 1;
    assert_eq!(
        store.submit(&sender, req.clone()).await,
        Err(StoreError::CredentialExpired)
    );
    req.signed_created_at_ms = now;
    req.envelope_sender.credential.not_before_ms = now + CLOCK_SKEW_MS;
    req.envelope_sender.credential.not_after_ms = now + CLOCK_SKEW_MS + 100;
    store.submit(&sender, req.clone()).await.unwrap();
    let deadline = req.envelope_sender.credential.not_after_ms + CLOCK_SKEW_MS;
    clock.resume_at(deadline - 1);
    assert!(
        store
            .submit(&sender, req.clone())
            .await
            .unwrap()
            .deduplicated
    );
    clock.resume_at(deadline);
    assert_eq!(
        store.submit(&sender, req).await,
        Err(StoreError::CredentialExpired)
    );
}

#[tokio::test]
async fn sqlite_store_rejects_creation_past_trusted_clock_skew() {
    let path = TestPath::new("future-creation");
    let now = 1_000;
    let store = SqliteStore::open(&path.0, clock_at(now), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let mut request = message("future", "pi/recipient", b"opaque");
    request.signed_created_at_ms = now + CLOCK_SKEW_MS + 1;
    assert_eq!(
        store.submit(&sender, request.clone()).await,
        Err(StoreError::InvalidInput)
    );
    request.signed_created_at_ms -= 1;
    assert!(!store.submit(&sender, request).await.unwrap().deduplicated);
}

#[tokio::test]
async fn sqlite_store_rejects_trusted_now_skew_overflow() {
    let path = TestPath::new("future-creation-overflow");
    let clock = clock_at(1_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let sender = store
        .connect(
            device("tenant", "sender", i64::MAX as u64),
            ConnectionId("sender".into()),
        )
        .await
        .unwrap();
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let mut request = message("duplicate-at-overflow", "pi/recipient", b"opaque");
    request.envelope_sender.credential =
        device("tenant", "sender", i64::MAX as u64 - CLOCK_SKEW_MS).credential;
    store.submit(&sender, request.clone()).await.unwrap();
    clock.resume_at(i64::MAX as u64 - 1);
    assert_eq!(
        store.submit(&sender, request).await,
        Err(StoreError::InvalidInput)
    );
}

#[tokio::test]
async fn sqlite_store_bounds_gc_batches_and_retains_cutoff_equality() {
    let path = TestPath::new("bounded-gc");
    let clock = clock_at(1_000);
    let policy = Policy {
        queue_ttl: Duration::from_millis(500),
        terminal_retention: Duration::from_millis(500 + 2 * CLOCK_SKEW_MS),
        ..Policy::default()
    };
    let retention = policy.terminal_retention.as_millis() as u64;
    let store = SqliteStore::open(&path.0, clock.clone(), policy)
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    let sessions = (0..70)
        .map(|index| session(&format!("pi/recipient-{index:02}")))
        .collect();
    publish(&store, &recipient, sessions).await.unwrap();
    for index in 0..70 {
        let outcome = store
            .submit(
                &sender,
                message(
                    &format!("message-{index:02}"),
                    &format!("pi/recipient-{index:02}"),
                    b"opaque",
                ),
            )
            .await
            .unwrap();
        confirm_submit(&store, &sender, &outcome).await;
    }
    let deliveries = store.claim_outbound(&recipient, 100).await.unwrap();
    assert_eq!(deliveries.len(), 70);
    for delivery in deliveries {
        let Outbound::Delivery(delivery) = delivery else {
            panic!("expected delivery")
        };
        store
            .acknowledge(
                &recipient,
                receipt_for_attempt(&recipient, &delivery, MessageStatus::Delivered),
            )
            .await
            .unwrap();
    }
    clock.manual().unwrap().advance(retention);
    assert_eq!(store.maintain().await.unwrap().collected, 0);
    clock.manual().unwrap().advance(1);
    assert_eq!(
        store.maintain().await.unwrap().collected,
        0,
        "retention alone cannot collect a signed tombstone"
    );
    assert_eq!(
        store
            .submit(
                &sender,
                message("message-00", "pi/recipient-00", b"changed")
            )
            .await,
        Err(StoreError::MessageConflict)
    );
    clock.resume_at(1_000 + QUEUE_TTL_MS + 2 * CLOCK_SKEW_MS);
    assert_eq!(
        store.maintain().await.unwrap().collected,
        0,
        "receipt deadline is inclusive"
    );
    clock.manual().unwrap().advance(1);
    assert_eq!(store.maintain().await.unwrap().collected, 64);
    assert_eq!(store.maintain().await.unwrap().collected, 6);
    let reused = NewMessage {
        signed_created_at_ms: clock.now_ms(),
        signed_expires_at_ms: clock.now_ms() + 100,
        ..message("message-00", "pi/recipient-00", b"changed")
    };
    assert!(!store.submit(&sender, reused).await.unwrap().deduplicated);
}

#[tokio::test]
async fn sqlite_store_accepts_signed_refusal_for_a_live_delivery() {
    let path = TestPath::new("signed-refusal");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();

    let submitted = store
        .submit(&sender, message("refused-live", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    confirm_submit(&store, &sender, &submitted).await;
    assert!(matches!(
        store
            .claim_outbound(&recipient, 1)
            .await
            .unwrap()
            .as_slice(),
        [Outbound::Delivery(_)]
    ));
    store
        .acknowledge(
            &recipient,
            receipt_fixture(
                &recipient,
                "refused-live",
                MessageStatus::Refused,
                b"opaque",
            ),
        )
        .await
        .unwrap();

    assert!(matches!(
        store.claim_outbound(&sender, 1).await.unwrap().as_slice(),
        [Outbound::Receipt(ReceiptAttempt {
            status: MessageStatus::Refused,
            proof: Some(_),
            ..
        })]
    ));
}

#[tokio::test]
async fn sqlite_store_terminal_ack_and_expiry_are_first_commit_wins() {
    let path = TestPath::new("terminal-expiry-race");
    let clock = clock_at(1_000);
    let policy = Policy {
        queue_ttl: Duration::from_millis(500),
        terminal_retention: Duration::from_millis(500 + 2 * CLOCK_SKEW_MS),
        ..Policy::default()
    };
    let store = SqliteStore::open(&path.0, clock.clone(), policy)
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    publish(&store, &recipient, vec![session("pi/recipient")])
        .await
        .unwrap();

    let expires = store
        .submit(
            &sender,
            NewMessage {
                signed_expires_at_ms: 1_500,
                ..message("expiry-wins", "pi/recipient", b"opaque")
            },
        )
        .await
        .unwrap();
    confirm_submit(&store, &sender, &expires).await;
    assert!(matches!(
        store
            .claim_outbound(&recipient, 1)
            .await
            .unwrap()
            .as_slice(),
        [Outbound::Delivery(_)]
    ));
    clock.manual().unwrap().advance(500 + CLOCK_SKEW_MS + 1);
    assert_eq!(
        store
            .acknowledge(
                &recipient,
                receipt_fixture(
                    &recipient,
                    "expiry-wins",
                    MessageStatus::Delivered,
                    b"opaque"
                ),
            )
            .await,
        Err(StoreError::InvalidTransition)
    );
    // The refused proof changed nothing. The sweep records that expiry won.
    assert_eq!(store.maintain().await.unwrap().expired, 1);
    assert!(matches!(
        store.claim_outbound(&sender, 1).await.unwrap().as_slice(),
        [Outbound::Receipt(ReceiptAttempt {
            status: MessageStatus::Expired,
            ..
        })]
    ));

    let delivered = store
        .submit(&sender, message("ack-wins", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    confirm_submit(&store, &sender, &delivered).await;
    let attempt = store.claim_outbound(&recipient, 1).await.unwrap();
    let Outbound::Delivery(attempt) = attempt.into_iter().next().unwrap() else {
        panic!("expected delivery")
    };
    store
        .acknowledge(
            &recipient,
            receipt_fixture(
                &recipient,
                attempt.message_id,
                MessageStatus::Delivered,
                b"opaque",
            ),
        )
        .await
        .unwrap();
    clock.manual().unwrap().advance(500 + 2 * CLOCK_SKEW_MS);
    let maintenance = store.maintain().await.unwrap();
    assert_eq!(maintenance.expired, 0);
    assert_eq!(maintenance.collected, 0);
    clock.manual().unwrap().advance(1);
    assert_eq!(store.maintain().await.unwrap().collected, 1);
    assert_eq!(
        store
            .submit(&sender, message("ack-wins", "pi/recipient", b"replacement"))
            .await,
        Err(StoreError::MessageConflict)
    );
}

#[tokio::test]
async fn sqlite_store_manifest_requires_exact_lease_credential_and_limits_expiry() {
    let path = TestPath::new("manifest-credential");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let lease = connect(&store, "tenant", "device", "device").await;
    let signed = manifest_fixture(&lease, 1, vec![session("pi/owned")]);
    let mut wrong = signed.clone();
    wrong.evidence.signer_credential.signed_bytes.push(1);
    assert_eq!(
        store.replace_sessions(&lease, wrong).await,
        Err(StoreError::InvalidInput)
    );
    let mut overlong = signed.clone();
    overlong.evidence.signed_expires_at_ms += 1;
    assert_eq!(
        store.replace_sessions(&lease, overlong).await,
        Err(StoreError::InvalidInput)
    );
    assert!(store
        .list_sessions(&lease)
        .await
        .unwrap()
        .sessions
        .is_empty());
    assert_eq!(
        store
            .replace_sessions(&lease, signed.clone())
            .await
            .unwrap()
            .applied,
        ["pi/owned"]
    );
    assert_eq!(
        store.list_sessions(&lease).await.unwrap().manifests,
        [signed.evidence]
    );
}

#[tokio::test]
async fn sqlite_store_manifest_credential_epochs_allow_renewal_and_reject_downgrade() {
    let path = TestPath::new("manifest-credential-epoch");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let old = store
        .connect(device("tenant", "owner", 5_000), ConnectionId("old".into()))
        .await
        .unwrap();
    store
        .replace_sessions(&old, manifest_fixture(&old, 100, vec![session("pi/old")]))
        .await
        .unwrap();

    let renewed = store
        .connect(
            device("tenant", "owner", 10_000),
            ConnectionId("renewed".into()),
        )
        .await
        .unwrap();
    let renewal = manifest_fixture(&renewed, 1, vec![session("pi/renewed")]);
    store
        .replace_sessions(&renewed, renewal.clone())
        .await
        .expect("newer credential epoch permits a reset sequence");

    let downgrade = store
        .connect(
            device("tenant", "owner", 5_000),
            ConnectionId("downgrade".into()),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .replace_sessions(
                &downgrade,
                manifest_fixture(&downgrade, 101, vec![session("pi/downgraded")]),
            )
            .await,
        Err(StoreError::ManifestConflict)
    );
    let renewed_again = store
        .connect(
            device("tenant", "owner", 10_000),
            ConnectionId("renewed-again".into()),
        )
        .await
        .unwrap();
    store
        .replace_sessions(&renewed_again, renewal.clone())
        .await
        .expect("rejected downgrade did not replace the pinned renewal");
    assert_eq!(
        store.list_sessions(&renewed_again).await.unwrap().manifests,
        [renewal.evidence]
    );
}

#[tokio::test]
async fn sqlite_store_manifest_sequence_and_evidence_are_atomic_across_reopen() {
    let path = TestPath::new("manifest-evidence");
    let clock = clock_at(1_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let owner = connect(&store, "tenant", "owner", "owner").await;
    let other = connect(&store, "tenant", "other", "other").await;
    publish(&store, &other, vec![session("pi/occupied")])
        .await
        .unwrap();
    let mut signed = manifest_fixture(
        &owner,
        u64::MAX - 1,
        vec![session("pi/owned"), session("pi/occupied")],
    );
    signed.evidence.signed_expires_at_ms = 2_000;
    signed.evidence.signed_bytes = vec![190, 239, 0, 91];
    assert_eq!(
        store
            .replace_sessions(&owner, signed.clone())
            .await
            .unwrap(),
        SnapshotResult {
            applied: vec!["pi/owned".into()],
            conflicts: vec!["pi/occupied".into()]
        }
    );
    let before = store.list_sessions(&other).await.unwrap();
    assert!(before.manifests.contains(&signed.evidence));
    assert_eq!(
        before
            .sessions
            .iter()
            .find(|s| s.id == "pi/occupied")
            .unwrap()
            .owner_device_id,
        "other"
    );
    let mut equivocation = signed.clone();
    equivocation.evidence.signed_bytes[0] ^= 0x10;
    equivocation.sessions = vec![session("pi/forged")];
    assert_eq!(
        store.replace_sessions(&owner, equivocation).await,
        Err(StoreError::ManifestConflict)
    );
    assert_eq!(store.list_sessions(&other).await.unwrap(), before);
    assert_eq!(
        store.replace_sessions(&other, signed.clone()).await,
        Err(StoreError::InvalidInput)
    );
    drop(store);

    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let owner = connect(&store, "tenant", "owner", "owner-2").await;
    let mut rollback = signed.clone();
    rollback.evidence.sequence -= 1;
    assert_eq!(
        store.replace_sessions(&owner, rollback).await,
        Err(StoreError::ManifestConflict)
    );
    assert!(store
        .list_sessions(&owner)
        .await
        .unwrap()
        .sessions
        .is_empty());
    store
        .replace_sessions(&owner, signed.clone())
        .await
        .unwrap();
    let after = store.list_sessions(&owner).await.unwrap();
    assert_eq!(after.manifests, [signed.evidence]);
    assert_eq!(
        after
            .sessions
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        ["pi/owned"]
    );
    clock.manual().unwrap().advance(1_000);
    assert_eq!(
        store.list_sessions(&owner).await.unwrap(),
        DirectorySnapshot {
            sessions: vec![],
            manifests: vec![]
        }
    );
}

#[tokio::test]
async fn sqlite_store_list_overflow_is_typed_and_never_partial() {
    let path = TestPath::new("list-bound");
    let store = SqliteStore::open(
        &path.0,
        clock_at(1_000),
        Policy {
            max_list_rows: 2,
            max_list_bytes: 300,
            ..Policy::default()
        },
    )
    .await
    .unwrap();
    let device = connect(&store, "tenant", "device", "device").await;
    let other = connect(&store, "tenant", "other", "other").await;
    publish(&store, &device, vec![session("a"), session("b")])
        .await
        .unwrap();
    assert_eq!(
        store.list_sessions(&device).await.unwrap().sessions.len(),
        2
    );
    publish(
        &store,
        &other,
        vec![session("c"), session("f"), session("g")],
    )
    .await
    .unwrap();
    assert_eq!(
        store.list_sessions(&device).await,
        Err(StoreError::ListOverflow)
    );
    assert_eq!(
        store.list_work(),
        super::sqlite::ListWork {
            preflight_rows: 3,
            decoded_rows: 0,
            decoded_bytes: 0
        }
    );
    store.disconnect(&other).await.unwrap();
    assert_eq!(
        store.list_sessions(&device).await.unwrap().sessions.len(),
        2
    );

    let mut large = manifest_fixture(&device, u64::MAX, vec![session("d")]);
    large.evidence.signed_bytes = vec![0xaa; 300];
    store.replace_sessions(&device, large).await.unwrap();
    assert_eq!(
        store.list_sessions(&device).await,
        Err(StoreError::ListOverflow)
    );
    assert_eq!(
        store.list_work(),
        super::sqlite::ListWork {
            preflight_rows: 1,
            decoded_rows: 0,
            decoded_bytes: 0
        }
    );

    // Count actual UTF-8 bytes (not code points) even without large signed evidence.
    let other = connect(&store, "tenant", "other", "other-2").await;
    store.disconnect(&device).await.unwrap();
    let unicode = SessionAdvertisement {
        metadata_json: "💠".repeat(100),
        ..session("e")
    };
    publish(&store, &other, vec![unicode]).await.unwrap();
    assert_eq!(
        store.list_sessions(&other).await,
        Err(StoreError::ListOverflow)
    );
    publish(&store, &other, vec![session("e")]).await.unwrap();
    let list = store.list_sessions(&other).await.unwrap();
    assert_eq!(list.sessions.len(), 1);
    assert_eq!(list.sessions[0].id, "e");
    assert_eq!(
        store.list_work().decoded_rows,
        2,
        "the probe must count the successful row and manifest"
    );
    assert!(store.list_work().decoded_bytes > 0);
}

#[test]
fn store_default_list_budget_has_room_for_multiple_maximal_snapshots() {
    let policy = Policy::default();
    assert_eq!(policy.max_list_rows, 8 * policy.max_snapshot_rows);
    assert_eq!(policy.max_list_bytes, 8 * policy.max_snapshot_bytes);
}

#[tokio::test]
async fn sqlite_store_snapshot_replaces_visible_rows_and_disconnect_hides_them() {
    let path = TestPath::new("snapshot");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let observer = connect(&store, "tenant", "observer", "observer-1").await;
    let target = connect(&store, "tenant", "target", "target-1").await;

    publish(&store, &target, vec![session("pi/old")])
        .await
        .unwrap();
    assert_eq!(
        store
            .list_sessions(&observer)
            .await
            .unwrap()
            .sessions
            .into_iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        vec!["pi/old"]
    );
    publish(&store, &target, vec![session("pi/new")])
        .await
        .unwrap();
    assert_eq!(
        store
            .list_sessions(&observer)
            .await
            .unwrap()
            .sessions
            .into_iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        vec!["pi/new"]
    );
    store.disconnect(&target).await.unwrap();
    assert!(store
        .list_sessions(&observer)
        .await
        .unwrap()
        .sessions
        .is_empty());
}

#[tokio::test]
async fn sqlite_store_replaced_connection_becomes_stale() {
    let path = TestPath::new("stale");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let observer = connect(&store, "tenant", "observer", "observer").await;
    let old = connect(&store, "tenant", "target", "reused-id").await;
    publish(&store, &old, vec![session("pi/target")])
        .await
        .unwrap();
    let current = connect(&store, "tenant", "target", "reused-id").await;
    publish(&store, &current, vec![session("pi/target")])
        .await
        .unwrap();

    assert_eq!(
        store.disconnect(&old).await,
        Err(StoreError::StaleConnection)
    );
    assert_eq!(
        publish(&store, &old, vec![]).await,
        Err(StoreError::StaleConnection)
    );
    assert_eq!(
        store
            .list_sessions(&observer)
            .await
            .unwrap()
            .sessions
            .into_iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        vec!["pi/target"]
    );
}

#[tokio::test]
async fn sqlite_store_partial_snapshot_preserves_foreign_owner() {
    let path = TestPath::new("partial-snapshot");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let first = connect(&store, "tenant", "first", "first").await;
    let second = connect(&store, "tenant", "second", "second").await;
    publish(&store, &first, vec![session("pi/owned")])
        .await
        .unwrap();

    let result = publish(
        &store,
        &second,
        vec![session("pi/owned"), session("pi/valid")],
    )
    .await
    .unwrap();
    assert_eq!(result.applied, vec!["pi/valid"]);
    assert_eq!(result.conflicts, vec!["pi/owned"]);
    let rows = store.list_sessions(&first).await.unwrap().sessions;
    assert_eq!(
        rows.into_iter()
            .map(|entry| (entry.id, entry.owner_device_id))
            .collect::<Vec<_>>(),
        vec![
            ("pi/owned".into(), "first".into()),
            ("pi/valid".into(), "second".into())
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sqlite_store_creates_private_directory_and_database_files() {
    use std::os::unix::fs::PermissionsExt;

    let root = std::env::temp_dir().join(format!(
        "pi-famulus-relay-private-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let directory = root.join("relay");
    let path = directory.join("store.sqlite3");
    let store = SqliteStore::open(&path, clock_at(1_000), Policy::default())
        .await
        .unwrap();

    let mode =
        |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&directory), 0o700);
    for file in [
        path.clone(),
        PathBuf::from(format!("{}.lock", path.display())),
        PathBuf::from(format!("{}-wal", path.display())),
        PathBuf::from(format!("{}-shm", path.display())),
    ] {
        assert_eq!(mode(&file), 0o600, "{} was not private", file.display());
    }

    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn sqlite_store_process_lock_canonicalizes_nonexistent_parent_alias() {
    use std::os::unix::fs::symlink;

    let root = std::env::temp_dir().join(format!(
        "pi-famulus-relay-store-parent-alias-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let real_parent = root.join("real");
    let alias_parent = root.join("alias");
    std::fs::create_dir_all(&real_parent).unwrap();
    symlink(&real_parent, &alias_parent).unwrap();
    let real = real_parent.join("relay.sqlite3");
    let alias = alias_parent.join("relay.sqlite3");
    let first = SqliteStore::open(&real, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    assert!(matches!(
        SqliteStore::open(&alias, clock_at(1_000), Policy::default()).await,
        Err(StoreError::Busy)
    ));
    drop(first);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn sqlite_store_process_lock_covers_symlink_alias() {
    use std::os::unix::fs::symlink;

    let path = TestPath::new("lock-alias");
    let alias = path.0.with_file_name(format!(
        "{}-alias.sqlite3",
        path.0.file_stem().unwrap().to_string_lossy()
    ));
    let first = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    symlink(&path.0, &alias).unwrap();
    assert!(matches!(
        SqliteStore::open(&alias, clock_at(1_000), Policy::default()).await,
        Err(StoreError::Busy)
    ));
    drop(first);
    std::fs::remove_file(alias).unwrap();
}

#[tokio::test]
async fn sqlite_store_repeated_open_drop_releases_lock_resources() {
    let path = TestPath::new("lock-resources");
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let lock_path = path.0.with_extension("sqlite3.lock");
    // Keep the sidecar in place: unlinking would hide leaks and change the lock inode.
    for _ in 0..32 {
        let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
            .await
            .unwrap();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert_eq!(open_fds_for_path(&lock_path), 1, "live lock descriptor");
        drop(store);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert_eq!(open_fds_for_path(&lock_path), 0, "leaked lock descriptor");
    }
}

#[tokio::test]
async fn sqlite_store_process_lock_is_exclusive() {
    let path = TestPath::new("lock");
    let first = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    assert!(matches!(
        SqliteStore::open(&path.0, clock_at(1_000), Policy::default()).await,
        Err(StoreError::Busy)
    ));
    drop(first);
    SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
}
