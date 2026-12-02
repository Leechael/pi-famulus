use super::*;
use crate::relay::{
    fixture_client::{Client, ValidatedDelivery},
    fixture_send::{Routing, Submission},
    manifest::{Publisher, Row},
    wire::{Outcome, Push, Request, VERSION},
};

const TARGET: &str = "pi/target";
const BYTES: &[u8] = b"\xe2\xe8\x02\xff";

fn request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

async fn publish(fixture: &Fixture, recipient: &mut Client) {
    let member = fixture.mesh.credential.as_bytes();
    let manifest = Publisher {
        state: &fixture.temp.0.join("mesh"),
        root: fixture.mesh.authority.root_spki(),
        device: &fixture.mesh.device,
        credential: member,
    }
    .publish(
        NOW,
        NOW + 20_000,
        vec![Row {
            id: TARGET.into(),
            name: None,
            harness: "pi".into(),
            cwd: None,
        }],
        None,
    )
    .unwrap();
    assert!(matches!(
        recipient.call(Request::Snapshot { v: VERSION, id: request_id(), member: base64_encode(member), manifest: base64_encode(&manifest) }).await.unwrap(),
        Outcome::Snapshot { applied, conflicts } if applied == [TARGET] && conflicts.is_empty()
    ));
}

#[tokio::test]
async fn relay_delivery_recipient_receipts_and_sender_backfill() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start().await;
        let invite = fixture
            .mesh
            .authority
            .create_invite(NOW, VALIDITY, vec![])
            .unwrap();
        let sender = join_local(
            &fixture.temp.0.join("sender"),
            invite.expose_secret(),
            "sender",
            NOW,
        )
        .unwrap();
        let member = fixture
            .mesh
            .authority
            .admit_first(
                sender.credential.as_bytes(),
                sender.device.spki(),
                NOW,
                VALIDITY,
            )
            .unwrap();
        let root = fixture.mesh.authority.root_spki();
        let mut tx = Client::connect(
            fixture.addr,
            fixture.pin,
            root,
            &sender.device,
            member.as_bytes(),
        )
        .await
        .unwrap();
        let mut rx = Client::connect(
            fixture.addr,
            fixture.pin,
            root,
            &fixture.mesh.device,
            fixture.mesh.credential.as_bytes(),
        )
        .await
        .unwrap();
        publish(&fixture, &mut rx).await;
        let submission = Submission::sign(
            root,
            &sender.device,
            member.as_bytes(),
            Routing {
                message_id: "one".into(),
                expected_recipient_device_id: fixture.device(),
                to_session: TARGET.into(),
                from_session: None,
                reply_to: None,
                from_mode: "prompting".into(),
                created_at_ms: NOW,
                expires_at_ms: NOW + 10_000,
            },
            BYTES,
        )
        .unwrap();
        let opaque = crate::relay::manifest::strict_base64(&submission.opaque).unwrap();
        assert!(matches!(
            tx.call(Request::Send {
                v: VERSION,
                id: request_id(),
                submission
            })
            .await
            .unwrap(),
            Outcome::Accepted { .. }
        ));
        let Push::Deliver(delivery) = timeout(Duration::from_millis(500), rx.next_push())
            .await
            .expect("recipient did not get a delivery")
            .unwrap();
        let delivery =
            ValidatedDelivery::verify(delivery, root, &fixture.mesh.device, TARGET, NOW).unwrap();
        assert_eq!(delivery.routing.message_id, "one");
        assert_eq!(delivery.origin, identity::fingerprint(sender.device.spki()));
        assert_eq!(delivery.member, member.as_bytes());
        assert_eq!(delivery.dispatch_deadline_ms, NOW + 10_000);
        assert_eq!(delivery.fixture_bytes, BYTES);
        assert_eq!(delivery.opaque, opaque);
        fixture.stop().await;
    })
    .await
    .unwrap();
}
