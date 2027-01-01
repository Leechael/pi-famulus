//! The v2 wire protocol between relay and clients, and next to JSON clients.
use super::*;
use crate::intercom::mesh::handshake::JSON_ONLY;
use crate::intercom::mesh::identity::{CredentialBytes, DeviceIdentity, JoinedMesh};
use crate::relay::client::Client;
use crate::relay::manifest::{self, Publisher, Row};
use crate::relay::store::recipient_receipt::{Binding, Status};
use crate::relay::submission::{Routing, Submission};
use crate::relay::wire::{Outcome, Push, Request, VERSION};

use tokio_tungstenite::tungstenite::Message;

const TARGET: &str = "pi/target";
const SOURCE: &str = "pi/source";

fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

async fn dial(
    fixture: &Fixture,
    addr: std::net::SocketAddr,
    proxy: bool,
    json: bool,
    device: &DeviceIdentity,
    credential: &[u8],
) -> Client {
    let root = fixture.mesh.authority.root_spki();
    let connect = async {
        if proxy {
            let host = addr.to_string();
            Client::dial_proxy_plain(addr, fixture.pin, root, device, credential, &host)
                .await
                .unwrap()
        } else {
            Client::connect(addr, fixture.pin, root, device, credential)
                .await
                .unwrap()
        }
    };
    let client = if json {
        JSON_ONLY.scope((), connect).await
    } else {
        connect.await
    };
    assert_eq!(client.speaks_wire2(), !json);
    client
}

async fn publish(
    fixture: &Fixture,
    client: &mut Client,
    dir: &str,
    device: &DeviceIdentity,
    credential: &[u8],
    session: &str,
) {
    let manifest = Publisher {
        state: &fixture.temp.0.join(dir),
        root: fixture.mesh.authority.root_spki(),
        device,
        credential,
    }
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
    let reply = client
        .call(Request::Snapshot {
            v: VERSION,
            id: id(),
            member: base64_encode(credential),
            manifest: base64_encode(&manifest),
        })
        .await
        .unwrap();
    assert!(matches!(reply, Outcome::Snapshot { .. }));
}

struct Ends {
    fixture: Fixture,
    sender: JoinedMesh,
    member: CredentialBytes,
    tx: Client,
}

impl Ends {
    async fn start(proxy: bool, json_sender: bool) -> Self {
        let mut fixture = if proxy {
            Fixture::start_proxy().await
        } else {
            let (temp, mesh) = Fixture::mesh();
            let root = mesh.authority.root_spki().to_vec();
            let mut tenants = crate::relay::policy::EnrolledTenants::default();
            tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
            let policy = crate::relay::policy::RelayPolicy::new(
                crate::relay::policy::MemberAuthenticator,
                crate::relay::policy::InNetwork,
                tenants,
            );
            Fixture::start_with(temp, mesh, vec![root], policy).await
        };
        let (sender, member) = super::delivery_wire::add_member(&mut fixture, "sender");
        let mut tx = dial(
            &fixture,
            fixture.addr,
            proxy,
            json_sender,
            &sender.device,
            member.as_bytes(),
        )
        .await;
        publish(&fixture, &mut tx, "sender", &sender.device, member.as_bytes(), SOURCE).await;
        Self {
            fixture,
            sender,
            member,
            tx,
        }
    }

    async fn recipient(&self, addr: std::net::SocketAddr, proxy: bool, json: bool) -> Client {
        let mesh = &self.fixture.mesh;
        let credential = mesh.credential.as_bytes();
        let mut rx = dial(&self.fixture, addr, proxy, json, &mesh.device, credential).await;
        publish(&self.fixture, &mut rx, "mesh", &mesh.device, credential, TARGET).await;
        rx
    }

