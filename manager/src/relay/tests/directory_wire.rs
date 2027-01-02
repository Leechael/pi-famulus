use super::*;
use crate::relay::{
    directory::Directory,
    client::Client,
    submission::{Routing, Submission},
    manifest::{Publisher, Row},
    wire::{Listed, Outcome, Request, VERSION},
};

const TARGET: &str = "pi/target";
const OTHER: &str = "pi/other";
const MSG: &str = "business-1";
// Opaque fixture; there is no cleartext body field or runtime codec.
const CIPHERTEXT: &[u8] =
    b"\xe8\x61\x7c\x84\x22\x9a\x92\x11\xc2\xaa\xd1\x0c\x06\x7b\xf5\xa9\x98\x81\xa5\xd9";

fn row(id: &str) -> Row {
    Row {
        id: id.into(),
        name: None,
        harness: "pi".into(),
        cwd: None,
        plaintext: None,
        endpoint: None,
    }
}
fn snapshot(id: &str, member: &[u8], signed: &[u8]) -> Request {
    Request::Snapshot {
        v: VERSION,
        id: id.into(),
        member: base64_encode(member),
        manifest: base64_encode(signed),
    }
}
async fn list(client: &mut Client) -> Vec<Listed> {
    let Outcome::List { manifests, .. } = client
        .call(Request::List {
            v: VERSION,
            id: uuid::Uuid::new_v4().to_string(),
            revision: None,
            watch: false,
        })
        .await
        .unwrap()
    else {
        panic!("expected list")
    };
    manifests
}
fn error(reply: Outcome, expected: &str, text: &str) {
    let Outcome::Error { code, message } = reply else {
        panic!("expected error")
    };
    assert_eq!((code.as_str(), message.as_str()), (expected, text));
}

#[tokio::test]
async fn relay_directory_wire_commits_only_the_verified_pinned_target() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start().await;
        let sender_dir = fixture.temp.0.join("sender");
        let invite = fixture.mesh.authority.create_invite(NOW, VALIDITY, vec![]).unwrap();
        let sender = join_local(&sender_dir, invite.expose_secret(), "sender", NOW).unwrap();
        let sender_member = fixture.mesh.authority.admit_first(sender.credential.as_bytes(), sender.device.spki(), NOW, VALIDITY).unwrap();
        let root = fixture.mesh.authority.root_spki().to_vec();
        let recipient = &fixture.mesh.device;
        let member = fixture.mesh.credential.as_bytes();
        let recipient_id = fixture.device();
        let sender_id = identity::fingerprint(sender.device.spki());
        let mut a = Client::connect(fixture.addr, fixture.pin, &root, recipient, member).await.unwrap();
        let mut b = Client::connect(fixture.addr, fixture.pin, &root, &sender.device, sender_member.as_bytes()).await.unwrap();
        let signed = Publisher { state: &fixture.temp.0.join("mesh"), root: &root, device: recipient, credential: member }
            .publish(NOW, NOW + 20_000, vec![row(TARGET)], Some([1; 32])).unwrap();
        // A valid proof from another actual Member cannot be published on B's TLS lease.
        error(b.call(snapshot("wrong-lease", member, &signed)).await.unwrap(), "invalid_argument", "invalid snapshot request");
        assert!(list(&mut b).await.is_empty());
        let result = a.call(snapshot("publish", member, &signed)).await.unwrap();
        assert!(matches!(result, Outcome::Snapshot { applied, conflicts } if applied == [TARGET] && conflicts.is_empty()));
        let mut directory = Directory::open(&root, &sender_dir, vec![member.to_vec()]).unwrap();
        directory.refresh(list(&mut b).await, NOW).unwrap();
        let target = directory.resolve("pi/target@machine", NOW).unwrap();
        assert_eq!(target.device(), recipient_id);
        let routing = Routing {
            message_id: MSG.into(), expected_recipient_device_id: target.device().into(),
            to_session: target.session().into(), from_session: None, reply_to: None,
            from_mode: "prompting".into(), created_at_ms: NOW, expires_at_ms: NOW + 10_000,
        };
        let accepted = b.send(&root, &sender.device, sender_member.as_bytes(), &target, routing.clone(), CIPHERTEXT).await.unwrap();
        assert!(matches!(accepted, Outcome::Accepted { message_id, status, deduplicated: false } if message_id == MSG && status == "accepted"));
        // Observe the committed Store row immediately after the ACK, with the opaque signed envelope intact.
        let db = rusqlite::Connection::open(&fixture.db).unwrap();
        let record = db.query_row(
            "SELECT to_device_id, origin_device_id, to_session_id, sender_credential, signed_created_at_ms, signed_expires_at_ms, payload FROM messages WHERE message_id = ?1",
            [MSG], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Vec<u8>>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?, r.get::<_, Vec<u8>>(6)?)),
        ).unwrap();
        assert_eq!(record, (recipient_id.clone(), sender_id, TARGET.into(), sender_member.as_bytes().to_vec(), NOW as i64, NOW as i64 + 10_000, crate::relay::manifest::strict_base64(&Submission::sign(&root, &sender.device, sender_member.as_bytes(), routing.clone(), CIPHERTEXT).unwrap().opaque).unwrap()));
        let retry = b.send(&root, &sender.device, sender_member.as_bytes(), &target, routing.clone(), CIPHERTEXT).await.unwrap();
        assert!(matches!(retry, Outcome::Accepted { message_id, deduplicated: true, .. } if message_id == MSG));
        error(b.send(&root, &sender.device, sender_member.as_bytes(), &target, routing.clone(), &CIPHERTEXT[1..]).await.unwrap(), "invalid_argument", "invalid message request");

        let b_manifest = Publisher { state: &sender_dir, root: &root, device: &sender.device, credential: sender_member.as_bytes() }
            .publish(NOW, NOW + 20_000, vec![row(TARGET), row(OTHER)], Some([2; 32])).unwrap();
        let result = b.call(snapshot("other", sender_member.as_bytes(), &b_manifest)).await.unwrap();
        assert!(matches!(result, Outcome::Snapshot { applied, conflicts } if applied == [OTHER] && conflicts == [TARGET]));
        let b_sign = |routing| Request::Send { v: VERSION, id: uuid::Uuid::new_v4().to_string(),
            submission: Submission::sign(&root, &sender.device, sender_member.as_bytes(), routing, CIPHERTEXT).unwrap() };
        // B can sign a different row with its own placeholder, but the Store
        // still checks owner and pins the independently expected device A.
        let redirect = Routing { message_id: "redirect".into(), to_session: OTHER.into(), ..routing.clone() };
        error(b.call(b_sign(redirect)).await.unwrap(), "not_found", "unknown session");
        let mismatch = Routing { message_id: "sender-mismatch".into(), ..routing.clone() };
        error(a.call(b_sign(mismatch)).await.unwrap(), "invalid_argument", "invalid message request");
        let too_long = Routing { message_id: "lifetime".into(), expires_at_ms: u64::MAX, ..routing.clone() };
        error(b.call(b_sign(too_long)).await.unwrap(), "invalid_argument", "invalid message request");
        fixture.clock.manual().unwrap().advance(20_000);
        assert!(list(&mut b).await.is_empty());
        let expired_manifest = Routing { message_id: "expired-manifest".into(), created_at_ms: NOW + 20_000, expires_at_ms: NOW + 25_000, ..routing };
        error(b.call(b_sign(expired_manifest)).await.unwrap(), "not_found", "unknown session");
        assert_eq!(db.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        fixture.stop().await;
    }).await.unwrap();
}
