use super::*;
use crate::relay::{
    client::Client,
    directory::Directory,
    endpoint::{Address, Receipt, Route, Status, Submission},
    manifest::{self, Publisher},
    wire::{Outcome, Request, VERSION},
};

fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

async fn member(f: &Fixture, joined: &identity::JoinedMesh, cred: &[u8]) -> Client {
    Client::connect(
        f.addr,
        f.pin,
        f.mesh.authority.root_spki(),
        &joined.device,
        cred,
    )
    .await
    .unwrap()
}

fn ad(owner: &identity::JoinedMesh) -> Address {
    Address {
        id: "webhook/hooks".into(),
        owner: identity::fingerprint(owner.device.spki()),
        generation: uuid::Uuid::new_v4(),
    }
}

async fn publish(
    f: &Fixture,
    client: &mut Client,
    host: &identity::JoinedMesh,
    cred: &[u8],
    address: &Address,
    label: &str,
) {
    let doc = Publisher {
        state: &f.temp.0.join(label),
        root: f.mesh.authority.root_spki(),
        device: &host.device,
        credential: cred,
    }
    .publish(
        NOW,
        NOW + 30_000,
        vec![manifest::endpoint_row(address.clone(), label)],
        None,
    )
    .unwrap();
    assert!(matches!(
        client
            .call(Request::Snapshot {
                v: VERSION,
                id: id(),
                member: base64_encode(cred),
                manifest: base64_encode(&doc)
            })
            .await
            .unwrap(),
        Outcome::Snapshot { .. }
    ));
}

async fn unpublish(
    f: &Fixture,
    client: &mut Client,
    host: &identity::JoinedMesh,
    cred: &[u8],
    label: &str,
) {
    let doc = Publisher {
        state: &f.temp.0.join(label),
        root: f.mesh.authority.root_spki(),
        device: &host.device,
        credential: cred,
    }
    .publish(NOW, NOW + 30_000, Vec::new(), None)
    .unwrap();
    assert!(matches!(
        client
            .call(Request::Snapshot {
                v: VERSION,
                id: id(),
                member: base64_encode(cred),
                manifest: base64_encode(&doc),
            })
            .await
            .unwrap(),
        Outcome::Snapshot { .. }
    ));
}

async fn send(client: &mut Client, submission: Submission) -> Outcome {
    client
        .call(Request::PlaintextEndpointSubmit {
            v: VERSION,
            id: id(),
            submission,
        })
        .await
        .unwrap()
}

async fn claim(client: &mut Client) -> Option<Box<crate::relay::endpoint::Item>> {
    let Outcome::EndpointClaimed { item } = client
        .call(Request::EndpointClaim {
            v: VERSION,
            id: id(),
        })
        .await
        .unwrap()
    else {
        panic!("expected endpoint claim");
    };
    item
}