    /// Submits `body`; returns the signed bytes as sent and the receipt
    /// binding of the message.
    async fn send(&mut self, body: &[u8]) -> (String, Binding) {
        let routing = Routing {
            message_id: "wire-1".into(),
            expected_recipient_device_id: self.fixture.device(),
            to_session: TARGET.into(),
            from_session: Some(SOURCE.into()),
            reply_to: Some(SOURCE.into()),
            from_mode: "prompting".into(),
            created_at_ms: NOW + 1,
            expires_at_ms: NOW + VALIDITY + 1,
        };
        let submission = Submission::sign(
            self.fixture.mesh.authority.root_spki(),
            &self.sender.device,
            self.member.as_bytes(),
            routing,
            body,
        )
        .unwrap();
        let opaque = submission.opaque.clone();
        let binding = Binding {
            root: self.fixture.root(),
            origin_device_id: identity::fingerprint(self.sender.device.spki()),
            recipient_device_id: self.fixture.device(),
            to_session: TARGET.into(),
            message_id: "wire-1".into(),
            envelope_commitment: manifest::digest(&manifest::strict_base64(&opaque).unwrap()),
        };
        let reply = self
            .tx
            .call(Request::Send {
                v: VERSION,
                id: id(),
                submission,
            })
            .await
            .unwrap();
        assert!(matches!(reply, Outcome::Accepted { .. }));
        (opaque, binding)
    }
}

/// Old and new clients on either side, over both WebSocket listeners: the
/// recipient gets the signed bytes unchanged, once, and the sender the receipt.
#[tokio::test]
async fn old_and_new_clients_exchange_a_large_message_and_its_receipt() {
    for proxy in [false, true] {
        for (json_sender, json_recipient) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let case = format!("proxy {proxy}, json {json_sender}/{json_recipient}");
            timeout(TEST_LIMIT, async {
                let mut ends = Ends::start(proxy, json_sender).await;
                let mut rx = ends.recipient(ends.fixture.addr, proxy, json_recipient).await;
                let (opaque, binding) = ends.send(&vec![7; 48 * 1024]).await;
                let Push::Deliver(delivery) = rx.next_push().await.unwrap() else {
                    panic!("expected delivery: {case}");
                };
                assert!(delivery.opaque == opaque, "{case}");
                let proof = binding
                    .sign(&ends.fixture.mesh.device, Status::Delivered)
                    .unwrap();
                let ack = rx
                    .call(Request::Receipt {
                        v: VERSION,
                        id: id(),
                        origin_device_id: binding.origin_device_id.clone(),
                        message_id: binding.message_id.clone(),
                        status: Status::Delivered.as_str().into(),
                        proof: base64_encode(&proof),
                    })
                    .await
                    .unwrap();
                assert!(matches!(ack, Outcome::ReceiptAck { .. }), "{case}");
                let Push::Receipt(receipt) = ends.tx.next_push().await.unwrap() else {
                    panic!("expected receipt: {case}");
                };
                assert_eq!(receipt.message_id, "wire-1", "{case}");
                let again = timeout(Duration::from_millis(300), rx.next_push()).await;
                assert!(again.is_err(), "delivered twice: {case}");
                ends.fixture.stop().await;
            })
            .await
            .unwrap_or_else(|_| panic!("timed out: {case}"));
        }
    }
}

