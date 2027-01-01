use super::*;
use crate::intercom::mesh::identity::{CredentialBytes, JoinedMesh};
use crate::relay::{
    client::{Client, ValidatedDelivery},
    submission::{Routing, Submission},
    manifest::{self, Publisher, Row},
    store::recipient_receipt::{Binding, Status},
    wire::{Authority, Outcome, Push, Request, VERSION},
};

const TARGET: &str = "pi/target";
const SOURCE: &str = "pi/source";
const BYTES: &[u8] = b"\xe2\xe8\x02\xff";
const NO_PUSH: Duration = Duration::from_millis(575);

fn request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub(crate) fn add_member(fixture: &mut Fixture, name: &str) -> (JoinedMesh, CredentialBytes) {
    let invite = fixture
        .mesh
        .authority
        .create_invite(NOW, VALIDITY, vec![])
        .unwrap();
    let joined = join_local(
        &fixture.temp.0.join(name),
        invite.expose_secret(),
        name,
        NOW,
    )
    .unwrap();
    let member = fixture
        .mesh
        .authority
        .admit_first(
            joined.credential.as_bytes(),
            joined.device.spki(),
            NOW,
            VALIDITY,
        )
        .unwrap();
    (joined, member)
}

async fn connect(fixture: &Fixture, device: &DeviceIdentity, member: &[u8]) -> Client {
    Client::connect(
        fixture.addr,
        fixture.pin,
        fixture.mesh.authority.root_spki(),
        device,
        member,
    )
    .await
    .unwrap()
}

async fn publish(client: &mut Client, publisher: Publisher<'_>, session: &str) {
    let manifest = publisher
        .publish(
            NOW,
            NOW + 20_000,
            vec![Row {
                id: session.into(),
                name: None,
                harness: "pi".into(),
                cwd: None,
                plaintext: None,
                endpoint: None,
            }],
            None,
        )
        .unwrap();
    assert!(matches!(
        client.call(Request::Snapshot { v: VERSION, id: request_id(), member: base64_encode(publisher.credential), manifest: base64_encode(&manifest) }).await.unwrap(),
        Outcome::Snapshot { applied, conflicts } if applied == [session] && conflicts.is_empty()
    ));
}

async fn submit(
    fixture: &Fixture,
    tx: &mut Client,
    sender: &DeviceIdentity,
    member: &[u8],
    message_id: &str,
) -> (Binding, Vec<u8>) {
    let routing = Routing {
        message_id: message_id.into(),
        expected_recipient_device_id: fixture.device(),
        to_session: TARGET.into(),
        from_session: Some(SOURCE.into()),
        reply_to: Some(SOURCE.into()),
        from_mode: "prompting".into(),
        created_at_ms: NOW + 1,
        expires_at_ms: NOW + VALIDITY + 1,
    };
    let submission = Submission::sign(
        fixture.mesh.authority.root_spki(),
        sender,
        member,
        routing,
        BYTES,
    )
    .unwrap();
    let opaque = manifest::strict_base64(&submission.opaque).unwrap();
    let binding = Binding {
        root: fixture.root(),
        origin_device_id: identity::fingerprint(sender.spki()),
        recipient_device_id: fixture.device(),
        to_session: TARGET.into(),
        message_id: message_id.into(),
        envelope_commitment: manifest::digest(&opaque),
    };
    let reply = tx
        .call(Request::Send {
            v: VERSION,
            id: request_id(),
            submission,
        })
        .await
        .unwrap();
    assert!(
        matches!(reply, Outcome::Accepted { message_id: id, deduplicated: false, .. } if id == message_id)
    );
    (binding, opaque)
}

async fn delivery(fixture: &Fixture, rx: &mut Client) -> ValidatedDelivery {
    let Push::Deliver(delivery) = rx.next_push().await.unwrap() else {
        panic!("expected delivery")
    };
    ValidatedDelivery::verify(
        delivery,
        fixture.mesh.authority.root_spki(),
        &fixture.mesh.device,
        TARGET,
        NOW,
    )
    .unwrap()
}

fn receipt(binding: &Binding, status: &str, proof: &[u8]) -> Request {
    Request::Receipt {
        v: VERSION,
        id: request_id(),
        origin_device_id: binding.origin_device_id.clone(),
        message_id: binding.message_id.clone(),
        status: status.into(),
        proof: base64_encode(proof),
    }
}

async fn acknowledge(
    rx: &mut Client,
    binding: &Binding,
    key: &DeviceIdentity,
    status: Status,
) -> Vec<u8> {
    let proof = binding.sign(key, status).unwrap();
    let reply = rx
        .call(receipt(binding, status.as_str(), &proof))
        .await
        .unwrap();
    assert!(
        matches!(reply, Outcome::ReceiptAck { message_id, status: got } if message_id == binding.message_id && got == status.as_str())
    );
    proof
}

