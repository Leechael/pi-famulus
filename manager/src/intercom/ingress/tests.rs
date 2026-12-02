use super::*;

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
    assert!(matches!(
        db.reserve(other.clone(), &semantic, direct, 1_000_001)
            .unwrap(),
        Reservation::New(_)
    ));
    drop(db);
    let mut db = Ledger::open(&dir.0).unwrap();
    assert_eq!(
        db.reserve(other, &semantic, relay.clone(), 1_000_001)
            .unwrap(),
        Reservation::Existing(None)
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
