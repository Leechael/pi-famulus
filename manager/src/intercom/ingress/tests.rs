use super::*;
use crate::relay::endpoint::{Address, Binding, Status};

#[test]
fn endpoint_posts_survive_expiry_and_skew_with_recorded_or_uncertain_outcomes() {
    let dir = crate::relay::tests::TempDir::new();
    let mut db = Ledger::open(&dir.0).unwrap();
    let expiry = 1_000_000;
    let binding = |id: &str, commitment| Binding {
        root: "root".into(),
        endpoint: Address {
            id: "webhook/hook".into(),
            owner: "a".repeat(64),
            generation: uuid::Uuid::new_v4(),
        },
        origin: "origin".into(),
        message_id: id.into(),
        commitment,
    };
    let recorded = binding("recorded", [1; 32]);
    let uncertain = binding("uncertain", [2; 32]);
    assert!(matches!(
        db.reserve_endpoint_post(&recorded, expiry, expiry - 1).unwrap(),
        Post::New
    ));
    db.complete_endpoint_post(&recorded, Status::Delivered).unwrap();
    assert!(matches!(
        db.reserve_endpoint_post(&uncertain, expiry, expiry - 1).unwrap(),
        Post::New
    ));

    assert!(matches!(
        db.reserve_endpoint_post(&recorded, expiry, expiry).unwrap(),
        Post::Recorded(Status::Delivered)
    ));
    assert!(matches!(
        db.reserve_endpoint_post(&uncertain, expiry, expiry).unwrap(),
        Post::Uncertain
    ));
    db.floor(expiry + CLOCK_SKEW_MS).unwrap();
    let count: i64 = db
        .db
        .query_row("SELECT COUNT(*) FROM endpoint_post", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 2, "endpoint POST evidence was collected inside skew grace");
    db.floor(expiry + CLOCK_SKEW_MS + 1).unwrap();
    let count: i64 = db
        .db
        .query_row("SELECT COUNT(*) FROM endpoint_post", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0, "endpoint POST evidence outlived skew grace");
}

