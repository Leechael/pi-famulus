//! Customer-visible delivery and availability contracts of the HTTP v2 / OHTTP
//! transport when responses are lost, leases end, or peers misbehave.
use super::ohttp_wire::OhttpFixture;
use super::*;
use crate::relay::client::{Client, DialError};
use crate::relay::http_api;
use crate::relay::manifest::{self, Publisher, Row};
use crate::relay::ohttp::{
    bhttp, chunked,
    key_config::{KeyConfig, KeyRing},
    rfc9458,
};
use crate::relay::policy::{Action, Authorizer, InNetwork, PolicyError, Principal};
use crate::relay::serve::{Limits, Options};
use crate::relay::store::recipient_receipt::{Binding, Status};
use crate::relay::submission::{Routing, Submission};
use crate::relay::wire::{Outcome, Push, Request, VERSION};
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::CONTENT_TYPE;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request as HyperRequest, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const TARGET: &str = "pi/lifecycle-target";
const SOURCE: &str = "pi/lifecycle-source";
/// Idle receive responses stay well below this; the test payloads do not.
const LARGE: usize = 3 * 1024;
const LONG: Duration = Duration::from_secs(60);

type Body = UnsyncBoxBody<Bytes, std::io::Error>;

fn full(status: StatusCode, content_type: &str, body: Vec<u8>) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .body(
            Full::new(Bytes::from(body))
                .map_err(|never| match never {})
                .boxed_unsync(),
        )
        .unwrap()
}

/// Programmable faults on the oblivious hop between client and relay.
#[derive(Default)]
struct Faults {
    /// Non-zero: answer every request with this status without forwarding.
    status: AtomicU16,
    /// Non-zero: answer only chunked OHTTP requests with this status.
    chunked_status: AtomicU16,
    /// Non-zero: drop the next response at the point where it exceeds this size.
    lose_next_over: AtomicUsize,
    lost: AtomicUsize,
    chunked_requests: AtomicUsize,
    largest_plain_response: AtomicUsize,
}

struct Hop {
    url: String,
    faults: Arc<Faults>,
    task: JoinHandle<()>,
}

impl Drop for Hop {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Oblivious relay forwarding response bytes as they arrive.
async fn hop(origin: SocketAddr) -> Hop {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let faults = Arc::new(Faults::default());
    let client = crate::intercom::config::http_client().build().unwrap();
    let shared = faults.clone();
    let task = tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (client, faults) = (client.clone(), shared.clone());
            tokio::spawn(async move {
                let service = service_fn(move |request: HyperRequest<Incoming>| {
                    forward(client.clone(), faults.clone(), origin, request)
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(tcp), service)
                    .await;
            });
        }
    });
    Hop { url, faults, task }
}

async fn forward(
    client: reqwest::Client,
    faults: Arc<Faults>,
    origin: SocketAddr,
    request: HyperRequest<Incoming>,
) -> Result<Response<Body>, std::io::Error> {
    let kind = request.headers()[CONTENT_TYPE].to_str().unwrap().to_owned();
    let chunked = kind == http_api::CT_OHTTP_CHUNKED_REQ;
    let mut status = faults.status.load(Ordering::SeqCst);
    if chunked {
        faults.chunked_requests.fetch_add(1, Ordering::SeqCst);
        if status == 0 {
            status = faults.chunked_status.load(Ordering::SeqCst);
        }
    }
    if status != 0 {
        let status = StatusCode::from_u16(status).unwrap();
        return Ok(full(status, "text/plain", Vec::new()));
    }
    let body = request
        .into_body()
        .collect()
        .await
        .map_err(std::io::Error::other)?
        .to_bytes();
    let mut response = client
        .post(format!("http://{origin}{}", http_api::OHTTP_POST_PATH))
        .header(CONTENT_TYPE, &kind)
        .body(body)
        .send()
        .await
        .map_err(std::io::Error::other)?;
    let status = response.status();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_owned();
    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(4);
    tokio::spawn(async move {
        let mut total = 0;
        loop {
            let next = tokio::select! {
                _ = tx.closed() => return,
                next = response.chunk() => next,
            };
            let Ok(Some(bytes)) = next else { break };
            total += bytes.len();
            let limit = faults.lose_next_over.load(Ordering::SeqCst);
            if limit != 0 && total > limit {
                faults.lose_next_over.store(0, Ordering::SeqCst);
                faults.lost.fetch_add(1, Ordering::SeqCst);
                let _ = tx.send(Err(std::io::Error::other("lost response"))).await;
                return;
            }
            if tx.send(Ok(Frame::data(bytes))).await.is_err() {
                return;
            }
        }
        if !chunked {
            faults
                .largest_plain_response
                .fetch_max(total, Ordering::SeqCst);
        }
    });
    let stream =
        futures_util::stream::unfold(rx, |mut rx| async { rx.recv().await.map(|f| (f, rx)) });
    Ok(Response::builder()
        .status(status.as_u16())
        .header(CONTENT_TYPE, content_type)
        .body(StreamBody::new(stream).boxed_unsync())
        .unwrap())
}