async fn expect_receipt(
    tx: &mut Client,
    binding: &Binding,
    recipient: &DeviceIdentity,
    status: Status,
    exact: &[u8],
) {
    let Push::Receipt(push) = tx.next_push().await.unwrap() else {
        panic!("expected receipt push")
    };
    assert_eq!(push.authority, Authority::Recipient);
    assert_eq!(push.status, status.as_str());
    assert_eq!(push.message_id, binding.message_id);
    let signed = manifest::strict_base64(&push.proof.unwrap()).unwrap();
    assert_eq!(
        binding
            .verify(recipient.spki(), &push.status, &signed)
            .unwrap(),
        status
    );
    assert_eq!(signed, exact);
}

pub(crate) async fn publish_pair(
    fixture: &Fixture,
    tx: &mut Client,
    rx: &mut Client,
    sender: &DeviceIdentity,
    sender_member: &[u8],
) {
    let root = fixture.mesh.authority.root_spki();
    publish(
        tx,
        Publisher {
            state: &fixture.temp.0.join("sender"),
            root,
            device: sender,
            credential: sender_member,
        },
        SOURCE,
    )
    .await;
    publish(
        rx,
        Publisher {
            state: &fixture.temp.0.join("mesh"),
            root,
            device: &fixture.mesh.device,
            credential: fixture.mesh.credential.as_bytes(),
        },
        TARGET,
    )
    .await;
}

