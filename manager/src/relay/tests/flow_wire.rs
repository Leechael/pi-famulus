//! Flow control over WebSocket: what a manager can take, and what the relay
//! then claims for it.
use super::*;
use crate::intercom::mesh::identity::JoinedMesh;
use crate::relay::{
    client::Client,
    manifest::{Publisher, Row},
    submission::{Routing, Submission},
    wire::{Outcome, Push, Request, VERSION},
};

const STUCK: &str = "pi/stuck";
const OTHER: &str = "pi/other";
/// Longer than several of the relay's 250 ms polls.
const QUIET: Duration = Duration::from_millis(900);

fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

async fn publish(fixture: &Fixture, client: &mut Client, dir: &str, device: &DeviceIdentity, member: &[u8], sessions: &[&str]) {
    let rows = sessions
        .iter()
        .map(|id| Row {
            id: (*id).into(),
            name: None,
            harness: "pi".into(),
            cwd: None,
            plaintext: None,
            endpoint: None,
        })
        .collect();
    let manifest = Publisher {
        state: &fixture.temp.0.join(dir),
        root: fixture.mesh.authority.root_spki(),
        device,
        credential: member,
    }
    .publish(NOW, NOW + 20_000, rows, None)
    .unwrap();
    let reply = client
        .call(Request::Snapshot {
            v: VERSION,
            id: id(),
            member: base64_encode(member),
            manifest: base64_encode(&manifest),
        })
        .await
        .unwrap();
    assert!(matches!(reply, Outcome::Snapshot { .. }));
}

struct Pair {
    fixture: Fixture,
    tx: Client,
    sender: JoinedMesh,
    member: Vec<u8>,
}

impl Pair {
    async fn start() -> Self {
        let mut fixture = Fixture::start().await;
        let (sender, member) = super::delivery_wire::add_member(&mut fixture, "sender");
        let member = member.as_bytes().to_vec();
        let mut tx = Client::connect(
            fixture.addr,
            fixture.pin,
            fixture.mesh.authority.root_spki(),
            &sender.device,
            &member,
        )
        .await
        .unwrap();
        publish(&fixture, &mut tx, "sender", &sender.device, &member, &["pi/source"]).await;
        Self {
            fixture,
            tx,
            sender,
            member,
        }
    }

    async fn receiver(&self) -> Client {
        self.receiver_at(self.fixture.addr).await
    }

    async fn receiver_at(&self, addr: std::net::SocketAddr) -> Client {
        let mut rx = Client::connect(
            addr,
            self.fixture.pin,
            self.fixture.mesh.authority.root_spki(),
            &self.fixture.mesh.device,
            self.fixture.mesh.credential.as_bytes(),
        )
        .await
        .unwrap();
        publish(
            &self.fixture,
            &mut rx,
            "mesh",
            &self.fixture.mesh.device,
            self.fixture.mesh.credential.as_bytes(),
            &[STUCK, OTHER],
        )
        .await;
        rx
    }

    async fn send(&mut self, session: &str, message: &str) {
        self.send_body(session, message, b"opaque").await;
    }

    async fn send_body(&mut self, session: &str, message: &str, body: &[u8]) {
        let routing = Routing {
            message_id: message.into(),
            expected_recipient_device_id: self.fixture.device(),
            to_session: session.into(),
            from_session: Some("pi/source".into()),
            reply_to: None,
            from_mode: "prompting".into(),
            created_at_ms: NOW,
            expires_at_ms: NOW + 10_000,
        };
        let submission = Submission::sign(
            self.fixture.mesh.authority.root_spki(),
            &self.sender.device,
            &self.member,
            routing,
            body,
        )
        .unwrap();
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
    }
}

async fn flow(rx: &mut Client, paused: &[&str], deliveries: u64) -> Outcome {
    rx.call(Request::Flow {
        v: VERSION,
        id: id(),
        paused: paused.iter().map(|id| (*id).to_owned()).collect(),
        deliveries,
        bytes: 1024 * 1024,
    })
    .await
    .unwrap()
}

/// The messages that arrive until the relay has been quiet for `quiet`.
async fn arrivals(rx: &mut Client, quiet: Duration) -> Vec<String> {
    let mut got = Vec::new();
    // A cancelled read of a push leaves the client usable.
    while let Ok(push) = timeout(quiet, rx.next_push()).await {
        if let Push::Deliver(delivery) = push.unwrap() {
            got.push(delivery.routing.message_id);
        }
    }
    got
}