/// Edge gateway that accepts chunked OHTTP, but buffers the origin's reply and
/// returns it with known-length Binary HTTP framing.
async fn buffering_gateway(origin: SocketAddr) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let ring = KeyRing::single(KeyConfig::generate(9));
    let client = crate::intercom::config::http_client().build().unwrap();
    let task = tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (ring, client) = (ring.clone(), client.clone());
            tokio::spawn(async move {
                let service = service_fn(move |request: HyperRequest<Incoming>| {
                    gateway_request(ring.clone(), client.clone(), origin, request)
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(tcp), service)
                    .await;
            });
        }
    });
    (url, task)
}

async fn gateway_request(
    ring: KeyRing,
    client: reqwest::Client,
    origin: SocketAddr,
    request: HyperRequest<Incoming>,
) -> Result<Response<Body>, std::io::Error> {
    if request.method() == Method::GET {
        let keys = ring.encode_public_list().unwrap();
        return Ok(full(StatusCode::OK, http_api::CT_OHTTP_KEYS, keys));
    }
    let chunked_request = request.headers()[CONTENT_TYPE] == http_api::CT_OHTTP_CHUNKED_REQ;
    let body = request.into_body().collect().await.unwrap().to_bytes();
    let forward = |plain: Vec<u8>| async move {
        let inner = bhttp::decode_request(&plain).unwrap();
        let mut out = client
            .post(format!("http://{origin}{}", inner.path))
            .body(inner.content);
        for field in &inner.headers {
            out = out.header(field.name.as_str(), field.value.as_slice());
        }
        let reply = out.send().await.map_err(std::io::Error::other)?;
        let status = reply.status().as_u16();
        let headers = reply
            .headers()
            .iter()
            .filter(|(name, _)| name.as_str().starts_with("x-relay-"))
            .map(|(name, value)| bhttp::Field {
                name: name.as_str().into(),
                value: value.as_bytes().to_vec(),
            })
            .collect();
        let content = reply.bytes().await.map_err(std::io::Error::other)?.to_vec();
        Ok::<_, std::io::Error>(
            bhttp::encode_response(&bhttp::BhttpResponse {
                status,
                headers,
                content,
            })
            .unwrap(),
        )
    };
    if chunked_request {
        let (plain, server) = chunked::decapsulate_chunked_request(&ring, &body).unwrap();
        let sealed = server.encapsulate_response(&forward(plain).await?).unwrap();
        return Ok(full(StatusCode::OK, http_api::CT_OHTTP_CHUNKED_RES, sealed));
    }
    let (plain, server) = rfc9458::ServerExchange::decapsulate(&ring, &body).unwrap();
    let sealed = server.encapsulate_response(&forward(plain).await?).unwrap();
    Ok(full(StatusCode::OK, http_api::CT_OHTTP_RES, sealed))
}

/// A mesh member able to dial, publish its session and send messages.
struct Peer {
    device: Arc<DeviceIdentity>,
    credential: Vec<u8>,
    state: PathBuf,
    session: &'static str,
}

impl Peer {
    fn target(fixture: &OhttpFixture) -> Self {
        let state = fixture.temp.0.join("mesh");
        Self {
            device: Arc::new(DeviceIdentity::load(&state).unwrap()),
            credential: fixture.mesh.credential.as_bytes().to_vec(),
            state,
            session: TARGET,
        }
    }

    fn sender(fixture: &mut OhttpFixture) -> Self {
        let (joined, member) = fixture.add_member("sender");
        Self {
            device: Arc::new(joined.device),
            credential: member.as_bytes().to_vec(),
            state: fixture.temp.0.join("sender"),
            session: SOURCE,
        }
    }

