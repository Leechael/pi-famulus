use super::*;
use crate::relay::endpoint::{Address, Binding, Status};

// These drive the bridge over its Unix socket.
#[cfg(unix)]
mod collection;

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
        db.reserve_endpoint_post(&recorded, expiry, expiry - 1)
            .unwrap(),
        Post::New
    ));
    db.complete_endpoint_post(&recorded, Status::Delivered)
        .unwrap();
    assert!(matches!(
        db.reserve_endpoint_post(&uncertain, expiry, expiry - 1)
            .unwrap(),
        Post::New
    ));

    assert!(matches!(
        db.reserve_endpoint_post(&recorded, expiry, expiry).unwrap(),
        Post::Recorded(Status::Delivered)
    ));
    assert!(matches!(
        db.reserve_endpoint_post(&uncertain, expiry, expiry)
            .unwrap(),
        Post::Uncertain
    ));
    db.floor(expiry + CLOCK_SKEW_MS).unwrap();
    let count: i64 = db
        .db
        .query_row("SELECT COUNT(*) FROM endpoint_post", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        count, 2,
        "endpoint POST evidence was collected inside skew grace"
    );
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
            .query_row("SELECT COUNT(*) FROM endpoint_post", [], |row| row
                .get::<_, i64>(0))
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
        batch
            .iter()
            .map(|r| r.route.0.id.as_str())
            .collect::<Vec<_>>(),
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
    db.db
        .execute_batch(
            "DROP TABLE receipt_outbox;
        ALTER TABLE meta DROP COLUMN forward_jump;
        ALTER TABLE endpoint_ingress DROP COLUMN target;
        CREATE TABLE receipt_outbox (
            seq INTEGER PRIMARY KEY, scope TEXT NOT NULL, origin TEXT NOT NULL,
            id TEXT NOT NULL, status TEXT NOT NULL, commitment BLOB NOT NULL,
            route TEXT NOT NULL, boundary INTEGER NOT NULL,
            UNIQUE(scope,origin,id,status,commitment));
        INSERT INTO endpoint_post VALUES ('root','owner','origin','id',X'00',9000,'dropped');
        PRAGMA user_version=3;",
        )
        .unwrap();
    let path = PathTaken::Relay {
        scope: "relay".into(),
        generation: 1,
        recipient: "recipient".into(),
        commitment: [7; 32],
    };
    let key = Key {
        root: "root".into(),
        origin: "origin".into(),
        id: "id".into(),
    };
    let route = serde_json::to_string(&(&key, "pi/target", &path)).unwrap();
    db.db
        .execute(
            "INSERT INTO receipt_outbox VALUES (13,'relay','origin','id','read',X'00',?1,9000)",
            [route],
        )
        .unwrap();
    drop(db);

    let mut db = Ledger::open(&dir.0).unwrap();
    let rows = db.receipts("relay", 100).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].seq, 13);
    assert_eq!(rows[0].status, "read");
    db.ack("relay", &rows[0]).unwrap();
    db.queue(&key, "pi/target", &path, 9000, "read", 100)
        .unwrap();
    assert!(db.receipts("relay", 100).unwrap()[0].seq > 13);
    let old_outcome: Option<String> = db
        .db
        .query_row("SELECT outcome FROM endpoint_post", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        old_outcome, None,
        "old signed-dropped decisions were not proven"
    );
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
        .reserve(
            key.clone(),
            &semantics,
            path.clone(),
            lifetime.created_at_ms,
        )
        .unwrap()
    else {
        panic!("expected a new reservation")
    };
    assert_eq!(db.finish(&attempt, Err(true)).unwrap(), None);
    assert_eq!(
        db.reserve(
            key.clone(),
            &semantics,
            path.clone(),
            lifetime.created_at_ms
        )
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

fn persisted_floor(db: &Ledger) -> u64 {
    db.db
        .query_row("SELECT floor FROM meta", [], |row| row.get::<_, i64>(0))
        .unwrap() as u64
}

fn rows(db: &Ledger, table: &str) -> i64 {
    db.db
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

#[test]
fn collect_removes_a_record_at_the_end_of_its_retention_and_writes_nothing_before() {
    let expiry = 1_000_000_u64;
    for (table, insert, end) in [
        (
            "endpoint_post",
            "INSERT INTO endpoint_post VALUES ('root','owner','origin','id',X'00',?1,NULL)",
            expiry + CLOCK_SKEW_MS + 1,
        ),
        (
            "endpoint_submission",
            "INSERT INTO endpoint_submission VALUES ('scope','id','session','binding',?1,'delivered',0)",
            expiry + QUEUE_TTL_MS,
        ),
        (
            "endpoint_ingress",
            "INSERT INTO endpoint_ingress VALUES ('id','source',?1,'delivered',0,'pi/target')",
            expiry + QUEUE_TTL_MS,
        ),
    ] {
        let dir = crate::relay::tests::TempDir::new();
        let mut db = Ledger::open(&dir.0).unwrap();
        db.floor(expiry).unwrap();
        db.db.execute(insert, [expiry as i64]).unwrap();

        assert!(!db.collect(end - 1).unwrap(), "{table}");
        assert_eq!(rows(&db, table), 1, "{table} lost a record inside its retention");
        assert_eq!(
            persisted_floor(&db),
            expiry,
            "{table}: a pass with nothing to remove moved the persisted floor"
        );
        assert_eq!(db.forward_jump().unwrap(), 0, "{table}");

        assert!(!db.collect(end).unwrap(), "{table}");
        assert_eq!(rows(&db, table), 0, "{table} kept a record past its retention");
        assert_eq!(
            persisted_floor(&db),
            end,
            "{table}: a removal did not persist the time it was decided at"
        );
        assert_eq!(
            db.forward_jump().unwrap(),
            0,
            "{table}: a removal was recorded as a forward jump of the clock"
        );
    }
}

#[test]
fn a_removal_after_a_quiet_week_is_no_forward_jump_and_a_late_message_still_is() {
    let dir = crate::relay::tests::TempDir::new();
    let mut db = Ledger::open(&dir.0).unwrap();
    let post = |db: &mut Ledger, id: &str, now: u64| {
        db.reserve_endpoint_ingress(id, "webhook/alerts", "pi/target", now + 60_000, now)
            .unwrap()
    };
    let posted = 1_000_000;
    assert!(post(&mut db, "posted", posted));
    // Nothing else is written until the record's seven days are over.
    let removed = posted + 60_000 + QUEUE_TTL_MS;
    assert!(!db.collect(removed).unwrap());
    assert!(db.endpoint_projection("posted").unwrap().is_none());
    assert_eq!(persisted_floor(&db), removed);
    assert_eq!(
        db.forward_jump().unwrap(),
        0,
        "the quiet time before a removal was recorded as a forward jump of the clock"
    );
    // A message that finds the clock further ahead of the floor than the
    // skew allowance is recorded, as before.
    let late = removed + CLOCK_SKEW_MS + 1;
    assert!(post(&mut db, "late", late));
    assert_eq!(db.forward_jump().unwrap(), CLOCK_SKEW_MS + 1);
}

#[test]
fn a_collected_post_cannot_be_recorded_again_under_an_earlier_clock() {
    let dir = crate::relay::tests::TempDir::new();
    let mut db = Ledger::open(&dir.0).unwrap();
    let (posted, expiry) = (1_000_000_u64, 1_060_000_u64);
    let post = |db: &mut Ledger, now| {
        db.reserve_endpoint_ingress("hosted", "owner", "pi/target", expiry, now)
            .unwrap()
    };
    assert!(post(&mut db, posted));
    assert!(!post(&mut db, posted), "one id was recorded twice");
    assert!(!db.collect(expiry + QUEUE_TTL_MS).unwrap());
    assert!(db.endpoint_projection("hosted").unwrap().is_none());
    assert!(
        !post(&mut db, posted),
        "a clock set back replayed a post whose record had been removed"
    );
}

#[test]
fn collect_works_through_a_backlog_one_bounded_pass_at_a_time() {
    let dir = crate::relay::tests::TempDir::new();
    let mut db = Ledger::open(&dir.0).unwrap();
    let now = 1_000_000 + QUEUE_TTL_MS;
    db.db
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?1)
             INSERT INTO endpoint_ingress
             SELECT 'old-'||i, 'source', 1000000, 'delivered', 0, 'pi/target' FROM n",
            [2 * GC_BATCH + 1],
        )
        .unwrap();
    db.db
        .execute(
            "INSERT INTO endpoint_ingress VALUES ('young','source',1000001,'delivered',0,'pi/target')",
            [],
        )
        .unwrap();
    assert!(db.collect(now).unwrap());
    assert_eq!(rows(&db, "endpoint_ingress"), GC_BATCH + 2);
    assert!(db.collect(now).unwrap());
    assert_eq!(rows(&db, "endpoint_ingress"), 2);
    assert!(
        !db.collect(now).unwrap(),
        "a finished backlog asked for another pass"
    );
    assert_eq!(rows(&db, "endpoint_ingress"), 1);
    assert_eq!(
        db.endpoint_projection("young").unwrap().unwrap().0,
        "delivered"
    );
}

#[test]
fn collect_fails_while_the_ledger_is_busy_and_removes_the_record_once_it_is_free() {
    let dir = crate::relay::tests::TempDir::new();
    let mut db = Ledger::open(&dir.0).unwrap();
    db.db
        .execute(
            "INSERT INTO endpoint_ingress VALUES ('id','source',1000000,'delivered',0,'pi/target')",
            [],
        )
        .unwrap();
    let now = 1_000_000 + QUEUE_TTL_MS;
    let writer = Connection::open(dir.0.join("device-ingress.sqlite3")).unwrap();
    writer
        .execute_batch("PRAGMA busy_timeout = 0; BEGIN IMMEDIATE;")
        .unwrap();
    assert!(db.collect(now).is_err());
    assert_eq!(rows(&db, "endpoint_ingress"), 1);
    assert_eq!(persisted_floor(&db), 0);
    writer.execute_batch("ROLLBACK").unwrap();
    assert!(!db.collect(now).unwrap());
    assert_eq!(rows(&db, "endpoint_ingress"), 0);
}