#[test]
fn expired_endpoint_posts_beyond_gc_batch_do_not_block_reused_ids() {
    let dir = crate::relay::tests::TempDir::new();
    let mut db = Ledger::open(&dir.0).unwrap();
    let now = 2_000_000_u64;
    let stale_expiry = now - CLOCK_SKEW_MS - 1;
    let owner = "a".repeat(64);
    let tx = db.db.transaction().unwrap();
    for n in 0..GC_BATCH {
        tx.execute(
            "INSERT INTO endpoint_post VALUES ('root',?1,'origin',?2,X'01',?3,NULL)",
            params![owner, format!("stale-{n}"), (stale_expiry - 1) as i64],
        )
        .unwrap();
    }
    tx.execute(
        "INSERT INTO endpoint_post VALUES ('root',?1,'origin','reused',X'01',?2,NULL)",
        params![owner, stale_expiry as i64],
    )
    .unwrap();
    tx.commit().unwrap();
    db.floor(now).unwrap();
    assert_eq!(
        db.db
            .query_row("SELECT COUNT(*) FROM endpoint_post", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        1,
        "bounded GC did not leave the target row behind"
    );

    let reused = Binding {
        root: "root".into(),
        endpoint: Address {
            id: "webhook/hook".into(),
            owner,
            generation: uuid::Uuid::new_v4(),
        },
        origin: "origin".into(),
        message_id: "reused".into(),
        commitment: [2; 32],
    };
    assert!(
        db.endpoint_post(&reused, now).unwrap().is_none(),
        "an expired row left beyond bounded GC was still visible"
    );
    assert!(matches!(
        db.reserve_endpoint_post(&reused, now + 100, now).unwrap(),
        Post::New
    ));
    let stored: (Vec<u8>, i64) = db
        .db
        .query_row(
            "SELECT commitment,expiry FROM endpoint_post
             WHERE root='root' AND owner=?1 AND origin='origin' AND id=?2",
            params![reused.endpoint.owner, reused.message_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored, (vec![2; 32], (now + 100) as i64));
}

#[test]
fn receipt_outbox_fifo_cap_and_reconnect() {
    let dir = crate::relay::tests::TempDir::new();
    let mut db = Ledger::open(&dir.0).unwrap();
    let path = PathTaken::Relay {
        scope: "relay".into(),
        generation: 1,
        recipient: "recipient".into(),
        commitment: [7; 32],
    };
    let mut key = Key {
        root: "root".into(),
        origin: "origin".into(),
        id: String::new(),
    };
    for n in 0..1025 {
        key.id = n.to_string();
        db.queue(&key, "pi/target", &path, 100_000, "delivered", 100)
            .unwrap();
    }
    let batch = db.receipts("relay", 100).unwrap();
    assert_eq!(
        batch.iter().map(|r| r.route.0.id.as_str()).collect::<Vec<_>>(),
        ["1", "2", "3", "4"]
    );
    db.defer_receipt("relay", &batch[0], 100).unwrap();
    drop(db);
    let mut db = Ledger::open(&dir.0).unwrap();
    assert_eq!(db.receipts("relay", 199).unwrap()[0].route.0.id, "2");
    let mut seen = 0;
    loop {
        let batch = db.receipts("relay", 200).unwrap();
        if batch.is_empty() {
            break;
        }
        for r in batch {
            seen += 1;
            if r.route.0.id == "1" {
                assert_eq!(seen, 1024, "retry is due after fresh work");
            }
            db.ack("relay", &r).unwrap();
        }
    }
    assert_eq!(seen, 1024);
}

#[test]
fn receipt_outbox_migrates_old_rows_and_never_reuses_a_sequence() {
    let dir = crate::relay::tests::TempDir::new();
    let db = Ledger::open(&dir.0).unwrap();
    db.db.execute_batch("DROP TABLE receipt_outbox;
        ALTER TABLE meta DROP COLUMN forward_jump;
        ALTER TABLE endpoint_ingress DROP COLUMN target;
        CREATE TABLE receipt_outbox (
            seq INTEGER PRIMARY KEY, scope TEXT NOT NULL, origin TEXT NOT NULL,
            id TEXT NOT NULL, status TEXT NOT NULL, commitment BLOB NOT NULL,
            route TEXT NOT NULL, boundary INTEGER NOT NULL,
            UNIQUE(scope,origin,id,status,commitment));
        INSERT INTO endpoint_post VALUES ('root','owner','origin','id',X'00',9000,'dropped');
        PRAGMA user_version=3;").unwrap();
    let path = PathTaken::Relay {
        scope: "relay".into(),
        generation: 1,
        recipient: "recipient".into(),
        commitment: [7; 32],
    };
    let key = Key { root: "root".into(), origin: "origin".into(), id: "id".into() };
    let route = serde_json::to_string(&(&key, "pi/target", &path)).unwrap();
    db.db.execute("INSERT INTO receipt_outbox VALUES (13,'relay','origin','id','read',X'00',?1,9000)",
        [route]).unwrap();
    drop(db);

    let mut db = Ledger::open(&dir.0).unwrap();
    let rows = db.receipts("relay", 100).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].seq, 13);
    assert_eq!(rows[0].status, "read");
    db.ack("relay", &rows[0]).unwrap();
    db.queue(&key, "pi/target", &path, 9000, "read", 100).unwrap();
    assert!(db.receipts("relay", 100).unwrap()[0].seq > 13);
    let old_outcome: Option<String> = db.db.query_row("SELECT outcome FROM endpoint_post", [], |r| r.get(0)).unwrap();
    assert_eq!(old_outcome, None, "old signed-dropped decisions were not proven");
}

#[test]
fn preopen_tombstone_cap_is_per_origin_and_persists_through_inclusive_boundary() {
    let dir = crate::relay::tests::TempDir::new();
    let key = Key {
        root: "root".into(),
        origin: "at-cap".into(),
        id: "first".into(),
    };
    let lifetime = Lifetime {
        created_at_ms: 1_000_000,
        expires_at_ms: 1_000_000 + QUEUE_TTL_MS,
    };
    let boundary = lifetime.boundary().unwrap();
    let mut db = Ledger::open(&dir.0).unwrap();
    assert!(db
        .reserve_open(&key, lifetime, lifetime.created_at_ms)
        .unwrap());
    // Seed the other slots transactionally to exercise the real SQLite
    // per-origin accounting without 4,095 independent fsyncs.
    db.db
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i+1<?4)
         INSERT INTO relay_open SELECT ?1, ?2, CAST(i AS TEXT), ?3 FROM n",
            params![key.root, key.origin, boundary as i64, PER_ORIGIN],
        )
        .unwrap();
    // Regression: a forked child can hold a copy of the owner's file
    // description until exec. Dup pins that window without a real child.
    #[cfg(unix)]
    let inherited_owner = db._owner.0.try_clone().unwrap();
    drop(db);
    let mut db = Ledger::open(&dir.0).expect("reopen while the previous owner's fd is inherited");
    #[cfg(unix)]
    drop(inherited_owner);
    assert!(Ledger::open(&dir.0).is_err(), "a live ledger is exclusive");
    let at_cap = Key {
        id: "overflow".into(),
        ..key.clone()
    };
    let other = Key {
        origin: "another-origin".into(),
        ..at_cap.clone()
    };
    let origin_count = |db: &Ledger| {
        db.db
            .query_row(
                "SELECT count(*) FROM relay_open WHERE root=?1 AND origin=?2",
                params![key.root, key.origin],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
    };
    for now in [boundary - 1, boundary] {
        assert!(!db.reserve_open(&key, lifetime, now).unwrap());
        assert!(!db.reserve_open(&at_cap, lifetime, now).unwrap());
        assert_eq!(origin_count(&db), PER_ORIGIN);
    }
    assert!(db.reserve_open(&other, lifetime, boundary).unwrap());
    assert!(!db.reserve_open(&key, lifetime, boundary + 1).unwrap());
    assert!(origin_count(&db) < PER_ORIGIN, "GC starts at boundary + 1");
    drop(db);
    let mut db = Ledger::open(&dir.0).unwrap();
    assert_eq!(db.floor(lifetime.created_at_ms).unwrap(), boundary + 1);
    assert!(!db
        .reserve_open(&key, lifetime, lifetime.created_at_ms)
        .unwrap());
}