    async fn dial(
        &self,
        fixture: &OhttpFixture,
        url: &str,
        gateway: Option<&str>,
        streaming: &str,
    ) -> Result<Client, DialError> {
        Client::dial_ohttp_for_test(
            &fixture.origin_url(),
            fixture.pin,
            fixture.mesh.authority.root_spki(),
            Arc::clone(&self.device),
            &self.credential,
            false,
            url,
            gateway,
            streaming,
        )
        .await
    }

    async fn publish(&self, fixture: &OhttpFixture, client: &mut Client) {
        let now = fixture.now();
        let manifest = Publisher {
            state: &self.state,
            root: fixture.mesh.authority.root_spki(),
            device: &self.device,
            credential: &self.credential,
        }
        .publish(
            now,
            now + 60_000,
            vec![Row {
                id: self.session.into(),
                name: None,
                harness: "pi".into(),
                cwd: None,
                plaintext: None,
                endpoint: None,
            }],
            None,
        )
        .unwrap();
        let outcome = client
            .call(Request::Snapshot {
                v: VERSION,
                id: uuid::Uuid::new_v4().to_string(),
                member: base64_encode(&self.credential),
                manifest: base64_encode(&manifest),
            })
            .await
            .unwrap();
        assert!(matches!(outcome, Outcome::Snapshot { applied, .. } if applied == [self.session]));
    }

    async fn online(
        &self,
        fixture: &OhttpFixture,
        url: &str,
        gateway: Option<&str>,
        streaming: &str,
    ) -> Client {
        let mut client = self.dial(fixture, url, gateway, streaming).await.unwrap();
        self.publish(fixture, &mut client).await;
        client
    }

    async fn send(&self, fixture: &OhttpFixture, client: &mut Client, id: &str, body: &[u8]) {
        let now = fixture.now();
        let submission = Submission::sign(
            fixture.mesh.authority.root_spki(),
            &self.device,
            &self.credential,
            Routing {
                message_id: id.into(),
                expected_recipient_device_id: fixture.device_fp(),
                to_session: TARGET.into(),
                from_session: Some(SOURCE.into()),
                reply_to: Some(SOURCE.into()),
                from_mode: "prompting".into(),
                created_at_ms: now + 1,
                expires_at_ms: now + VALIDITY + 1,
            },
            body,
        )
        .unwrap();
        let outcome = client
            .call(Request::Send {
                v: VERSION,
                id: uuid::Uuid::new_v4().to_string(),
                submission,
            })
            .await
            .unwrap();
        assert!(matches!(outcome, Outcome::Accepted { .. }));
    }
}

fn list() -> Request {
    Request::List {
        v: VERSION,
        id: uuid::Uuid::new_v4().to_string(),
    }
}

async fn next_message(client: &mut Client) -> String {
    loop {
        if let Push::Deliver(delivery) = client.next_push().await.expect("receive loop is alive") {
            return delivery.routing.message_id;
        }
    }
}

async fn start(options: Options) -> OhttpFixture {
    OhttpFixture::start_with(options, InNetwork).await
}

