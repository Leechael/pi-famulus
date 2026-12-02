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
    let Outcome::List { manifests } = origin
        .call(Request::List {
            v: VERSION,
            id: id(),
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
    assert!(
        matches!(pb.call(Request::EndpointFinish {v:VERSION,id:id(),claim:current.claim.clone(),receipt:None,unknown:false}).await.unwrap(),
        Outcome::Error {code,..} if code=="not_found")
    );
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
    assert!(
        matches!(replacement.call(Request::EndpointFinish{v:VERSION,id:id(),claim:current.claim,receipt:None,unknown:false})
        .await.unwrap(), Outcome::Error {code,..} if code=="not_found")
    );
    let binding = first.verify(root, NOW).unwrap().binding();
    let receipt = Receipt::sign(binding, Status::Delivered, &a.device, ca.as_bytes()).unwrap();
    let mut forged = receipt.clone();
    forged.member = base64_encode(cb.as_bytes());
    assert!(
        matches!(replacement.call(Request::EndpointFinish{v:VERSION,id:id(),claim:replacement_claim.clone(),receipt:Some(forged),unknown:false})
        .await.unwrap(), Outcome::Error{code,..} if code=="invalid_argument")
    );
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