#[test]
fn expired_rows_beyond_gc_batch_do_not_block_reused_ids_or_live_capacity() {
    let dir = crate::relay::tests::TempDir::new();
    let mut db = Ledger::open(&dir.0).unwrap();
    let now = 2_000_000_u64;
    let stale_boundary = i64::try_from(now - 1).unwrap();
    let path = serde_json::to_string(&PathTaken::Direct {
        generation: 1,
        epoch: "epoch".into(),
    })
    .unwrap();
    let tx = db.db.transaction().unwrap();
    for n in 0..PER_ORIGIN {
        tx.execute(
            "INSERT INTO ingress VALUES ('root','origin',?1,'pi/target',X'00',1,2,?2,?3,?4,0)",
            params![
                format!("stale-{n}"),
                stale_boundary,
                path,
                format!("remote-{n}")
            ],
        )
        .unwrap();
    }
    // Put the reused ids after the first GC batch so bounded collection cannot
    // accidentally make the test pass.
    for n in 0..=GC_BATCH {
        tx.execute(
            "INSERT INTO relay_open VALUES ('root','relay-origin',?1,?2)",
            params![format!("open-{n}"), stale_boundary],
        )
        .unwrap();
    }
    tx.commit().unwrap();

    let lifetime = Lifetime {
        created_at_ms: now,
        expires_at_ms: now + 100,
    };
    let semantics = Semantics {
        target: "pi/target",
        from: "pi/origin",
        reply_to: "pi/origin",
        mode: "prompting",
        body: "fresh",
        lifetime,
    };
    let fresh = Key {
        root: "root".into(),
        origin: "origin".into(),
        id: "fresh".into(),
    };
    assert!(matches!(
        db.reserve(
            fresh,
            &semantics,
            PathTaken::Direct {
                generation: 2,
                epoch: "new".into(),
            },
            now,
        )
        .unwrap(),
        Reservation::New(_)
    ));

    let reused = Key {
        root: "root".into(),
        origin: "origin".into(),
        id: format!("stale-{}", PER_ORIGIN - 1),
    };
    assert!(matches!(
        db.reserve(
            reused,
            &semantics,
            PathTaken::Direct {
                generation: 2,
                epoch: "new".into(),
            },
            now,
        )
        .unwrap(),
        Reservation::New(_)
    ));

    let open = Key {
        root: "root".into(),
        origin: "relay-origin".into(),
        id: format!("open-{GC_BATCH}"),
    };
    assert!(db.reserve_open(&open, lifetime, now).unwrap());
}

#[test]
fn ledger_read_settles_an_unknown_state_row() {
    let dir = crate::relay::tests::TempDir::new();
    let mut db = Ledger::open(&dir.0).unwrap();
    let key = Key {
        root: "root".into(),
        origin: "origin".into(),
        id: "unknown".into(),
    };
    let lifetime = Lifetime {
        created_at_ms: 1_000_000,
        expires_at_ms: 1_000_200,
    };
    let semantics = Semantics {
        target: "pi/target",
        from: "pi/origin",
        reply_to: "pi/origin",
        mode: "bypass",
        body: "body",
        lifetime,
    };
    let path = PathTaken::Direct {
        generation: 1,
        epoch: "epoch".into(),
    };
    let Reservation::New(attempt) = db
        .reserve(key.clone(), &semantics, path.clone(), lifetime.created_at_ms)
        .unwrap()
    else {
        panic!("expected a new reservation")
    };
    assert_eq!(db.finish(&attempt, Err(true)).unwrap(), None);
    assert_eq!(
        db.reserve(key.clone(), &semantics, path.clone(), lifetime.created_at_ms)
            .unwrap(),
        Reservation::Existing(None),
        "ambiguous injection must persist as state=1"
    );
    assert!(
        db.read(&attempt.local_id, &attempt.target, lifetime.created_at_ms)
            .unwrap()
            .is_some(),
        "an authenticated read must settle a state=1 row"
    );
    assert_eq!(
        db.reserve(key, &semantics, path, lifetime.created_at_ms)
            .unwrap(),
        Reservation::Existing(Some(Proven::Read))
    );
}

