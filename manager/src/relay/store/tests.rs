use super::sqlite::SqliteStore;
use super::*;
use crate::clock::Clock;
use std::path::PathBuf;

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

fn device(tenant: &str, device: &str, not_after_ms: u64) -> AuthenticatedDevice {
    AuthenticatedDevice {
        tenant_id: tenant.into(),
        device_id: device.into(),
        credential_not_after_ms: not_after_ms,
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

fn receipt_fixture(
    lease: &ConnectionLease,
    id: impl Into<String>,
    status: MessageStatus,
    payload: &[u8],
) -> DeliveryReceipt {
    use sha2::{Digest, Sha256};
    DeliveryReceipt {
        lease: lease.clone(),
        proof: RecipientProof {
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

fn message(id: &str, to: &str, payload: &[u8]) -> NewMessage {
    NewMessage {
        id: id.into(),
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
        generation: 7,
        nonce,
    };
    let new_message = NewMessage {
        id: "message".into(),
        to_session: "pi/target".into(),
        from_session: None,
        reply_to: None,
        from_mode: "session".into(),
        payload: payload.clone(),
    };
    let delivery = DeliveryAttempt {
        message_id: "message".into(),
        origin_device_id: "sender".into(),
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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
async fn sqlite_store_backfills_delivered_receipt_after_sender_reconnect() {
    let path = TestPath::new("receipt");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender-1").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient-1").await;
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    assert!(
        store
            .claim_outbound(&recipient, 10)
            .await
            .unwrap()
            .is_empty()
    );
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    store.disconnect(&recipient).await.unwrap();
    let outcome = store
        .submit(&sender, message("expires", "pi/recipient", b"opaque"))
        .await
        .unwrap();
    confirm_submit(&store, &sender, &outcome).await;
    clock.manual().unwrap().advance(500);
    store.maintain().await.unwrap();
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    clock.manual().unwrap().advance(500);
    assert_eq!(
        store
            .submit(&sender, message("at-boundary", "pi/recipient", b"opaque"))
            .await,
        Err(StoreError::CredentialExpired)
    );
}

#[tokio::test]
async fn sqlite_store_rejects_1001st_without_evicting_oldest() {
    let path = TestPath::new("cap");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient-1").await;
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let first = store.claim_outbound(&recipient, 1).await.unwrap();
    let Outbound::Delivery(first) = &first[0] else {
        panic!("expected delivery")
    };
    assert_eq!(first.message_id, "message-0000");
}

#[tokio::test]
async fn sqlite_store_replays_fifo_by_creation_time_then_message_id() {
    let path = TestPath::new("fifo");
    let clock = clock_at(1_000);
    let store = SqliteStore::open(&path.0, clock.clone(), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient-1").await;
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    store.disconnect(&recipient).await.unwrap();
    store
        .submit(&sender, message("zz-older", "pi/recipient", b"oldest"))
        .await
        .unwrap();
    clock.manual().unwrap().advance(1);
    // Same creation time: message ID, not insertion order, breaks the tie.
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
    let recipient = connect(&store, "tenant", "recipient", "recipient-2").await;
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let claimed = store.claim_outbound(&recipient, 4).await.unwrap();
    assert_eq!(
        claimed
            .into_iter()
            .map(|outbound| match outbound {
                Outbound::Delivery(delivery) => delivery.message_id,
                Outbound::Receipt(_) => panic!("unexpected receipt"),
            })
            .collect::<Vec<_>>(),
        vec![
            "zz-older",
            "a-inserted-third",
            "m-inserted-first",
            "z-inserted-second",
        ]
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    store
        .replace_sessions(&bystander, vec![session("pi/bystander")])
        .await
        .unwrap();
    assert_eq!(
        store
            .submit(&intruder, message("foreign", "pi/recipient", b"bad"))
            .await,
        Err(StoreError::NotFound)
    );
    let mut spoofed = message("spoof", "pi/recipient", b"bad");
    spoofed.from_session = Some("pi/bystander".into());
    assert_eq!(
        store.submit(&sender, spoofed).await,
        Err(StoreError::NotFound)
    );
    let outcome = store
        .submit(&sender, message("legit", "pi/recipient", b"good"))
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
    assert!(
        store
            .claim_outbound(&bystander, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .claim_outbound(&intruder, 10)
            .await
            .unwrap()
            .is_empty()
    );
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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

    assert!(
        store
            .claim_outbound(&bystander, 10)
            .await
            .unwrap()
            .is_empty()
    );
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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
    let policy = Policy {
        per_session_cap: 20,
        ..Policy::default()
    };
    let store = SqliteStore::open(&path.0, clock.clone(), policy.clone())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    store
        .replace_sessions(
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
                .submit(&sender, message("immediate-probe", "pi/probe", b"opaque"))
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    competitor.execute_batch("COMMIT").unwrap();
    assert!(
        probe.await.unwrap().is_ok(),
        "domain transaction did not wait at BEGIN IMMEDIATE"
    );

    let outcomes = futures_util::future::join_all((0..40).map(|index| {
        let store = if index % 2 == 0 {
            first.clone()
        } else {
            second.clone()
        };
        let sender = sender.clone();
        async move {
            store
                .submit(
                    &sender,
                    message(&format!("concurrent-{index}"), "pi/recipient", b"opaque"),
                )
                .await
        }
    }))
    .await;
    assert_eq!(
        outcomes.iter().filter(|outcome| outcome.is_ok()).count(),
        20
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| **outcome == Err(StoreError::Capacity))
            .count(),
        20
    );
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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
async fn sqlite_store_retries_busy_startup_migration() {
    let path = TestPath::new("busy-migration");
    version_two_fixture(&path, false);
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
    assert_eq!(version, 3);
}

#[tokio::test]
async fn sqlite_store_retries_busy_startup_recovery() {
    let path = TestPath::new("busy-recovery");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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
    let explain = |sql: &str| {
        let sql = format!("EXPLAIN QUERY PLAN {sql}");
        let mut statement = connection.prepare(&sql).unwrap();
        statement
            .query_map([1_000, 64], |row| row.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let expiry = explain(super::sqlite::EXPIRY_SQL);
    assert!(expiry.contains("messages_expiry"), "{expiry}");
    let gc = explain(super::sqlite::GC_SQL);
    assert!(gc.contains("messages_gc"), "{gc}");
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
            "INSERT INTO schema_migrations(version, applied_at_ms) VALUES (4, 0)",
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    store.disconnect(&recipient).await.unwrap();
    let request = message("interleaved", "pi/recipient", b"opaque");
    let initial = store.submit(&sender, request.clone()).await.unwrap();
    assert_eq!(initial.status, MessageStatus::Queued);
    store.disconnect(&sender).await.unwrap();
    let sender = connect(&store, "tenant", "sender", "sender-2").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient-2").await;
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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
    assert!(matches!(
        store.claim_outbound(&sender, 1).await.unwrap().as_slice(),
        [Outbound::Receipt(ReceiptAttempt {
            status: MessageStatus::Accepted,
            ..
        })]
    ));
}

#[tokio::test]
async fn sqlite_store_snapshot_omit_and_readd_releases_delivery_claim() {
    let path = TestPath::new("snapshot-reclaim");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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
    store.replace_sessions(&recipient, vec![]).await.unwrap();
    assert!(
        store
            .claim_outbound(&recipient, 1)
            .await
            .unwrap()
            .is_empty(),
        "an omitted target session remained dispatchable"
    );
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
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
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    store.disconnect(&recipient).await.unwrap();
    let outcome = store
        .submit(&sender, message("renewal", "pi/recipient", b"opaque"))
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
async fn sqlite_store_two_origins_can_send_same_id_to_same_target() {
    let path = TestPath::new("origin-key");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let first = connect(&store, "tenant", "sender", "sender").await;
    let second = connect(&store, "tenant", "z-second", "second").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
        .await
        .unwrap();
    let a = store
        .submit(&first, message("same", "pi/recipient", b"first"))
        .await
        .unwrap();
    let b = store
        .submit(&second, message("same", "pi/recipient", b"second"))
        .await
        .unwrap();
    assert!(!a.deduplicated && !b.deduplicated);
    confirm_submit(&store, &first, &a).await;
    confirm_submit(&store, &second, &b).await;
    assert!(
        matches!(store.claim_outbound(&recipient, 2).await.unwrap().as_slice(),
        [Outbound::Delivery(a), Outbound::Delivery(b)] if a.payload == b"first" && b.payload == b"second")
    );
}

fn version_two_fixture(path: &TestPath, populated: bool) {
    let db = rusqlite::Connection::open(&path.0).unwrap();
    db.execute_batch("CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY, applied_at_ms INTEGER NOT NULL);
        INSERT INTO schema_migrations VALUES (1, 0), (2, 0);").unwrap();
    db.execute_batch(include_str!("migrations/001_initial.sql"))
        .unwrap();
    db.execute_batch(include_str!(
        "migrations/002_global_maintenance_indexes.sql"
    ))
    .unwrap();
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
async fn sqlite_store_refuses_populated_legacy_schema_without_touching_its_rows() {
    let path = TestPath::new("old-populated");
    version_two_fixture(&path, true);
    assert!(matches!(
        SqliteStore::open(&path.0, clock_at(1_000), Policy::default()).await,
        Err(StoreError::Migration)
    ));
    let db = rusqlite::Connection::open(&path.0).unwrap();
    assert_eq!(
        db.query_row("SELECT MAX(version) FROM schema_migrations", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2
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
    version_two_fixture(&path, false);
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let lease = connect(&store, "tenant", "recipient", "recipient").await;
    assert!(store.list_sessions(&lease).await.unwrap().is_empty());
    drop(store);
    let db = rusqlite::Connection::open(&path.0).unwrap();
    assert_eq!(
        db.query_row("SELECT MAX(version) FROM schema_migrations", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        3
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
    store
        .replace_sessions(&a_recipient, vec![session("pi/shared")])
        .await
        .unwrap();
    store
        .replace_sessions(&b_recipient, vec![session("pi/shared")])
        .await
        .unwrap();
    store
        .submit(&a_sender, message("shared-id", "pi/shared", b"tenant-a"))
        .await
        .unwrap();
    store
        .submit(&b_sender, message("shared-id", "pi/shared", b"tenant-b"))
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
    store.replace_sessions(&recipient, sessions).await.unwrap();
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
    store.replace_sessions(&recipient, sessions).await.unwrap();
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
async fn sqlite_store_bounds_gc_batches_and_retains_cutoff_equality() {
    let path = TestPath::new("bounded-gc");
    let clock = clock_at(1_000);
    let policy = Policy {
        terminal_retention: std::time::Duration::from_millis(500),
        ..Policy::default()
    };
    let store = SqliteStore::open(&path.0, clock.clone(), policy)
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    let sessions = (0..70)
        .map(|index| session(&format!("pi/recipient-{index:02}")))
        .collect();
    store.replace_sessions(&recipient, sessions).await.unwrap();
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
    clock.manual().unwrap().advance(500);
    assert_eq!(store.maintain().await.unwrap().collected, 0);
    clock.manual().unwrap().advance(1);
    assert_eq!(store.maintain().await.unwrap().collected, 64);
    assert_eq!(store.maintain().await.unwrap().collected, 6);
}

#[tokio::test]
async fn sqlite_store_terminal_ack_and_expiry_are_first_commit_wins() {
    let path = TestPath::new("terminal-expiry-race");
    let clock = clock_at(1_000);
    let policy = Policy {
        queue_ttl: std::time::Duration::from_millis(500),
        terminal_retention: std::time::Duration::from_millis(500),
        ..Policy::default()
    };
    let store = SqliteStore::open(&path.0, clock.clone(), policy)
        .await
        .unwrap();
    let sender = connect(&store, "tenant", "sender", "sender").await;
    let recipient = connect(&store, "tenant", "recipient", "recipient").await;
    store
        .replace_sessions(&recipient, vec![session("pi/recipient")])
        .await
        .unwrap();

    let expires = store
        .submit(&sender, message("expiry-wins", "pi/recipient", b"opaque"))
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
    clock.manual().unwrap().advance(500);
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
    clock.manual().unwrap().advance(500);
    let maintenance = store.maintain().await.unwrap();
    assert_eq!(maintenance.expired, 0);
    assert_eq!(maintenance.collected, 0);
    clock.manual().unwrap().advance(1);
    assert_eq!(store.maintain().await.unwrap().collected, 2);
    assert!(
        store
            .submit(&sender, message("ack-wins", "pi/recipient", b"replacement"))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn sqlite_store_snapshot_replaces_visible_rows_and_disconnect_hides_them() {
    let path = TestPath::new("snapshot");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let observer = connect(&store, "tenant", "observer", "observer-1").await;
    let target = connect(&store, "tenant", "target", "target-1").await;

    store
        .replace_sessions(&target, vec![session("pi/old")])
        .await
        .unwrap();
    assert_eq!(
        store
            .list_sessions(&observer)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        vec!["pi/old"]
    );
    store
        .replace_sessions(&target, vec![session("pi/new")])
        .await
        .unwrap();
    assert_eq!(
        store
            .list_sessions(&observer)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        vec!["pi/new"]
    );
    store.disconnect(&target).await.unwrap();
    assert!(store.list_sessions(&observer).await.unwrap().is_empty());
}

#[tokio::test]
async fn sqlite_store_replaced_connection_becomes_stale() {
    let path = TestPath::new("stale");
    let store = SqliteStore::open(&path.0, clock_at(1_000), Policy::default())
        .await
        .unwrap();
    let observer = connect(&store, "tenant", "observer", "observer").await;
    let old = connect(&store, "tenant", "target", "reused-id").await;
    store
        .replace_sessions(&old, vec![session("pi/target")])
        .await
        .unwrap();
    let current = connect(&store, "tenant", "target", "reused-id").await;
    store
        .replace_sessions(&current, vec![session("pi/target")])
        .await
        .unwrap();

    assert_eq!(
        store.disconnect(&old).await,
        Err(StoreError::StaleConnection)
    );
    assert_eq!(
        store.replace_sessions(&old, vec![]).await,
        Err(StoreError::StaleConnection)
    );
    assert_eq!(
        store
            .list_sessions(&observer)
            .await
            .unwrap()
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
    store
        .replace_sessions(&first, vec![session("pi/owned")])
        .await
        .unwrap();

    let result = store
        .replace_sessions(&second, vec![session("pi/owned"), session("pi/valid")])
        .await
        .unwrap();
    assert_eq!(result.applied, vec!["pi/valid"]);
    assert_eq!(result.conflicts, vec!["pi/owned"]);
    let rows = store.list_sessions(&first).await.unwrap();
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