async fn lost_response_is_redelivered(streaming: &'static str) {
    timeout(LONG, async {
        let mut fixture = start(Options::default()).await;
        let hop = hop(fixture.addr).await;
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        let mut rx = target.online(&fixture, &hop.url, None, streaming).await;
        // The sender bypasses the faulty hop.
        let direct = format!("http://{}{}", fixture.addr, http_api::OHTTP_POST_PATH);
        let mut tx = sender.online(&fixture, &direct, None, "poll").await;
        hop.faults.lose_next_over.store(LARGE, Ordering::SeqCst);
        sender
            .send(&fixture, &mut tx, "lost-1", &[7; 2 * LARGE])
            .await;
        let got = timeout(Duration::from_secs(10), next_message(&mut rx))
            .await
            .expect("message in a lost response must be redelivered to the live session");
        assert_eq!(got, "lost-1");
        assert_eq!(hop.faults.lost.load(Ordering::SeqCst), 1);
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn poll_response_lost_in_transit_is_redelivered() {
    lost_response_is_redelivered("poll").await;
}

#[tokio::test]
async fn stream_response_lost_in_transit_is_redelivered() {
    lost_response_is_redelivered("chunked").await;
}

#[tokio::test]
async fn receipt_lost_in_transit_reaches_the_sender_again() {
    timeout(LONG, async {
        let mut fixture = start(Options::default()).await;
        let hop = hop(fixture.addr).await;
        let direct = format!("http://{}{}", fixture.addr, http_api::OHTTP_POST_PATH);
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        let mut rx = target.online(&fixture, &direct, None, "poll").await;
        let mut tx = sender.online(&fixture, &hop.url, None, "poll").await;
        sender.send(&fixture, &mut tx, "receipt-1", b"body").await;
        let Push::Deliver(delivery) = rx.next_push().await.unwrap() else {
            panic!("expected a delivery");
        };
        // An idle or accepted reply is smaller than one carrying a proof.
        hop.faults.lose_next_over.store(600, Ordering::SeqCst);
        let proof = Binding {
            root: identity::fingerprint(fixture.mesh.authority.root_spki()),
            origin_device_id: delivery.origin_device_id.clone(),
            recipient_device_id: fixture.device_fp(),
            to_session: TARGET.into(),
            message_id: "receipt-1".into(),
            envelope_commitment: manifest::digest(
                &manifest::strict_base64(&delivery.opaque).unwrap(),
            ),
        }
        .sign(&target.device, Status::Delivered)
        .unwrap();
        rx.call(Request::Receipt {
            v: VERSION,
            id: uuid::Uuid::new_v4().to_string(),
            origin_device_id: delivery.origin_device_id,
            message_id: "receipt-1".into(),
            status: Status::Delivered.as_str().into(),
            proof: base64_encode(&proof),
        })
        .await
        .unwrap();
        let push = timeout(Duration::from_secs(10), tx.next_push())
            .await
            .expect("a lost receipt must be offered again")
            .unwrap();
        assert!(matches!(push, Push::Receipt(receipt) if receipt.message_id == "receipt-1"));
        assert_eq!(hop.faults.lost.load(Ordering::SeqCst), 1);
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn new_dial_receives_messages_claimed_by_the_previous_session() {
    timeout(LONG, async {
        let mut fixture = start(Options::default()).await;
        let hop = hop(fixture.addr).await;
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        let mut tx = sender.online(&fixture, &hop.url, None, "poll").await;
        let mut first = target.online(&fixture, &hop.url, None, "chunked").await;
        sender.send(&fixture, &mut tx, "claimed-1", b"body").await;
        assert_eq!(next_message(&mut first).await, "claimed-1");
        // Local injection failed: the manager reconnects to release the claim.
        drop(first);
        let mut second = target.online(&fixture, &hop.url, None, "chunked").await;
        let got = timeout(Duration::from_secs(5), next_message(&mut second))
            .await
            .expect("reconnecting must release the previous session's claims");
        assert_eq!(got, "claimed-1");
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn client_whose_lease_was_swept_never_looks_connected_while_offline() {
    timeout(LONG, async {
        let mut fixture = start(Options {
            http_lease_ttl: Some(Duration::from_millis(300)),
            ..Default::default()
        })
        .await;
        let hop = hop(fixture.addr).await;
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        let mut rx = target.online(&fixture, &hop.url, None, "poll").await;
        // The device sleeps: nothing reaches the relay until the lease is swept.
        hop.faults.status.store(502, Ordering::SeqCst);
        // Outlasts a long poll that was already running at the relay.
        hop.task.abort();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let awake = self::hop(fixture.addr).await;
        hop.faults.status.store(0, Ordering::SeqCst);
        let still_online = match timeout(Duration::from_secs(5), rx.call(list())).await {
            Ok(Ok(Outcome::List { manifests })) => manifests
                .iter()
                .any(|row| row.online.iter().any(|id| id == TARGET)),
            // An explicit failure makes the supervisor reconnect and republish.
            _ => true,
        };
        assert!(
            still_online,
            "RPC succeeded although the session is offline"
        );
        drop(rx);
        let mut rx = target.online(&fixture, &awake.url, None, "poll").await;
        let mut tx = sender.online(&fixture, &awake.url, None, "poll").await;
        sender.send(&fixture, &mut tx, "awake-1", b"body").await;
        assert_eq!(next_message(&mut rx).await, "awake-1");
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn backlog_larger_than_one_receive_window_is_fully_delivered() {
    timeout(LONG, async {
        let mut fixture = start(Options::default()).await;
        let hop = hop(fixture.addr).await;
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        // Register the target session, then queue while it is away.
        drop(target.online(&fixture, &hop.url, None, "poll").await);
        let mut tx = sender.online(&fixture, &hop.url, None, "poll").await;
        let mut expected = BTreeSet::new();
        for index in 0..400 {
            let id = format!("backlog-{index}");
            sender.send(&fixture, &mut tx, &id, b"body").await;
            expected.insert(id);
        }
        let mut rx = target.online(&fixture, &hop.url, None, "chunked").await;
        let mut got = BTreeSet::new();
        while got.len() < expected.len() {
            let id = timeout(Duration::from_secs(8), next_message(&mut rx))
                .await
                .unwrap_or_else(|_| panic!("delivery stalled after {} messages", got.len()));
            got.insert(id);
        }
        assert_eq!(got, expected);
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn concurrent_dials_leave_one_working_session() {
    timeout(LONG, async {
        let mut fixture = start(Options::default()).await;
        let hop = hop(fixture.addr).await;
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        let dials = (0..8).map(|_| target.dial(&fixture, &hop.url, None, "poll"));
        let clients = futures_util::future::join_all(dials).await;
        let mut working = Vec::new();
        for mut client in clients.into_iter().flatten() {
            if client.call(list()).await.is_ok() {
                working.push(client);
            }
        }
        assert_eq!(working.len(), 1, "exactly the newest session stays valid");
        let mut rx = working.pop().unwrap();
        target.publish(&fixture, &mut rx).await;
        let mut tx = sender.online(&fixture, &hop.url, None, "poll").await;
        sender.send(&fixture, &mut tx, "race-1", b"body").await;
        assert_eq!(next_message(&mut rx).await, "race-1");
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn websocket_takeover_ends_the_http_session() {
    timeout(LONG, async {
        let fixture = start(Options::default()).await;
        let hop = hop(fixture.addr).await;
        let target = Peer::target(&fixture);
        let mut http = target.online(&fixture, &hop.url, None, "chunked").await;
        let mut ws = Client::dial_proxy_plain(
            fixture.addr,
            fixture.pin,
            fixture.mesh.authority.root_spki(),
            &target.device,
            &target.credential,
            &fixture.addr.to_string(),
        )
        .await
        .unwrap();
        assert!(http.call(list()).await.is_err());
        // The superseded session must not claw the lease back.
        assert!(ws.call(list()).await.is_ok());
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn poll_responses_stay_below_the_one_megabyte_cap() {
    timeout(LONG, async {
        let mut fixture = start(Options::default()).await;
        let hop = hop(fixture.addr).await;
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        drop(target.online(&fixture, &hop.url, None, "poll").await);
        let direct = format!("http://{}{}", fixture.addr, http_api::OHTTP_POST_PATH);
        let mut tx = sender.online(&fixture, &direct, None, "poll").await;
        for id in ["big-1", "big-2", "big-3"] {
            sender
                .send(&fixture, &mut tx, id, &vec![b'x'; 460 * 1024])
                .await;
        }
        let mut rx = target.online(&fixture, &hop.url, None, "poll").await;
        let mut got = BTreeSet::new();
        while got.len() < 3 {
            got.insert(
                timeout(Duration::from_secs(8), next_message(&mut rx))
                    .await
                    .expect("large messages must be delivered"),
            );
        }
        let largest = hop.faults.largest_plain_response.load(Ordering::SeqCst);
        assert!(largest < 1_000_000, "poll response of {largest} bytes");
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn idle_stream_is_held_open_instead_of_spinning() {
    timeout(LONG, async {
        let fixture = start(Options::default()).await;
        let hop = hop(fixture.addr).await;
        let target = Peer::target(&fixture);
        let _rx = target.online(&fixture, &hop.url, None, "chunked").await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let requests = hop.faults.chunked_requests.load(Ordering::SeqCst);
        assert!(requests <= 2, "{requests} stream requests in two seconds");
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn auto_mode_polls_when_the_hop_rejects_chunked_with_other_statuses() {
    for status in [400, 404, 502] {
        timeout(LONG, async {
            let mut fixture = start(Options::default()).await;
            let hop = hop(fixture.addr).await;
            hop.faults.chunked_status.store(status, Ordering::SeqCst);
            let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
            let mut rx = target.online(&fixture, &hop.url, None, "auto").await;
            let mut tx = sender.online(&fixture, &hop.url, None, "poll").await;
            sender.send(&fixture, &mut tx, "fallback-1", b"body").await;
            let got = timeout(Duration::from_secs(10), next_message(&mut rx))
                .await
                .unwrap_or_else(|_| panic!("no delivery while the hop answers {status}"));
            assert_eq!(got, "fallback-1");
            assert_eq!(rx.transport_label(), "ohttp-poll");
            fixture.stop().await;
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn known_length_stream_reply_from_an_edge_gateway_is_delivered() {
    timeout(LONG, async {
        let mut fixture = start(Options::default()).await;
        let (url, task) = buffering_gateway(fixture.addr).await;
        let keys = format!("{url}{}", http_api::OHTTP_KEYS_PATH);
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        let mut rx = target.online(&fixture, &url, Some(&keys), "chunked").await;
        let mut tx = sender.online(&fixture, &url, Some(&keys), "poll").await;
        for id in ["known-1", "known-2"] {
            sender.send(&fixture, &mut tx, id, b"body").await;
            let got = timeout(Duration::from_secs(8), next_message(&mut rx))
                .await
                .expect("items in a known-length stream body must be delivered");
            assert_eq!(got, id);
        }
        task.abort();
        fixture.stop().await;
    })
    .await
    .unwrap();
}

struct DenyPrefix;

impl Authorizer for DenyPrefix {
    fn allows(&self, _actor: &Principal, action: Action<'_>) -> Result<bool, PolicyError> {
        Ok(
            !matches!(action, Action::Deliver { message_id, .. } if message_id.starts_with("a-deny-")),
        )
    }
}

#[tokio::test]
async fn allowed_message_behind_a_page_of_denied_ones_is_delivered() {
    timeout(LONG, async {
        let mut fixture = OhttpFixture::start_with(Options::default(), DenyPrefix).await;
        let hop = hop(fixture.addr).await;
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        let mut rx = target.online(&fixture, &hop.url, None, "poll").await;
        let mut tx = sender.online(&fixture, &hop.url, None, "poll").await;
        for index in 0..130 {
            let id = format!("a-deny-{index}");
            sender.send(&fixture, &mut tx, &id, b"body").await;
        }
        sender.send(&fixture, &mut tx, "z-allow-1", b"body").await;
        let got = timeout(Duration::from_secs(8), next_message(&mut rx))
            .await
            .expect("denied messages must not block allowed ones");
        assert_eq!(got, "z-allow-1");
        fixture.stop().await;
    })
    .await
    .unwrap();
}

fn small(handshakes: usize, admitted: usize) -> Options {
    Options {
        limits: Limits {
            handshakes,
            admitted,
        },
        handshake: Some(Duration::from_millis(500)),
        ..Default::default()
    }
}

#[tokio::test]
async fn slow_request_bodies_do_not_block_other_clients() {
    timeout(LONG, async {
        let fixture = start(small(64, 32)).await;
        let mut slow = Vec::new();
        for _ in 0..80 {
            let mut tcp = TcpStream::connect(fixture.addr).await.unwrap();
            tcp.write_all(
                format!(
                    "POST {} HTTP/1.1\r\nhost: relay\r\ncontent-type: {}\r\ncontent-length: 100000\r\n\r\nx",
                    http_api::OHTTP_POST_PATH,
                    http_api::CT_OHTTP_REQ
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            slow.push(tcp);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let hop = hop(fixture.addr).await;
        let target = Peer::target(&fixture);
        let mut client = target.online(&fixture, &hop.url, None, "poll").await;
        assert!(client.call(list()).await.is_ok());
        drop(slow);
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn malformed_upgrade_releases_its_handshake_slot() {
    timeout(LONG, async {
        let fixture = start(Options {
            handshake: Some(Duration::from_secs(10)),
            ..small(1, 8)
        })
        .await;
        let mut bad = TcpStream::connect(fixture.addr).await.unwrap();
        bad.write_all(b"GET /relay/v1 HTTP/1.1\r\nhost: relay\r\n\r\n")
            .await
            .unwrap();
        let mut reply = Vec::new();
        timeout(Duration::from_secs(3), bad.read_to_end(&mut reply))
            .await
            .expect("connection must close after a failed upgrade")
            .unwrap();
        assert!(reply.starts_with(b"HTTP/1.1 400"));
        let hop = hop(fixture.addr).await;
        let target = Peer::target(&fixture);
        target.online(&fixture, &hop.url, None, "poll").await;
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn full_fleet_holding_streams_can_still_call_rpcs() {
    timeout(LONG, async {
        let mut fixture = start(small(8, 2)).await;
        let hop = hop(fixture.addr).await;
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        let mut rx = target.online(&fixture, &hop.url, None, "chunked").await;
        let mut tx = sender.online(&fixture, &hop.url, None, "chunked").await;
        for index in 0..20 {
            assert!(rx.call(list()).await.is_ok());
            let id = format!("fleet-{index}");
            sender.send(&fixture, &mut tx, &id, b"body").await;
            assert_eq!(next_message(&mut rx).await, id);
        }
        // Capacity is still enforced for a third device.
        let (joined, member) = fixture.add_member("third");
        let third = Peer {
            device: Arc::new(joined.device),
            credential: member.as_bytes().to_vec(),
            state: fixture.temp.0.join("third"),
            session: "pi/third",
        };
        assert!(matches!(
            third.dial(&fixture, &hop.url, None, "poll").await,
            Err(DialError::Transport)
        ));
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn idle_keep_alive_connections_are_bounded() {
    timeout(LONG, async {
        let fixture = start(Options {
            handshake: Some(Duration::from_secs(10)),
            ..small(4, 4)
        })
        .await;
        let mut open = Vec::new();
        for _ in 0..60 {
            let mut tcp = TcpStream::connect(fixture.addr).await.unwrap();
            let _ = tcp
                .write_all(
                    format!(
                        "GET {} HTTP/1.1\r\nhost: relay\r\n\r\n",
                        http_api::OHTTP_KEYS_PATH
                    )
                    .as_bytes(),
                )
                .await;
            tokio::time::sleep(Duration::from_millis(5)).await;
            open.push(tcp);
        }
        let mut alive = 0;
        for tcp in &mut open {
            let mut reply = Vec::new();
            // Still open: no EOF or reset arrives.
            if timeout(Duration::from_millis(50), tcp.read_to_end(&mut reply))
                .await
                .is_err()
            {
                alive += 1;
            }
        }
        assert!(alive <= 16, "{alive} idle connections stayed open");
        let hop = hop(fixture.addr).await;
        Peer::target(&fixture)
            .online(&fixture, &hop.url, None, "poll")
            .await;
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn websocket_upgrade_works_on_a_reused_keep_alive_connection() {
    timeout(LONG, async {
        let fixture = start(small(4, 4)).await;
        let mut tcp = TcpStream::connect(fixture.addr).await.unwrap();
        tcp.write_all(
            format!(
                "GET {} HTTP/1.1\r\nhost: relay\r\n\r\n",
                http_api::OHTTP_KEYS_PATH
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut reply = vec![0; 4096];
        let read = tcp.read(&mut reply).await.unwrap();
        assert!(reply[..read].starts_with(b"HTTP/1.1 200"));
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut ws = crate::intercom::mesh::handshake::client_plain_websocket_upgrade(
            tcp, "relay", deadline,
        )
        .await
        .unwrap();
        // The relay keeps the socket for authentication instead of dropping it.
        ws.send(Message::Text("{}".into())).await.unwrap();
        assert!(matches!(ws.next().await, Some(Ok(Message::Close(Some(_))))));
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn exhausted_request_quota_is_a_retryable_failure() {
    timeout(LONG, async {
        let fixture = start(Options {
            http_replay_cap: Some(3),
            ..Default::default()
        })
        .await;
        let hop = hop(fixture.addr).await;
        let target = Peer::target(&fixture);
        // A device over its quota must be told to retry soon, not that its
        // membership was refused (which waits five minutes).
        for _ in 0..5 {
            match target.dial(&fixture, &hop.url, None, "poll").await {
                Ok(_) => {}
                Err(DialError::Transport) => {
                    fixture.stop().await;
                    return;
                }
                Err(_) => panic!("quota exhaustion was reported as an admission failure"),
            }
        }
        panic!("quota was never exhausted");
    })
    .await
    .unwrap();
}