#[tokio::test]
async fn relay_delivery_recipient_receipts_and_sender_backfill() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start().await;
        let (sender, member) = add_member(&mut fixture, "sender");
        let renewed = fixture
            .mesh
            .authority
            .issue_for(fixture.mesh.device.spki(), NOW, 2 * VALIDITY)
            .unwrap();
        let root = fixture.mesh.authority.root_spki();
        let recipient = &fixture.mesh.device;
        let mut tx = connect(&fixture, &sender.device, member.as_bytes()).await;
        let mut rx = connect(&fixture, recipient, fixture.mesh.credential.as_bytes()).await;
        publish_pair(
            &fixture,
            &mut tx,
            &mut rx,
            &sender.device,
            member.as_bytes(),
        )
        .await;

        let (expected, opaque) =
            submit(&fixture, &mut tx, &sender.device, member.as_bytes(), "one").await;
        let received = delivery(&fixture, &mut rx).await;
        assert_eq!(received.binding(root).message_id, "one");
        assert_eq!(received.origin, expected.origin_device_id);
        assert_eq!(received.member, member.as_bytes());
        assert_eq!(received.routing.created_at_ms, NOW + 1);
        assert_eq!(received.routing.expires_at_ms, NOW + VALIDITY + 1);
        assert_eq!(received.dispatch_deadline_ms, NOW + VALIDITY);
        assert_eq!(received.fixture_bytes, BYTES);
        assert_eq!(received.opaque, opaque);
        let delivered = acknowledge(
            &mut rx,
            &received.binding(root),
            recipient,
            Status::Delivered,
        )
        .await;
        let read = acknowledge(&mut rx, &received.binding(root), recipient, Status::Read).await;
        expect_receipt(&mut tx, &expected, recipient, Status::Delivered, &delivered).await;
        expect_receipt(&mut tx, &expected, recipient, Status::Read, &read).await;
        assert!(
            timeout(NO_PUSH, rx.next_push()).await.is_err(),
            "duplicate delivery on same lease"
        );

        let (expected_refused, _) = submit(
            &fixture,
            &mut tx,
            &sender.device,
            member.as_bytes(),
            "refused",
        )
        .await;
        let refused_delivery = delivery(&fixture, &mut rx).await;
        let refused = acknowledge(
            &mut rx,
            &refused_delivery.binding(root),
            recipient,
            Status::Refused,
        )
        .await;
        expect_receipt(
            &mut tx,
            &expected_refused,
            recipient,
            Status::Refused,
            &refused,
        )
        .await;

        let (expected, _) = submit(
            &fixture,
            &mut tx,
            &sender.device,
            member.as_bytes(),
            "offline",
        )
        .await;
        let received = delivery(&fixture, &mut rx).await;
        drop(tx);
        while fixture.events.recv().await != Some(Phase::ConnectionEnded) {}
        // The exact same sealed-to key may acknowledge on a renewed Member
        // lease even without a fresh manifest or a visible directory row.
        let mut rx = connect(&fixture, recipient, renewed.as_bytes()).await;
        let proof = acknowledge(
            &mut rx,
            &received.binding(root),
            recipient,
            Status::Delivered,
        )
        .await;
        let mut tx = connect(&fixture, &sender.device, member.as_bytes()).await;
        expect_receipt(&mut tx, &expected, recipient, Status::Delivered, &proof).await;
        assert!(
            timeout(NO_PUSH, tx.next_push()).await.is_err(),
            "unexpected older or duplicate receipt"
        );
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cancelled_relay_call_poison_closes_the_sequential_client() {
    timeout(TEST_LIMIT, async {
        let fixture = Fixture::start().await;
        let mut client = connect(
            &fixture,
            &fixture.mesh.device,
            fixture.mesh.credential.as_bytes(),
        )
        .await;
        let publisher = Publisher {
            state: &fixture.temp.0.join("mesh"),
            root: fixture.mesh.authority.root_spki(),
            device: &fixture.mesh.device,
            credential: fixture.mesh.credential.as_bytes(),
        };
        let manifest = publisher
            .publish(NOW, NOW + 20_000, Vec::new(), None)
            .unwrap();
        let request = Request::Snapshot {
            v: VERSION,
            id: request_id(),
            member: base64_encode(fixture.mesh.credential.as_bytes()),
            manifest: base64_encode(&manifest),
        };
        let (arrived, release) = fixture.request_gate.arm();
        {
            let mut call = Box::pin(client.call(request));
            tokio::select! {
                _ = &mut call => panic!("gated call unexpectedly completed"),
                result = arrived => result.unwrap(),
            }
        }
        assert!(
            matches!(
                timeout(
                    Duration::from_millis(75),
                    client.call(Request::List {
                        v: VERSION,
                        id: request_id(),
                        revision: None,
                        watch: false,
                    }),
                )
                .await,
                Ok(Err(_))
            ),
            "cancelled call allowed another request onto the sequential stream"
        );
        drop(client);
        drop(release);
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relay_call_buffers_more_than_four_small_pushes_before_its_reply() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start().await;
        let (sender, member) = add_member(&mut fixture, "sender");
        let mut tx = connect(&fixture, &sender.device, member.as_bytes()).await;
        let mut rx = connect(
            &fixture,
            &fixture.mesh.device,
            fixture.mesh.credential.as_bytes(),
        )
        .await;
        publish_pair(
            &fixture,
            &mut tx,
            &mut rx,
            &sender.device,
            member.as_bytes(),
        )
        .await;
        for id in ["push-1", "push-2", "push-3", "push-4", "push-5"] {
            submit(&fixture, &mut tx, &sender.device, member.as_bytes(), id).await;
        }
        tokio::time::sleep(Duration::from_millis(1_800)).await;
        assert!(matches!(
            rx.call(Request::List {
                v: VERSION,
                id: request_id(),
                revision: None,
                watch: false,
            })
            .await
            .unwrap(),
            Outcome::List { .. }
        ));
        let mut ids = Vec::new();
        for _ in 0..5 {
            let Push::Deliver(delivery) = rx.next_push().await.unwrap() else {
                panic!("expected buffered delivery")
            };
            ids.push(delivery.routing.message_id);
        }
        assert_eq!(ids, ["push-1", "push-2", "push-3", "push-4", "push-5"]);
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relay_bystander_cannot_settle_or_receive_receipt() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start().await;
        let (sender, sender_member) = add_member(&mut fixture, "sender");
        let (bystander, bystander_member) = add_member(&mut fixture, "bystander");
        let mut tx = connect(&fixture, &sender.device, sender_member.as_bytes()).await;
        let mut rx = connect(&fixture, &fixture.mesh.device, fixture.mesh.credential.as_bytes()).await;
        let mut other = connect(&fixture, &bystander.device, bystander_member.as_bytes()).await;
        publish_pair(&fixture, &mut tx, &mut rx, &sender.device, sender_member.as_bytes()).await;
        let (expected, _) = submit(&fixture, &mut tx, &sender.device, sender_member.as_bytes(), "isolated").await;
        let received = delivery(&fixture, &mut rx).await;
        let attacked = Binding { recipient_device_id: identity::fingerprint(bystander.device.spki()), ..expected.clone() };
        let wrong = attacked.sign(&bystander.device, Status::Delivered).unwrap();
        assert!(matches!(other.call(receipt(&attacked, "delivered", &wrong)).await.unwrap(), Outcome::Error { code, message } if code == "not_found" && message == "unknown session"));
        assert!(matches!(rx.call(receipt(&expected, "delivered", &wrong)).await.unwrap(), Outcome::Error { code, message } if code == "invalid_argument" && message == "invalid receipt"));
        let correct = received.binding(fixture.mesh.authority.root_spki());
        let signed = correct.sign(&fixture.mesh.device, Status::Delivered).unwrap();
        let wrong_target = Binding { to_session: SOURCE.into(), ..correct.clone() };
        let signed_wrong_target = wrong_target.sign(&fixture.mesh.device, Status::Delivered).unwrap();
        for (status, signed) in [("expired", &signed), ("delivered", &signed_wrong_target)] {
            assert!(matches!(rx.call(receipt(&correct, status, signed)).await.unwrap(), Outcome::Error { code, message } if code == "invalid_argument" && message == "invalid receipt"));
        }
        // An offline/reconnecting origin must not recover the rejected proof.
        drop(tx);
        while fixture.events.recv().await != Some(Phase::ConnectionEnded) {}
        let mut tx = connect(&fixture, &sender.device, sender_member.as_bytes()).await;
        assert!(timeout(NO_PUSH, tx.next_push()).await.is_err(), "invalid proof was pushed/backfilled");
        let proof = acknowledge(&mut rx, &correct, &fixture.mesh.device, Status::Delivered).await;
        expect_receipt(&mut tx, &expected, &fixture.mesh.device, Status::Delivered, &proof).await;
        assert!(timeout(NO_PUSH, other.next_push()).await.is_err(), "bystander got another origin's receipt");
        fixture.stop().await;
    }).await.unwrap();
}