#[test]
fn ingress_ledger_reopen_conflict_and_inclusive_expiry() {
    let dir = crate::relay::tests::TempDir::new();
    let mut db = Ledger::open(&dir.0).unwrap();
    let key = Key {
        root: "root".into(),
        origin: "origin".into(),
        id: "mid".into(),
    };
    let direct = PathTaken::Direct {
        generation: 1,
        epoch: "epoch".into(),
    };
    let relay = PathTaken::Relay {
        scope: "pin".into(),
        generation: 2,
        recipient: "receiver".into(),
        commitment: [2; 32],
    };
    let mut semantic = Semantics {
        target: "pi/target",
        from: "pi/origin",
        reply_to: "pi/origin",
        mode: "bypass",
        body: "the original body",
        lifetime: Lifetime {
            created_at_ms: 1_000_000,
            expires_at_ms: 1_000_200,
        },
    };
    let boundary = semantic.lifetime.boundary().unwrap();
    let Reservation::New(attempt) = db
        .reserve(key.clone(), &semantic, direct.clone(), 1_000_000)
        .unwrap()
    else {
        panic!("expected first reserve")
    };
    assert_eq!(
        db.reserve(key.clone(), &semantic, relay.clone(), 1_000_001)
            .unwrap(),
        Reservation::InFlight
    );
    assert_eq!(
        db.finish(&attempt, Ok(Proven::Delivered)).unwrap(),
        Some(Proven::Delivered)
    );
    semantic.target = "pi/different";
    assert_eq!(
        db.reserve(key.clone(), &semantic, relay.clone(), 1_000_001)
            .unwrap(),
        Reservation::Conflict
    );
    semantic.target = "pi/target";
    semantic.lifetime.created_at_ms += 1;
    assert_eq!(
        db.reserve(key.clone(), &semantic, relay.clone(), 1_000_001)
            .unwrap(),
        Reservation::Conflict
    );
    semantic.lifetime.created_at_ms -= 1;
    // A2: separately authenticated origins cannot claim one another's result.
    let other = Key {
        origin: "other".into(),
        ..key.clone()
    };
    let Reservation::New(uncertain) = db
        .reserve(other.clone(), &semantic, direct, 1_000_001)
        .unwrap()
    else {
        panic!("expected independent origin reservation")
    };
    let uncertain_local_id = uncertain.local_id.clone();
    drop(db);
    let mut db = Ledger::open(&dir.0).unwrap();
    assert!(
        db.delivered(&uncertain_local_id, "pi/target", 1_000_001)
            .unwrap()
            .is_some(),
        "delivered must recover a state=0 reservation after reopen"
    );
    assert_eq!(
        db.reserve(other.clone(), &semantic, relay.clone(), 1_000_001)
            .unwrap(),
        Reservation::Existing(Some(Proven::Delivered))
    );
    assert!(
        db.read(&uncertain_local_id, "pi/target", 1_000_001)
            .unwrap()
            .is_some(),
        "read must upgrade a delivered reservation"
    );
    assert_eq!(
        db.reserve(other, &semantic, relay.clone(), 1_000_001)
            .unwrap(),
        Reservation::Existing(Some(Proven::Read))
    );
    for now in [1_000_002, boundary - 1, boundary] {
        assert_eq!(
            db.reserve(key.clone(), &semantic, relay.clone(), now)
                .unwrap(),
            Reservation::Existing(Some(Proven::Delivered))
        );
    }
    assert_eq!(
        db.reserve(key.clone(), &semantic, relay.clone(), boundary + 1)
            .unwrap(),
        Reservation::Expired
    );
    drop(db);
    let mut db = Ledger::open(&dir.0).unwrap();
    assert_eq!(
        db.reserve(key.clone(), &semantic, relay.clone(), boundary)
            .unwrap(),
        Reservation::Expired
    );
    semantic.lifetime = Lifetime {
        created_at_ms: boundary + 1,
        expires_at_ms: boundary + 2,
    };
    assert!(matches!(
        db.reserve(key, &semantic, relay, boundary + 1).unwrap(),
        Reservation::New(_)
    ));
}