#[tokio::test]
async fn a_paused_session_waits_at_the_relay_and_resumes_in_order() {
    timeout(TEST_LIMIT, async {
        let mut pair = Pair::start().await;
        let mut rx = pair.receiver().await;
        assert!(matches!(
            flow(&mut rx, &[STUCK], 100).await,
            Outcome::FlowAck {}
        ));
        for (session, message) in [(STUCK, "s1"), (OTHER, "o1"), (STUCK, "s2"), (OTHER, "o2")] {
            pair.send(session, message).await;
        }
        assert_eq!(arrivals(&mut rx, QUIET).await, ["o1", "o2"]);
        flow(&mut rx, &[], 100).await;
        pair.send(STUCK, "s3").await;
        assert_eq!(arrivals(&mut rx, QUIET).await, ["s1", "s2", "s3"]);
        pair.fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn the_relay_sends_no_more_than_allowed_and_forgets_it_on_reconnect() {
    timeout(TEST_LIMIT, async {
        let mut pair = Pair::start().await;
        let mut rx = pair.receiver().await;
        flow(&mut rx, &[OTHER], 2).await;
        for message in ["s1", "s2", "s3"] {
            pair.send(STUCK, message).await;
        }
        pair.send(OTHER, "o1").await;
        assert_eq!(arrivals(&mut rx, QUIET).await, ["s1", "s2"]);
        // The limit counts from the start of the connection.
        flow(&mut rx, &[OTHER], 3).await;
        assert_eq!(arrivals(&mut rx, QUIET).await, ["s3"]);
        drop(rx);
        let mut rx = pair.receiver().await;
        // The test's time limit ends the wait if it never comes.
        loop {
            if let Push::Deliver(delivery) = rx.next_push().await.unwrap() {
                if delivery.routing.message_id == "o1" {
                    break;
                }
            }
        }
        pair.fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn more_paused_sessions_than_a_receive_may_name_are_refused() {
    timeout(TEST_LIMIT, async {
        let pair = Pair::start().await;
        let mut rx = pair.receiver().await;
        let names: Vec<_> = (0..=crate::relay::http_api::MAX_PAUSED)
            .map(|n| format!("pi/{n}"))
            .collect();
        let names: Vec<_> = names.iter().map(String::as_str).collect();
        assert!(matches!(
            flow(&mut rx, &names, 1).await,
            Outcome::Error { .. }
        ));
        pair.fixture.stop().await;
    })
    .await
    .unwrap();
}

/// Messages delivered within `time`.
async fn within(rx: &mut Client, time: Duration) -> usize {
    let mut got = 0;
    let _ = timeout(time, async {
        loop {
            if matches!(rx.next_push().await.unwrap(), Push::Deliver(_)) {
                got += 1;
            }
        }
    })
    .await;
    got
}

#[tokio::test]
async fn a_manager_that_bounds_its_deliveries_gets_several_at_a_time() {
    timeout(TEST_LIMIT, async {
        let mut pair = Pair::start().await;
        let mut rx = pair.receiver().await;
        flow(&mut rx, &[STUCK], 100).await;
        for index in 0..24 {
            pair.send(STUCK, &format!("s{index}")).await;
        }
        flow(&mut rx, &[], 100).await;
        // One per 250 ms poll would be four.
        let got = within(&mut rx, Duration::from_millis(900)).await;
        assert_eq!(got, 24);
        pair.fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_manager_without_flow_control_gets_one_at_a_time_as_before() {
    timeout(TEST_LIMIT, async {
        let mut pair = Pair::start().await;
        let mut rx = pair.receiver().await;
        for index in 0..24 {
            pair.send(STUCK, &format!("s{index}")).await;
        }
        let got = within(&mut rx, Duration::from_millis(900)).await;
        assert!(got <= 5, "{got} deliveries in under four polls");
        pair.fixture.stop().await;
    })
    .await
    .unwrap();
}

async fn allow(rx: &mut Client, deliveries: u64, bytes: u64) {
    let reply = rx
        .call(Request::Flow {
            v: VERSION,
            id: id(),
            paused: Vec::new(),
            deliveries,
            bytes,
        })
        .await
        .unwrap();
    assert!(matches!(reply, Outcome::FlowAck {}));
}

#[tokio::test]
async fn the_relay_stops_at_the_byte_limit_after_the_frame_that_passes_it() {
    timeout(TEST_LIMIT, async {
        let mut pair = Pair::start().await;
        let mut rx = pair.receiver().await;
        allow(&mut rx, 0, 0).await;
        // The first is far larger than the limit, and still goes.
        pair.send_body(STUCK, "large", &vec![7; 600 * 1024]).await;
        for index in 0..4 {
            pair.send(STUCK, &format!("small-{index}")).await;
        }
        allow(&mut rx, 100, 1024).await;
        assert_eq!(within(&mut rx, 2 * QUIET).await, 1);
        allow(&mut rx, 100, 16 * 1024 * 1024).await;
        assert_eq!(within(&mut rx, 2 * QUIET).await, 4);
        pair.fixture.stop().await;
    })
    .await
    .unwrap();
}

/// A reply is written behind what the connection was already sent.
#[tokio::test]
async fn a_reply_on_a_slow_link_does_not_wait_behind_a_long_backlog() {
    timeout(Duration::from_secs(120), async {
        let mut pair = Pair::start().await;
        let slow = crate::intercom::weak_link::start(pair.fixture.addr, Duration::ZERO, 30 * 1024).await;
        let mut rx = pair.receiver_at(slow.addr).await;
        allow(&mut rx, 0, 0).await;
        for index in 0..200 {
            pair.send_body(STUCK, &format!("queued-{index}"), &[7; 8 * 1024]).await;
        }
        // What a manager with nothing unsettled allows.
        let request = rx.flow_update().expect("no flow control");
        assert!(matches!(rx.call(request).await.unwrap(), Outcome::FlowAck {}));
        tokio::time::sleep(Duration::from_secs(3)).await;
        let started = std::time::Instant::now();
        let reply = rx
            .call(Request::List {
                v: VERSION,
                id: id(),
                revision: None,
                watch: false,
            })
            .await
            .unwrap();
        assert!(matches!(reply, Outcome::List { .. }));
        let waited = started.elapsed();
        println!("reply at 30 KiB/s waited {waited:?}");
        assert!(waited < Duration::from_secs(15), "{waited:?}");
        pair.fixture.stop().await;
    })
    .await
    .unwrap();
}