#[tokio::test]
async fn endpoint_store_fences_claims_keeps_fifo_and_scopes_dedup() {
    let mut f = Fixture::start().await;
    let (a, ca) = delivery_wire::add_member(&mut f, "owner-a");
    let (b, cb) = delivery_wire::add_member(&mut f, "owner-b");
    let (s, cs) = delivery_wire::add_member(&mut f, "sender");
    let (addr_a, addr_b) = (ad(&a), ad(&b));
    let (mut pa, mut pb, mut origin) = (
        member(&f, &a, ca.as_bytes()).await,
        member(&f, &b, cb.as_bytes()).await,
        member(&f, &s, cs.as_bytes()).await,
    );
    publish(&f, &mut pa, &a, ca.as_bytes(), &addr_a, "owner-a").await;
    publish(&f, &mut pb, &b, cb.as_bytes(), &addr_b, "owner-b").await;
    let root = f.mesh.authority.root_spki();
    let Outcome::List { manifests, .. } = origin
        .call(Request::List {
            v: VERSION,
            id: id(),
            revision: None,
            watch: false,
        })
        .await
        .unwrap()
    else {
        panic!("expected directory");
    };
    let mut directory = Directory::open(
        root,
        &f.temp.0.join("sender"),
        vec![ca.as_bytes().to_vec(), cb.as_bytes().to_vec()],
    )
    .unwrap();
    directory.refresh(manifests, NOW).unwrap();
    assert!(directory.resolve("hooks", NOW).is_err());
    assert!(directory.resolve("webhook/hooks", NOW).is_err());
    for (label, addr) in [("owner-a", &addr_a), ("owner-b", &addr_b)] {
        assert_eq!(
            directory
                .resolve(&format!("webhook/hooks@{label}"), NOW)
                .unwrap()
                .endpoint()
                .unwrap()
                .address,
            *addr
        );
    }
    let sub = |device: &DeviceIdentity, cred: &[u8], dest: Address, mid: &str, message: &str| {
        Submission::sign(
            root,
            device,
            cred,
            Route {
                endpoint: dest,
                message_id: mid.into(),
                from: None,
                created_at_ms: NOW,
                expires_at_ms: NOW + 5_000,
            },
            message.into(),
        )
        .unwrap()
    };
    let first = sub(&s.device, cs.as_bytes(), addr_a.clone(), "same-id", "one");
    let second = sub(&s.device, cs.as_bytes(), addr_a.clone(), "next", "two");
    for item in [first.clone(), second] {
        assert!(matches!(
            send(&mut origin, item).await,
            Outcome::EndpointQueued {
                deduplicated: false,
                ..
            }
        ));
    }
    assert!(matches!(
        send(&mut origin, first.clone()).await,
        Outcome::EndpointQueued {
            deduplicated: true,
            ..
        }
    ));
    assert!(
        matches!(send(&mut origin, sub(&s.device,cs.as_bytes(),addr_a.clone(),"same-id","changed")).await,
        Outcome::Error {code,..} if code=="invalid_argument")
    );
    assert!(
        claim(&mut pb).await.is_none(),
        "another device cannot claim"
    );
    let current = claim(&mut pa).await.unwrap();
    assert_eq!(current.submission.body, "one");
    assert!(
        claim(&mut pa).await.is_none(),
        "cannot skip a claimed FIFO head"
    );
    assert!(pb
        .call(Request::EndpointFinish {
            v: VERSION,
            id: id(),
            claim: current.claim.clone(),
            receipt: None,
            unknown: false,
        })
        .await
        .is_err());
    assert!(pb
        .call(Request::List {
            v: VERSION,
            id: id(),
            revision: None,
            watch: false,
        })
        .await
        .is_err(), "failed endpoint finish did not retire the client");
    pb = member(&f, &b, cb.as_bytes()).await;
    // A same-origin replay is idempotent; a different origin has its own ID scope.
    assert!(matches!(
        send(
            &mut pb,
            sub(
                &b.device,
                cb.as_bytes(),
                addr_a.clone(),
                "same-id",
                "different-origin"
            )
        )
        .await,
        Outcome::EndpointQueued {
            deduplicated: false,
            ..
        }
    ));

    let mut replacement = member(&f, &a, ca.as_bytes()).await;
    let replacement_claim = claim(&mut replacement).await.unwrap().claim;
    assert_ne!(current.claim.nonce, replacement_claim.nonce);
    assert!(replacement
        .call(Request::EndpointFinish {
            v: VERSION,
            id: id(),
            claim: current.claim,
            receipt: None,
            unknown: false,
        })
        .await
        .is_err());
    assert!(replacement
        .call(Request::List {
            v: VERSION,
            id: id(),
            revision: None,
            watch: false,
        })
        .await
        .is_err(), "stale endpoint finish did not retire the client");
    replacement = member(&f, &a, ca.as_bytes()).await;
    let replacement_claim = claim(&mut replacement).await.unwrap().claim;
    let binding = first.verify(root, NOW).unwrap().binding();
    let receipt = Receipt::sign(binding, Status::Delivered, &a.device, ca.as_bytes()).unwrap();
    let mut forged = receipt.clone();
    forged.member = base64_encode(cb.as_bytes());
    assert!(replacement
        .call(Request::EndpointFinish {
            v: VERSION,
            id: id(),
            claim: replacement_claim,
            receipt: Some(forged),
            unknown: false,
        })
        .await
        .is_err());
    replacement = member(&f, &a, ca.as_bytes()).await;
    let replacement_claim = claim(&mut replacement).await.unwrap().claim;
    assert!(matches!(
        replacement
            .call(Request::EndpointFinish {
                v: VERSION,
                id: id(),
                claim: replacement_claim,
                receipt: Some(receipt),
                unknown: false,
            })
            .await
            .unwrap(),
        Outcome::EndpointFinished {}
    ));
    let next = claim(&mut replacement).await.unwrap();
    assert_eq!(next.submission.body, "two");
    assert!(matches!(
        replacement
            .call(Request::EndpointFinish {
                v: VERSION,
                id: id(),
                claim: next.claim,
                receipt: None,
                unknown: false,
            })
            .await
            .unwrap(),
        Outcome::EndpointFinished {}
    ));
    assert_eq!(
        claim(&mut replacement).await.unwrap().submission.body,
        "two"
    );

    let rotated = ad(&a);
    publish(&f, &mut replacement, &a, ca.as_bytes(), &rotated, "owner-a").await;
    assert!(claim(&mut replacement).await.is_none());
    assert!(
        matches!(send(&mut origin, sub(&s.device,cs.as_bytes(),addr_a,"stale-generation","body")).await,
        Outcome::Error{code,..} if code=="not_found")
    );
    f.clock.manual().unwrap().advance(5_001);
    assert!(matches!(
        origin
            .call(Request::EndpointStatus {
                v: VERSION,
                id: id(),
                message_id: "next".into()
            })
            .await
            .unwrap(),
        Outcome::EndpointState {
            live: false,
            receipt: None,
            unknown: false,
        }
    ));
    f.stop().await;
}