/// A connection lost while a delivery is arriving leaves the message for the
/// next one.
#[tokio::test]
async fn a_delivery_cut_between_chunks_is_made_again() {
    timeout(TEST_LIMIT, async {
        let mut ends = Ends::start(false, false).await;
        let slow = crate::intercom::weak_link::start(ends.fixture.addr, Duration::ZERO, 150 * 1024).await;
        let mut rx = ends.recipient(slow.addr, false, false).await;
        let (opaque, _) = ends.send(&vec![7; 256 * 1024]).await;
        let read = rx.inbound();
        let some = read.load(std::sync::atomic::Ordering::Relaxed) + 64 * 1024;
        tokio::select! {
            _ = rx.next_push() => panic!("the delivery was over before the cut"),
            _ = async {
                while read.load(std::sync::atomic::Ordering::Relaxed) < some {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
        // Chunks have arrived, and not all of them.
        let held = rx.held();
        assert!((crate::wire::CHUNK..256 * 1024).contains(&held), "{held}");
        drop(rx);
        let mut rx = ends.recipient(ends.fixture.addr, false, false).await;
        let Push::Deliver(delivery) = rx.next_push().await.unwrap() else {
            panic!("expected delivery");
        };
        assert!(delivery.opaque == opaque);
        ends.fixture.stop().await;
    })
    .await
    .unwrap();
}

/// A way to `upstream` that takes the echo of the v2 header out of the answer
/// to the upgrade, as a proxy may.
async fn dropping_the_echo(upstream: std::net::SocketAddr) -> std::net::SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut near, _)) = listener.accept().await {
            let mut far = tokio::net::TcpStream::connect(upstream).await.unwrap();
            tokio::spawn(async move {
                let (mut near_read, mut near_write) = near.split();
                let (mut far_read, mut far_write) = far.split();
                let answers = async {
                    let mut head = Vec::new();
                    let mut buffer = [0; 4096];
                    while !head.windows(4).any(|it| it == b"\r\n\r\n") {
                        match far_read.read(&mut buffer).await {
                            Ok(read @ 1..) => head.extend_from_slice(&buffer[..read]),
                            _ => return,
                        }
                    }
                    let name = b"x-famulus-wire:";
                    let at = head
                        .windows(name.len())
                        .position(|it| it.eq_ignore_ascii_case(name))
                        .expect("the relay echoed the header");
                    let length = head[at..].windows(2).position(|it| it == b"\r\n").unwrap();
                    head.drain(at..at + length + 2);
                    if near_write.write_all(&head).await.is_ok() {
                        let _ = tokio::io::copy(&mut far_read, &mut near_write).await;
                    }
                };
                tokio::select! {
                    _ = tokio::io::copy(&mut near_read, &mut far_write) => {}
                    _ = answers => {}
                }
            });
        }
    });
    addr
}

/// The relay was asked for v2 and said yes; the client never heard it.
#[tokio::test]
async fn a_client_that_lost_the_echo_is_served_in_json() {
    timeout(TEST_LIMIT, async {
        let mut ends = Ends::start(true, false).await;
        let through = dropping_the_echo(ends.fixture.addr).await;
        let mesh = &ends.fixture.mesh;
        let root = mesh.authority.root_spki();
        let credential = mesh.credential.as_bytes();
        let host = through.to_string();
        let mut rx = Client::dial_proxy_plain(
            through,
            ends.fixture.pin,
            root,
            &mesh.device,
            credential,
            &host,
        )
        .await
        .unwrap();
        assert!(!rx.speaks_wire2());
        // What the manager says first on a link.
        let flow = rx.flow_update().expect("a flow request");
        assert!(matches!(rx.call(flow).await.unwrap(), Outcome::FlowAck {}));
        publish(&ends.fixture, &mut rx, "mesh", &mesh.device, credential, TARGET).await;
        let (opaque, _) = ends.send(&vec![7; 48 * 1024]).await;
        let Push::Deliver(delivery) = rx.next_push().await.unwrap() else {
            panic!("expected delivery");
        };
        assert!(delivery.opaque == opaque);
        ends.fixture.stop().await;
    })
    .await
    .unwrap();
}

/// A socket that takes a while over each message.
fn slow_socket(
    each: Duration,
) -> std::pin::Pin<Box<dyn futures_util::Sink<Message, Error = ()> + Send>> {
    Box::pin(futures_util::sink::unfold((), move |(), _: Message| async move {
        tokio::time::sleep(each).await;
        Ok(())
    }))
}

/// A frame of 1 MiB has 41 s in version 1, and no more as chunks.
#[tokio::test(start_paused = true)]
async fn the_chunks_of_a_frame_share_one_deadline() {
    let frame = || Message::Binary(vec![0; 1024 * 1024 - 64].into());
    for (each, written) in [(400, true), (4_000, false)] {
        let mut socket = slow_socket(Duration::from_millis(each));
        let started = tokio::time::Instant::now();
        let mut backlog = crate::intercom::frame::Backlog::default();
        assert_eq!(
            crate::relay::serve::write(&mut socket, &mut backlog, frame()).await,
            written
        );
        assert!(started.elapsed() <= Duration::from_secs(42), "{each}");
    }
}