#[tokio::test]
async fn endpoint_signed_finish_after_dispatch_deadline_settles_and_advances_fifo() {
    let mut f = Fixture::start().await;
    let (owner, owner_credential) = delivery_wire::add_member(&mut f, "late-owner");
    let (sender, sender_credential) = delivery_wire::add_member(&mut f, "late-sender");
    let address = ad(&owner);
    let (mut host, mut origin) = (
        member(&f, &owner, owner_credential.as_bytes()).await,
        member(&f, &sender, sender_credential.as_bytes()).await,
    );
    publish(
        &f,
        &mut host,
        &owner,
        owner_credential.as_bytes(),
        &address,
        "late-owner",
    )
    .await;

    let root = f.mesh.authority.root_spki();
    let submission = |message_id: &str, body: &str, expires_at_ms| {
        Submission::sign(
            root,
            &sender.device,
            sender_credential.as_bytes(),
            Route {
                endpoint: address.clone(),
                message_id: message_id.into(),
                from: None,
                created_at_ms: NOW,
                expires_at_ms,
            },
            body.into(),
        )
        .unwrap()
    };
    let first = submission("late-first", "first", NOW + 1_000);
    let second = submission("late-second", "second", NOW + 5_000);
    let third = submission("late-third", "third", NOW + 10_000);
    assert!(matches!(send(&mut origin, first.clone()).await, Outcome::EndpointQueued { .. }));
    assert!(matches!(send(&mut origin, second).await, Outcome::EndpointQueued { .. }));
    assert!(matches!(send(&mut origin, third).await, Outcome::EndpointQueued { .. }));
    let item = claim(&mut host).await.unwrap();
    assert_eq!(item.submission.body, "first");
    let receipt = Receipt::sign(
        first.verify(root, NOW).unwrap().binding(),
        Status::Delivered,
        &owner.device,
        owner_credential.as_bytes(),
    )
    .unwrap();
    unpublish(
        &f,
        &mut host,
        &owner,
        owner_credential.as_bytes(),
        "late-owner",
    )
    .await;

    f.clock.manual().unwrap().advance(1_001);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert!(matches!(
        host.call(Request::EndpointFinish {
            v: VERSION,
            id: id(),
            claim: item.claim,
            receipt: Some(receipt),
            unknown: false,
        })
        .await
        .unwrap(),
        Outcome::EndpointFinished {}
    ));
    publish(
        &f,
        &mut host,
        &owner,
        owner_credential.as_bytes(),
        &address,
        "late-owner",
    )
    .await;
    let second = claim(&mut host).await.unwrap();
    assert_eq!(second.submission.body, "second");
    unpublish(
        &f,
        &mut host,
        &owner,
        owner_credential.as_bytes(),
        "late-owner",
    )
    .await;
    f.clock.manual().unwrap().advance(4_000);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert!(matches!(
        host.call(Request::EndpointFinish {
            v: VERSION,
            id: id(),
            claim: second.claim,
            receipt: None,
            unknown: true,
        })
        .await
        .unwrap(),
        Outcome::EndpointFinished {}
    ));
    assert!(matches!(
        origin
            .call(Request::EndpointStatus {
                v: VERSION,
                id: id(),
                message_id: "late-second".into(),
            })
            .await
            .unwrap(),
        Outcome::EndpointState {
            live: false,
            receipt: None,
            unknown: true,
        }
    ));
    publish(
        &f,
        &mut host,
        &owner,
        owner_credential.as_bytes(),
        &address,
        "late-owner",
    )
    .await;
    assert_eq!(claim(&mut host).await.unwrap().submission.body, "third");
    assert!(matches!(
        origin
            .call(Request::EndpointStatus {
                v: VERSION,
                id: id(),
                message_id: "late-first".into(),
            })
            .await
            .unwrap(),
        Outcome::EndpointState {
            live: false,
            receipt: Some(_),
            unknown: false,
        }
    ));
    f.stop().await;
}
