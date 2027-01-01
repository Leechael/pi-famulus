//! Customer-visible delivery and availability contracts of the HTTP v2 / OHTTP
//! transport when responses are lost, leases end, or peers misbehave.
use super::ohttp_wire::OhttpFixture;
use super::*;
use crate::relay::client::{Client, DialError};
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
use crate::relay::{http_api, http_auth};
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::CONTENT_TYPE;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request as HyperRequest, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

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
    requests: AtomicUsize,
    /// Deliver every request twice and return the second reply.
    duplicate: AtomicBool,
    /// While true the network is gone: connections drop, new ones too.
    cut: watch::Sender<bool>,
    /// Status and signedness of `/relay/v2/rpc` replies seen by a gateway.
    rpc_replies: std::sync::Mutex<Vec<(u16, bool)>>,
    /// Non-zero: a gateway makes up this inner status itself.
    inner_status: AtomicU16,
    /// A gateway answers chunked requests with indeterminate-length framing.
    indeterminate: AtomicBool,
    /// Non-zero: a gateway changes refusals of the relay to this status.
    forged_status: AtomicU16,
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
            // A reply is forwarded in pieces. Each one would wait for the
            // client's delayed acknowledgement of the one before, about 45 ms.
            let _ = tcp.set_nodelay(true);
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
    faults.requests.fetch_add(1, Ordering::SeqCst);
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
    let post = || {
        client
            .post(format!("http://{origin}{}", http_api::OHTTP_POST_PATH))
            .header(CONTENT_TYPE, &kind)
            .body(body.clone())
            .send()
    };
    if faults.duplicate.load(Ordering::SeqCst) {
        let first = post().await.map_err(std::io::Error::other)?;
        first.bytes().await.map_err(std::io::Error::other)?;
    }
    let mut response = post().await.map_err(std::io::Error::other)?;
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
async fn buffering_gateway(origin: SocketAddr) -> (String, Arc<Faults>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let ring = KeyRing::single(KeyConfig::generate(9));
    let client = crate::intercom::config::http_client().build().unwrap();
    let faults = Arc::new(Faults::default());
    let shared = faults.clone();
    let task = tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (ring, client, faults) = (ring.clone(), client.clone(), shared.clone());
            let mut cut = faults.cut.subscribe();
            tokio::spawn(async move {
                let service = service_fn(move |request: HyperRequest<Incoming>| {
                    gateway_request(
                        ring.clone(),
                        client.clone(),
                        faults.clone(),
                        origin,
                        request,
                    )
                });
                tokio::select! {
                    _ = cut.wait_for(|cut| *cut) => {},
                    _ = http1::Builder::new().serve_connection(TokioIo::new(tcp), service) => {},
                }
            });
        }
    });
    (url, faults, task)
}

async fn gateway_request(
    ring: KeyRing,
    client: reqwest::Client,
    faults: Arc<Faults>,
    origin: SocketAddr,
    request: HyperRequest<Incoming>,
) -> Result<Response<Body>, std::io::Error> {
    if request.method() == Method::GET {
        let keys = ring.encode_public_list().unwrap();
        return Ok(full(StatusCode::OK, http_api::CT_OHTTP_KEYS, keys));
    }
    let chunked_request = request.headers()[CONTENT_TYPE] == http_api::CT_OHTTP_CHUNKED_REQ;
    let body = request.into_body().collect().await.unwrap().to_bytes();
    let shared = faults.clone();
    let forward = |plain: Vec<u8>| async move {
        let faults = shared;
        let inner = bhttp::decode_request(&plain).unwrap();
        let made_up = faults.inner_status.load(Ordering::SeqCst);
        if made_up != 0 {
            let reply = bhttp::BhttpResponse {
                status: made_up,
                headers: Vec::new(),
                content: Vec::new(),
            };
            return Ok(bhttp::encode_response(&reply).unwrap());
        }
        let mut out = client
            .post(format!("http://{origin}{}", inner.path))
            .body(inner.content);
        for field in &inner.headers {
            out = out.header(field.name.as_str(), field.value.as_slice());
        }
        let reply = out.send().await.map_err(std::io::Error::other)?;
        let mut status = reply.status().as_u16();
        let forged = faults.forged_status.load(Ordering::SeqCst);
        if forged != 0 && status != 200 {
            status = forged;
        }
        if inner.path == http_api::RPC_PATH {
            let signed = reply.headers().contains_key(&http_api::HDR_RELAY_SIG);
            faults.rpc_replies.lock().unwrap().push((status, signed));
        }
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
        let mut reply = forward(plain).await?;
        if faults.indeterminate.load(Ordering::SeqCst) {
            let whole = bhttp::decode_response(&reply).unwrap();
            reply = bhttp::encode_indet_response_header(whole.status, &whole.headers).unwrap();
            if !whole.content.is_empty() {
                bhttp::encode_indet_chunk(&mut reply, &whole.content).unwrap();
            }
            bhttp::encode_indet_end(&mut reply).unwrap();
        }
        let sealed = server.encapsulate_response(&reply).unwrap();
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
    sessions: Vec<String>,
}

impl Peer {
    fn target(fixture: &OhttpFixture) -> Self {
        let state = fixture.temp.0.join("mesh");
        Self {
            device: Arc::new(DeviceIdentity::load(&state).unwrap()),
            credential: fixture.mesh.credential.as_bytes().to_vec(),
            state,
            sessions: vec![TARGET.into()],
        }
    }

    fn sender(fixture: &mut OhttpFixture) -> Self {
        let (joined, member) = fixture.add_member("sender");
        Self {
            device: Arc::new(joined.device),
            credential: member.as_bytes().to_vec(),
            state: fixture.temp.0.join("sender"),
            sessions: vec![SOURCE.into()],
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

    fn snapshot(&self, fixture: &OhttpFixture) -> Request {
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
            self.sessions
                .iter()
                .map(|id| Row {
                    id: id.clone(),
                    name: None,
                    harness: "pi".into(),
                    cwd: None,
                    plaintext: None,
                    endpoint: None,
                })
                .collect(),
            None,
        )
        .unwrap();
        Request::Snapshot {
            v: VERSION,
            id: uuid::Uuid::new_v4().to_string(),
            member: base64_encode(&self.credential),
            manifest: base64_encode(&manifest),
        }
    }

    async fn publish(&self, fixture: &OhttpFixture, client: &mut Client) {
        let outcome = client.call(self.snapshot(fixture)).await.unwrap();
        assert!(matches!(outcome, Outcome::Snapshot { applied, .. } if applied == self.sessions));
    }

    fn signed_headers(
        &self,
        fixture: &OhttpFixture,
        lease: &str,
        path: &str,
        body: &[u8],
    ) -> Vec<(&'static str, String)> {
        let root = identity::fingerprint(fixture.mesh.authority.root_spki());
        let (now, nonce) = (fixture.now(), http_auth::random_nonce().unwrap());
        let sig = http_auth::sign_request(
            &self.device,
            &fixture.pin,
            "POST",
            path,
            &root,
            &self.credential,
            now,
            &nonce,
            body,
            "",
            false,
            lease,
        )
        .unwrap();
        vec![
            ("x-relay-root", root),
            ("x-relay-member", http_auth::encode_b64(&self.credential)),
            ("x-relay-ts-ms", now.to_string()),
            ("x-relay-nonce", http_auth::encode_b64(&nonce)),
            ("x-relay-client-sig", http_auth::encode_b64(&sig)),
            ("x-relay-lease", lease.to_owned()),
        ]
    }

    /// Sends a signed request straight to the origin over its own connection,
    /// whose small receive buffer leaves the reply with the relay.
    async fn raw(&self, fixture: &OhttpFixture, lease: &str, path: &str, body: &[u8]) -> TcpStream {
        let mut head = format!(
            "POST {path} HTTP/1.1\r\nhost: relay\r\nconnection: close\r\ncontent-length: {}\r\n",
            body.len()
        );
        for (name, value) in self.signed_headers(fixture, lease, path, body) {
            head += &format!("{name}: {value}\r\n");
        }
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        let mut tcp = socket.connect(fixture.addr).await.unwrap();
        tcp.write_all(format!("{head}\r\n").as_bytes())
            .await
            .unwrap();
        tcp.write_all(body).await.unwrap();
        tcp
    }

    /// A signed request as chunked OHTTP, padded to at least `size` bytes.
    fn sealed(
        &self,
        fixture: &OhttpFixture,
        lease: &str,
        path: &str,
        body: &[u8],
        size: usize,
    ) -> Vec<u8> {
        let headers = self.signed_headers(fixture, lease, path, body);
        let mut plain = bhttp::encode_request(&bhttp::BhttpRequest {
            method: "POST".into(),
            scheme: "http".into(),
            authority: fixture.addr.to_string(),
            path: path.into(),
            headers: headers
                .into_iter()
                .map(|(name, value)| bhttp::Field {
                    name: name.into(),
                    value: value.into_bytes(),
                })
                .collect(),
            content: body.to_vec(),
        })
        .unwrap();
        plain.resize(plain.len().max(size), 0);
        let key = fixture.key_ring.get(1).unwrap().clone();
        let (sealed, _) = chunked::encapsulate_chunked_request(&key, &plain).unwrap();
        let head = format!(
            "POST {} HTTP/1.1\r\nhost: relay\r\nconnection: close\r\ncontent-type: {}\r\ncontent-length: {}\r\n\r\n",
            http_api::OHTTP_POST_PATH,
            http_api::CT_OHTTP_CHUNKED_REQ,
            sealed.len()
        );
        [head.into_bytes(), sealed].concat()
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
        self.send_to(fixture, client, TARGET, id, body).await;
    }

    async fn send_to(
        &self,
        fixture: &OhttpFixture,
        client: &mut Client,
        session: &str,
        id: &str,
        body: &[u8],
    ) {
        self.send_for(fixture, client, session, id, body, VALIDITY)
            .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_for(
        &self,
        fixture: &OhttpFixture,
        client: &mut Client,
        session: &str,
        id: &str,
        body: &[u8],
        lifetime: u64,
    ) {
        let now = fixture.now();
        let submission = Submission::sign(
            fixture.mesh.authority.root_spki(),
            &self.device,
            &self.credential,
            Routing {
                message_id: id.into(),
                expected_recipient_device_id: fixture.device_fp(),
                to_session: session.into(),
                from_session: Some(SOURCE.into()),
                reply_to: Some(SOURCE.into()),
                from_mode: "prompting".into(),
                created_at_ms: now + 1,
                expires_at_ms: now + lifetime + 1,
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
        revision: None,
        watch: false,
    }
}

/// Queues unclaimed copies of `accepted`, a message the relay has, under new
/// ids. A test that sends a backlog of thousands measures the disk and the
/// processor instead of the relay: every send is two durable commits and one
/// OHTTP encapsulation. To the relay a copy is a message like any other,
/// because it never looks into an envelope. A recipient would refuse one: the
/// envelope is signed for the id it was sent with. A copy also has the status
/// of its original. The first message for a session that is online is
/// `accepted` at once, not `queued` like those behind it, so claiming its copy
/// skips the update to `accepted` with its event, and the sender gets no
/// `queued` receipt for it.
fn queue_copies(fixture: &OhttpFixture, accepted: &str, ids: impl Iterator<Item = String>) {
    let mut db = rusqlite::Connection::open(fixture.temp.0.join("relay.sqlite3")).unwrap();
    // The relay may be claiming an earlier backlog, one durable write each.
    db.busy_timeout(Duration::from_secs(30)).unwrap();
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let (tenant, origin): (String, String) = tx
        .query_row(
            "SELECT tenant_id, origin_device_id FROM messages WHERE message_id = ?1",
            [accepted],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    {
        // The columns of a claim are left out, so a copy starts without one.
        let mut message = tx
            .prepare(
                "INSERT INTO messages(
                    tenant_id, message_id, origin_device_id, to_session_id, to_device_id,
                    from_session, reply_to, from_mode, payload, status, sender_not_after_ms,
                    sender_not_before_ms, sender_credential, signed_created_at_ms,
                    signed_expires_at_ms, receipt_deadline_ms, envelope_commitment,
                    created_at_ms, updated_at_ms, expires_at_ms, admission_seq
                 ) SELECT tenant_id, ?1, origin_device_id, to_session_id, to_device_id,
                    from_session, reply_to, from_mode, payload, status, sender_not_after_ms,
                    sender_not_before_ms, sender_credential, signed_created_at_ms,
                    signed_expires_at_ms, receipt_deadline_ms, envelope_commitment,
                    created_at_ms, updated_at_ms, expires_at_ms, ?5
                 FROM messages
                 WHERE tenant_id = ?2 AND origin_device_id = ?3 AND message_id = ?4",
            )
            .unwrap();
        // The event that recorded the acceptance.
        let mut event = tx
            .prepare(
                "INSERT INTO message_events(
                    tenant_id, message_id, status, actor_device_id, detail_json, at_ms,
                    origin_device_id
                 ) SELECT tenant_id, ?1, status, actor_device_id, detail_json, at_ms,
                    origin_device_id
                 FROM message_events
                 WHERE tenant_id = ?2 AND origin_device_id = ?3 AND message_id = ?4
                 ORDER BY id LIMIT 1",
            )
            .unwrap();
        for id in ids {
            // A copy is admitted as it is written, like a message that was sent.
            let admission_seq = crate::relay::store::sqlite::next_admission_seq(&tx).unwrap();
            let admitted = rusqlite::params![id, tenant, origin, accepted, admission_seq];
            assert_eq!(message.execute(admitted).unwrap(), 1);
            let copy = [id.as_str(), &tenant, &origin, accepted];
            assert_eq!(event.execute(copy).unwrap(), 1);
        }
    }
    tx.commit().unwrap();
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

async fn target_is_online(client: &mut Client) -> bool {
    match client.call(list()).await.unwrap() {
        Outcome::List { manifests, .. } => manifests
            .iter()
            .any(|row| row.online.iter().any(|id| id == TARGET)),
        _ => panic!("expected a list"),
    }
}

#[tokio::test]
async fn client_whose_lease_was_swept_never_looks_connected_while_offline() {
    timeout(LONG, async {
        let mut fixture = start(Options {
            http_lease_ttl: Some(Duration::from_secs(2)),
            ..Default::default()
        })
        .await;
        let (url, faults, task) = buffering_gateway(fixture.addr).await;
        let keys = format!("{url}{}", http_api::OHTTP_KEYS_PATH);
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        let direct = format!("http://{}{}", fixture.addr, http_api::OHTTP_POST_PATH);
        let mut tx = sender.online(&fixture, &direct, None, "poll").await;
        let mut rx = target.online(&fixture, &url, Some(&keys), "poll").await;
        assert!(target_is_online(&mut tx).await);
        // The device sleeps. Its connections drop, so its long poll ends too.
        faults.cut.send_replace(true);
        while target_is_online(&mut tx).await {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // The lease is gone at the relay. On waking, the client must be told so.
        faults.rpc_replies.lock().unwrap().clear();
        faults.cut.send_replace(false);
        assert!(rx.call(list()).await.is_err());
        assert_eq!(*faults.rpc_replies.lock().unwrap(), [(409, true)]);
        // An idle client learns it from its receive loop.
        assert!(timeout(Duration::from_secs(12), rx.next_push())
            .await
            .expect("the receive loop must end")
            .is_err());
        drop(rx);
        let mut rx = target.online(&fixture, &url, Some(&keys), "poll").await;
        sender.send(&fixture, &mut tx, "awake-1", b"body").await;
        assert_eq!(next_message(&mut rx).await, "awake-1");
        task.abort();
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn backlog_larger_than_one_receive_window_is_fully_delivered() {
    let expected: BTreeSet<_> = (0..400).map(|index| format!("backlog-{index}")).collect();
    let (fixture, _hop, _tx, mut rx) = timeout(LONG, async {
        let mut fixture = start(Options::default()).await;
        let hop = hop(fixture.addr).await;
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        // Register the target session, then queue while it is away.
        drop(target.online(&fixture, &hop.url, None, "poll").await);
        let mut tx = sender.online(&fixture, &hop.url, None, "poll").await;
        sender.send(&fixture, &mut tx, "backlog-0", b"body").await;
        let copies = (1..400).map(|index| format!("backlog-{index}"));
        queue_copies(&fixture, "backlog-0", copies);
        let rx = target.online(&fixture, &hop.url, None, "chunked").await;
        (fixture, hop, tx, rx)
    })
    .await
    .unwrap();
    // The limit is the one of each delivery. How long all of them take depends
    // on the machine, because every delivery is committed durably. Deliveries
    // that only repeat earlier ones must not go on for ever either.
    let (mut got, mut deliveries) = (BTreeSet::new(), 0);
    while got.len() < expected.len() {
        let id = timeout(Duration::from_secs(8), next_message(&mut rx))
            .await
            .unwrap_or_else(|_| panic!("delivery stalled after {} messages", got.len()));
        got.insert(id);
        deliveries += 1;
        assert!(deliveries <= 2 * expected.len(), "the same messages again");
    }
    assert_eq!(got, expected);
    timeout(LONG, fixture.stop()).await.unwrap();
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
async fn a_streaming_session_polls_only_during_a_lasting_outage() {
    timeout(Duration::from_secs(90), async {
        let mut fixture = start(Options::default()).await;
        let hop = hop(fixture.addr).await;
        let direct = format!("http://{}{}", fixture.addr, http_api::OHTTP_POST_PATH);
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        let mut rx = target.online(&fixture, &hop.url, None, "auto").await;
        let mut tx = sender.online(&fixture, &direct, None, "poll").await;
        let mut deliver = async |id: &str, within: u64| {
            sender.send(&fixture, &mut tx, id, &[b'x'; LARGE]).await;
            let got = timeout(Duration::from_secs(within), next_message(&mut rx)).await;
            assert_eq!(got.expect(id), id);
            rx.transport_label()
        };
        assert_eq!(deliver("steady", 5).await, "ohttp-chunked");
        // A blip that also cuts the open stream and fails several attempts.
        let faults = hop.faults.clone();
        let recovery = tokio::spawn(async move {
            faults.lose_next_over.store(LARGE, Ordering::SeqCst);
            faults.chunked_status.store(502, Ordering::SeqCst);
            let before = faults.chunked_requests.load(Ordering::SeqCst);
            while faults.chunked_requests.load(Ordering::SeqCst) < before + 3 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            faults.chunked_status.store(0, Ordering::SeqCst);
        });
        tokio::task::yield_now().await;
        assert_eq!(deliver("blip", 12).await, "ohttp-chunked");
        recovery.await.unwrap();
        assert_eq!(hop.faults.lost.load(Ordering::SeqCst), 1);
        // This time the hop does not recover.
        hop.faults.lose_next_over.store(LARGE, Ordering::SeqCst);
        hop.faults.chunked_status.store(502, Ordering::SeqCst);
        assert_eq!(deliver("polled", 30).await, "ohttp-poll");
        // Now it does, and the client finds out.
        hop.faults.chunked_status.store(0, Ordering::SeqCst);
        let mut label = "";
        for index in 0..30 {
            label = deliver(&format!("recovering-{index}"), 12).await;
            if label == "ohttp-chunked" {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert_eq!(label, "ohttp-chunked");
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn known_length_stream_reply_from_an_edge_gateway_is_delivered() {
    timeout(LONG, async {
        let mut fixture = start(Options::default()).await;
        let (url, _faults, task) = buffering_gateway(fixture.addr).await;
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

/// Whether the client notices within a few seconds that its session is over.
async fn session_ends(client: &mut Client) -> bool {
    let end = async { while client.next_push().await.is_ok() {} };
    timeout(Duration::from_secs(4), end).await.is_ok()
}

#[tokio::test]
async fn refused_streams_are_judged_by_their_signature_in_either_framing() {
    for indeterminate in [false, true] {
        timeout(LONG, async {
            let mut fixture = start(Options::default()).await;
            let direct = format!("http://{}{}", fixture.addr, http_api::OHTTP_POST_PATH);
            let (url, faults, task) = buffering_gateway(fixture.addr).await;
            faults.indeterminate.store(indeterminate, Ordering::SeqCst);
            let keys = format!("{url}{}", http_api::OHTTP_KEYS_PATH);
            let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
            let mut tx = sender.online(&fixture, &direct, None, "poll").await;
            let online = || target.online(&fixture, &url, Some(&keys), "chunked");
            // A gateway cannot end a session by making up a refusal.
            let mut rx = online().await;
            faults.inner_status.store(409, Ordering::SeqCst);
            // Ends the stream that is already waiting.
            sender.send(&fixture, &mut tx, "refused-1", b"body").await;
            assert!(!session_ends(&mut rx).await);
            faults.inner_status.store(0, Ordering::SeqCst);
            sender.send(&fixture, &mut tx, "refused-2", b"body").await;
            while next_message(&mut rx).await != "refused-2" {}
            // The relay can.
            let _next = target.dial(&fixture, &direct, None, "poll").await.unwrap();
            assert!(session_ends(&mut rx).await, "{indeterminate}");
            // Whoever changes a signed answer is no path to this relay.
            let mut rx = online().await;
            faults.forged_status.store(503, Ordering::SeqCst);
            let _next = target.dial(&fixture, &direct, None, "poll").await.unwrap();
            assert!(session_ends(&mut rx).await, "{indeterminate}");
            task.abort();
            fixture.stop().await;
        })
        .await
        .unwrap();
    }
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
async fn allowed_messages_behind_many_denied_ones_are_delivered_promptly() {
    timeout(LONG, async {
        let mut fixture = OhttpFixture::start_with(Options::default(), DenyPrefix).await;
        let hop = hop(fixture.addr).await;
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        let mut rx = target.online(&fixture, &hop.url, None, "poll").await;
        let mut tx = sender.online(&fixture, &hop.url, None, "poll").await;
        sender.send(&fixture, &mut tx, "a-deny-0", b"body").await;
        let denied = (1..700).map(|index| format!("a-deny-{index}"));
        queue_copies(&fixture, "a-deny-0", denied);
        let allowed: BTreeSet<_> = (0..10).map(|index| format!("z-allow-{index}")).collect();
        for id in &allowed {
            sender.send(&fixture, &mut tx, id, b"body").await;
        }
        let mut got = BTreeSet::new();
        timeout(Duration::from_secs(5), async {
            while got != allowed {
                got.insert(next_message(&mut rx).await);
            }
        })
        .await
        .expect("denied messages must not hold up allowed ones");
        fixture.stop().await;
    })
    .await
    .unwrap();
}

/// Sessions that take messages without ever settling them must not keep others
/// from receiving. `backlog` messages wait for each of `stuck` sessions.
async fn healthy_session_receives_beside(stuck: usize, backlog: usize, streaming: &str) {
    const HEALTHY: &str = "pi/healthy";
    let (fixture, sender, mut tx, reader, mut healthy, mut held) = timeout(LONG, async {
        let mut fixture = start(Options::default()).await;
        let direct = format!("http://{}{}", fixture.addr, http_api::OHTTP_POST_PATH);
        let (mut target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        target.sessions = (0..stuck)
            .map(|index| format!("pi/stuck-{index}"))
            .collect();
        target.sessions.push(HEALTHY.into());
        target.sessions.sort();
        let mut rx = target.online(&fixture, &direct, None, streaming).await;
        let mut tx = sender.online(&fixture, &direct, None, "poll").await;
        let (unsettled, held) = watch::channel(0_usize);
        let (healthy_tx, healthy) = tokio::sync::mpsc::unbounded_channel();
        let reader = tokio::spawn(async move {
            let mut slots = Vec::new();
            while let Ok(event) = rx.next_event().await {
                let Some((Push::Deliver(delivery), slot)) = event else {
                    continue;
                };
                if delivery.routing.to_session == HEALTHY {
                    let _ = healthy_tx.send(delivery.routing.message_id);
                } else {
                    slots.push(slot);
                    let _ = unsettled.send(slots.len());
                }
            }
        });
        // Each stuck session is sent one message, the others are its copies.
        for index in 0..stuck {
            let (id, to) = (format!("stuck-{index}"), format!("pi/stuck-{index}"));
            sender.send_to(&fixture, &mut tx, &to, &id, b"body").await;
            let copies = (1..backlog).map(|copy| format!("stuck-{}", index + copy * stuck));
            queue_copies(&fixture, &id, copies);
        }
        fixture.clock.manual().unwrap().advance(1);
        // The backlog comes first in the queue. So this one arrives when every
        // stuck session has taken what it may take, and never if those keep
        // the others from receiving.
        sender
            .send_to(&fixture, &mut tx, HEALTHY, "healthy-first", b"body")
            .await;
        (fixture, sender, tx, reader, healthy, held)
    })
    .await
    .unwrap();
    // How long that takes depends on the machine, because every delivery is
    // committed durably. So the limit is one for each delivery, not for all.
    loop {
        tokio::select! {
            got = healthy.recv() => {
                assert_eq!(got.unwrap(), "healthy-first");
                break;
            }
            next = timeout(TEST_LIMIT, held.changed()) => next
                .expect("stuck sessions must leave room for a healthy one")
                .unwrap(),
        }
    }
    assert!(*held.borrow() < backlog * stuck, "nothing was held back");
    timeout(LONG, async {
        for index in 0..5 {
            let id = format!("healthy-{index}");
            sender
                .send_to(&fixture, &mut tx, HEALTHY, &id, b"body")
                .await;
            let got = timeout(Duration::from_secs(2), healthy.recv()).await;
            assert_eq!(got.expect("prompt delivery").unwrap(), id);
        }
        assert!(!reader.is_finished());
        reader.abort();
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_long_backlog_of_one_stuck_session_does_not_hide_other_sessions() {
    healthy_session_receives_beside(1, 1000, "poll").await;
    healthy_session_receives_beside(1, 1000, "chunked").await;
}

#[tokio::test]
async fn many_stuck_sessions_leave_room_for_a_healthy_one() {
    healthy_session_receives_beside(10, 270, "chunked").await;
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

/// Keeps `count` connections open that sent `head` and never finish. Lost ones
/// are replaced at 50 per second.
fn flood(addr: SocketAddr, count: usize, head: String) -> (Arc<AtomicUsize>, JoinHandle<()>) {
    let opened = Arc::new(AtomicUsize::new(0));
    let counter = opened.clone();
    let task = tokio::spawn(async move {
        let mut held: Vec<TcpStream> = Vec::new();
        loop {
            // Nothing to read means that the relay still holds the connection.
            held.retain(|tcp| {
                tcp.try_read(&mut [0; 512])
                    .is_err_and(|err| err.kind() == std::io::ErrorKind::WouldBlock)
            });
            if held.len() < count {
                if let Ok(mut tcp) = TcpStream::connect(addr).await {
                    let _ = tcp.write_all(head.as_bytes()).await;
                    held.push(tcp);
                }
            }
            if counter.fetch_add(1, Ordering::SeqCst) >= count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    });
    (opened, task)
}

/// Steps of a flood test that may take longer than two seconds. A loaded
/// machine stalls a single step now and then, whatever the relay does.
const STALLS: usize = 2;

/// Runs one step of a flood test. A step that waits for the relay to give up a
/// connection of the flood, a body after five seconds at the earliest, fails.
/// A slower one than a step should be is counted in `slow`.
async fn step<T>(
    slow: &mut Vec<&'static str>,
    what: &'static str,
    run: impl std::future::Future<Output = T>,
) -> T {
    let started = Instant::now();
    let done = timeout(Duration::from_secs(4), run).await.expect(what);
    if started.elapsed() > Duration::from_secs(2) {
        slow.push(what);
        assert!(slow.len() <= STALLS, "slow during the flood: {slow:?}");
    }
    done
}

/// The real client and a WebSocket upgrade both have to work during `head`.
async fn service_survives_a_flood(head: String) {
    timeout(LONG, async {
        let mut fixture = start(Options::default()).await;
        let direct = format!("http://{}{}", fixture.addr, http_api::OHTTP_POST_PATH);
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        let mut early = target.online(&fixture, &direct, None, "poll").await;
        let (opened, attack) = flood(fixture.addr, 400, head);
        while opened.load(Ordering::SeqCst) < 400 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut slow = Vec::new();
        let late = sender.online(&fixture, &direct, None, "poll");
        let mut late = step(&mut slow, "a new client must get in during the flood", late).await;
        for index in 0..20 {
            let id = format!("flood-{index}");
            let sent = sender.send(&fixture, &mut late, &id, &[b'x'; 40_000]);
            step(&mut slow, "RPCs must stay fast during the flood", sent).await;
            let got = next_message(&mut early);
            let got = step(&mut slow, "delivery during the flood", got).await;
            assert_eq!(got, id);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let host = fixture.addr.to_string();
        let ws = Client::dial_proxy_plain(
            fixture.addr,
            fixture.pin,
            fixture.mesh.authority.root_spki(),
            &sender.device,
            &sender.credential,
            &host,
        );
        let ws = step(&mut slow, "a WebSocket must get in during the flood", ws);
        let mut ws = ws.await.unwrap();
        assert!(ws.call(list()).await.is_ok());
        assert!(!attack.is_finished());
        attack.abort();
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn slow_request_bodies_do_not_block_other_clients() {
    service_survives_a_flood(format!(
        "POST {} HTTP/1.1\r\nhost: relay\r\ncontent-type: {}\r\ncontent-length: 100000\r\n\r\nx",
        http_api::OHTTP_POST_PATH,
        http_api::CT_OHTTP_REQ
    ))
    .await;
}

#[tokio::test]
async fn unfinished_headers_do_not_block_other_clients() {
    service_survives_a_flood("POST /ohttp HTTP/1.1\r\nhost: relay\r\n".into()).await;
}

#[tokio::test]
async fn direct_requests_without_a_credential_are_refused_before_their_body() {
    timeout(LONG, async {
        let fixture = start(Options::default()).await;
        let mut tcp = TcpStream::connect(fixture.addr).await.unwrap();
        let head = "POST /relay/v2/rpc HTTP/1.1\r\nhost: relay\r\ncontent-length: 100000\r\n\r\n";
        tcp.write_all(head.as_bytes()).await.unwrap();
        let mut reply = Vec::new();
        timeout(Duration::from_secs(2), tcp.read_to_end(&mut reply))
            .await
            .expect("the relay must not wait for this body")
            .unwrap();
        assert!(reply.starts_with(b"HTTP/1.1 401"));
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_peer_that_never_reads_is_disconnected_but_idle_ones_are_not() {
    timeout(LONG, async {
        let mut fixture = start(Options {
            http_write_time: Some(Duration::from_millis(500)),
            ..Default::default()
        })
        .await;
        let hop = hop(fixture.addr).await;
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        let mut stream = target.online(&fixture, &hop.url, None, "chunked").await;
        let mut ws = Client::dial_proxy_plain(
            fixture.addr,
            fixture.pin,
            fixture.mesh.authority.root_spki(),
            &sender.device,
            &sender.credential,
            &fixture.addr.to_string(),
        )
        .await
        .unwrap();
        let mut deaf = TcpStream::connect(fixture.addr).await.unwrap();
        let ask = format!(
            "GET {} HTTP/1.1\r\nhost: relay\r\n\r\n",
            http_api::OHTTP_KEYS_PATH
        )
        .repeat(1000);
        // The relay stops reading requests while its replies are stuck, so
        // these writes end only when it drops the connection.
        timeout(Duration::from_secs(20), async {
            while deaf.write_all(ask.as_bytes()).await.is_ok() {}
        })
        .await
        .expect("a peer that never reads must be disconnected");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(hop.faults.chunked_requests.load(Ordering::SeqCst) <= 2);
        assert!(stream.call(list()).await.is_ok());
        assert!(ws.call(list()).await.is_ok());
        fixture.stop().await;
    })
    .await
    .unwrap();
}

async fn status(tcp: &mut TcpStream) -> String {
    let mut line = [0; 12];
    timeout(Duration::from_secs(5), tcp.read_exact(&mut line))
        .await
        .expect("a reply")
        .unwrap();
    String::from_utf8(line[9..].to_vec()).unwrap()
}

async fn json_reply(tcp: &mut TcpStream) -> serde_json::Value {
    let mut reply = String::new();
    tcp.read_to_string(&mut reply).await.unwrap();
    let json = &reply[reply.find('{').unwrap()..=reply.rfind('}').unwrap()];
    serde_json::from_str(json).unwrap()
}

/// The target online with a raw lease and three queued messages, and a sender.
async fn raw_recipient(fixture: &mut OhttpFixture, size: usize) -> (Peer, String, Client) {
    let direct = format!("http://{}{}", fixture.addr, http_api::OHTTP_POST_PATH);
    let (target, sender) = (Peer::target(fixture), Peer::sender(fixture));
    let mut opened = target.raw(fixture, "", http_api::OPEN_PATH, b"{}").await;
    let opened = json_reply(&mut opened).await;
    let lease = opened["lease"].as_str().unwrap().to_owned();
    let snapshot = serde_json::to_vec(&target.snapshot(fixture)).unwrap();
    let mut published = target
        .raw(fixture, &lease, http_api::RPC_PATH, &snapshot)
        .await;
    assert_eq!(status(&mut published).await, "200");
    let mut tx = sender.online(fixture, &direct, None, "poll").await;
    for index in 0..3 {
        let id = format!("unread-{index}");
        sender.send(fixture, &mut tx, &id, &vec![b'x'; size]).await;
    }
    (target, lease, tx)
}

#[tokio::test]
async fn a_message_that_expires_while_it_is_claimed_does_not_use_up_the_receive() {
    timeout(LONG, async {
        let mut fixture = start(Options::default()).await;
        let direct = format!("http://{}{}", fixture.addr, http_api::OHTTP_POST_PATH);
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        let mut opened = target.raw(&fixture, "", http_api::OPEN_PATH, b"{}").await;
        let opened = json_reply(&mut opened).await;
        let lease = opened["lease"].as_str().unwrap();
        let snapshot = serde_json::to_vec(&target.snapshot(&fixture)).unwrap();
        let mut published = target
            .raw(&fixture, lease, http_api::RPC_PATH, &snapshot)
            .await;
        assert_eq!(status(&mut published).await, "200");
        let mut tx = sender.online(&fixture, &direct, None, "poll").await;
        sender
            .send_for(&fixture, &mut tx, TARGET, "a-expires", b"body", 1000)
            .await;
        sender.send(&fixture, &mut tx, "b-lasts", b"body").await;
        let (claimed, authorize) = fixture.faults.authorize_outbound.arm();
        let body = br#"{"max_deliveries":1,"wait_ms":3000}"#;
        let mut poll = target.raw(&fixture, lease, http_api::POLL_PATH, body).await;
        claimed.await.unwrap();
        fixture.clock.manual().unwrap().advance(2000);
        authorize.send(true).unwrap();
        let reply = json_reply(&mut poll).await;
        let items = reply["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{reply}");
        assert!(items[0].to_string().contains("b-lasts"), "{reply}");
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn one_device_cannot_pile_up_unread_responses() {
    timeout(LONG, async {
        let mut fixture = start(Options::default()).await;
        let (target, lease, mut tx) = raw_recipient(&mut fixture, 135_000).await;
        let poll = || target.raw(&fixture, &lease, http_api::POLL_PATH, b"{}");
        let mut unread = Vec::new();
        for _ in 0..4 {
            let mut tcp = poll().await;
            assert_eq!(status(&mut tcp).await, "200");
            unread.push(tcp);
        }
        assert_eq!(status(&mut poll().await).await, "503");
        // Neither the device's RPCs nor other devices suffer from it.
        let ask = serde_json::to_vec(&list()).unwrap();
        let mut rpc = target.raw(&fixture, &lease, http_api::RPC_PATH, &ask).await;
        assert_eq!(status(&mut rpc).await, "200");
        assert!(tx.call(list()).await.is_ok());
        drop(unread);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(status(&mut poll().await).await, "200");
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unread_deliveries_use_up_the_memory_budget_of_their_device() {
    timeout(LONG, async {
        let mut fixture = start(Options::default()).await;
        let (target, lease, _tx) = raw_recipient(&mut fixture, 200_000).await;
        let poll = || {
            let body = br#"{"wait_ms":300}"#;
            target.raw(&fixture, &lease, http_api::POLL_PATH, body)
        };
        let mut unread = Vec::new();
        for _ in 0..3 {
            let mut tcp = poll().await;
            assert_eq!(status(&mut tcp).await, "200");
            unread.push(tcp);
        }
        let items = |reply: serde_json::Value| reply["items"].as_array().unwrap().len();
        assert_eq!(items(json_reply(&mut poll().await).await), 0);
        drop(unread);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(items(json_reply(&mut poll().await).await), 3);
        fixture.stop().await;
    })
    .await
    .unwrap();
}

/// Gives the target so many sessions that a list of them does not fit into the
/// socket buffers.
async fn publish_many(fixture: &OhttpFixture, target: &mut Peer, lease: &str) {
    let filler = "s".repeat(100);
    let ids = (0..2200).map(|index| format!("pi/{index:04}-{filler}"));
    target.sessions.extend(ids);
    target.sessions.sort();
    let snapshot = serde_json::to_vec(&target.snapshot(fixture)).unwrap();
    let mut published = target
        .raw(fixture, lease, http_api::RPC_PATH, &snapshot)
        .await;
    assert_eq!(status(&mut published).await, "200");
}

/// Asks for the list and leaves the answer unread.
async fn unread_list(fixture: &OhttpFixture, target: &Peer, lease: &str) -> TcpStream {
    let ask = serde_json::to_vec(&list()).unwrap();
    let mut tcp = target.raw(fixture, lease, http_api::RPC_PATH, &ask).await;
    assert_eq!(status(&mut tcp).await, "200");
    tcp
}

/// The same through the OHTTP gateway.
async fn unread_sealed_list(fixture: &OhttpFixture, target: &Peer, lease: &str) -> TcpStream {
    let ask = serde_json::to_vec(&list()).unwrap();
    let sealed = target.sealed(fixture, lease, http_api::RPC_PATH, &ask, 0);
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    let mut tcp = socket.connect(fixture.addr).await.unwrap();
    tcp.write_all(&sealed).await.unwrap();
    assert_eq!(status(&mut tcp).await, "200");
    tcp
}

/// Reads the rest of an answer. False if the relay gave up on it.
async fn arrives_whole(mut tcp: TcpStream) -> bool {
    let mut reply = Vec::new();
    if tcp.read_to_end(&mut reply).await.is_err() {
        return false;
    }
    let whole = reply.ends_with(b"\r\n0\r\n\r\n");
    assert!(!whole || reply.len() > 500_000, "may fit into the kernel");
    whole
}

/// More strangers than the relay keeps, so that all evictable connections go.
async fn overrun(fixture: &OhttpFixture) -> JoinHandle<()> {
    let head = "POST /ohttp HTTP/1.1\r\n".to_owned();
    let (opened, attack) = flood(fixture.addr, 64, head);
    while opened.load(Ordering::SeqCst) < 80 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    attack
}

fn patient(limits: Options) -> Options {
    Options {
        http_write_time: Some(LONG),
        ..limits
    }
}

#[tokio::test]
async fn answers_to_members_are_written_whole_during_a_flood() {
    timeout(LONG, async {
        let mut fixture = start(patient(small(4, 4))).await;
        let (mut target, lease, _tx) = raw_recipient(&mut fixture, 100).await;
        publish_many(&fixture, &mut target, &lease).await;
        let direct = unread_list(&fixture, &target, &lease).await;
        let sealed = unread_sealed_list(&fixture, &target, &lease).await;
        let attack = overrun(&fixture).await;
        assert!(arrives_whole(direct).await);
        assert!(arrives_whole(sealed).await);
        attack.abort();
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_large_answer_does_not_evict_itself_when_memory_is_used_up() {
    timeout(LONG, async {
        let options = Options {
            http_buffer_bytes: Some(1_650_000),
            ..patient(Options::default())
        };
        let mut fixture = start(options).await;
        let (mut target, lease, _tx) = raw_recipient(&mut fixture, 135_000).await;
        publish_many(&fixture, &mut target, &lease).await;
        let mut unread = Vec::new();
        for _ in 0..3 {
            let mut tcp = target
                .raw(&fixture, &lease, http_api::POLL_PATH, b"{}")
                .await;
            assert_eq!(status(&mut tcp).await, "200");
            unread.push(tcp);
        }
        let answer = unread_list(&fixture, &target, &lease).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(arrives_whole(answer).await);
        for tcp in unread {
            assert!(arrives_whole(tcp).await, "a receive had to go instead");
        }
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn one_device_can_protect_only_a_few_unread_answers() {
    timeout(LONG, async {
        let mut fixture = start(patient(small(4, 4))).await;
        let (mut target, lease, mut tx) = raw_recipient(&mut fixture, 100).await;
        publish_many(&fixture, &mut target, &lease).await;
        let mut unread = Vec::new();
        for _ in 0..12 {
            unread.push(unread_list(&fixture, &target, &lease).await);
        }
        let attack = overrun(&fixture).await;
        assert!(tx.call(list()).await.is_ok(), "others are not affected");
        let mut whole = 0;
        for tcp in unread {
            whole += usize::from(arrives_whole(tcp).await);
        }
        assert_eq!(whole, 8);
        attack.abort();
        // The places are free again.
        let answer = unread_list(&fixture, &target, &lease).await;
        let attack = overrun(&fixture).await;
        assert!(arrives_whole(answer).await);
        attack.abort();
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn padded_streams_do_not_use_up_the_upload_memory() {
    timeout(Duration::from_secs(120), async {
        let mut fixture = start(Options::default()).await;
        let direct = format!("http://{}{}", fixture.addr, http_api::OHTTP_POST_PATH);
        let (target, sender) = (Peer::target(&fixture), Peer::sender(&mut fixture));
        let mut streams = Vec::new();
        // Together more than the 64 MiB all uploads share.
        for index in 0..15 {
            let name = format!("padding-{index}");
            let (joined, member) = fixture.add_member(&name);
            let peer = Peer {
                device: Arc::new(joined.device),
                credential: member.as_bytes().to_vec(),
                state: fixture.temp.0.join(&name),
                sessions: Vec::new(),
            };
            let mut opened = peer.raw(&fixture, "", http_api::OPEN_PATH, b"{}").await;
            let opened = json_reply(&mut opened).await;
            let lease = opened["lease"].as_str().unwrap();
            let size = 5 * 1024 * 1024 - 64 * 1024;
            let sealed = peer.sealed(&fixture, lease, http_api::STREAM_PATH, b"{}", size);
            let mut tcp = TcpStream::connect(fixture.addr).await.unwrap();
            tcp.write_all(&sealed).await.unwrap();
            assert_eq!(status(&mut tcp).await, "200", "stream {index}");
            streams.push(tcp);
        }
        let mut rx = target.online(&fixture, &direct, None, "poll").await;
        let mut tx = sender.online(&fixture, &direct, None, "poll").await;
        sender
            .send(&fixture, &mut tx, "roomy", &[b'x'; 300_000])
            .await;
        assert_eq!(next_message(&mut rx).await, "roomy");
        // The streams were still open all the while.
        for tcp in &streams {
            assert!(tcp.try_read(&mut [0; 4096]).map_or(true, |read| read > 0));
        }
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn control_requests_have_a_small_size_limit() {
    timeout(LONG, async {
        let mut fixture = start(Options::default()).await;
        let (target, lease, _tx) = raw_recipient(&mut fixture, 100).await;
        // The most a client ever sends still fits.
        let ids = |count: usize, id: &str| vec![id.to_owned(); count];
        let largest = http_api::PollRequest {
            acks: ids(512, &uuid::Uuid::new_v4().to_string()),
            max_items: Some(32),
            wait_ms: Some(100),
            max_deliveries: Some(128),
            paused: ids(http_api::MAX_PAUSED, &format!("claude/{}", "s".repeat(128))),
        };
        let largest = serde_json::to_vec(&largest).unwrap();
        let padded = [b"{".as_slice(), &[b' '; 70_000], b"}"].concat();
        for (path, body, expected) in [
            (http_api::POLL_PATH, &largest, "200"),
            (http_api::POLL_PATH, &padded, "413"),
            (http_api::STREAM_PATH, &padded, "413"),
            (http_api::ACK_PATH, &padded, "413"),
            (http_api::OPEN_PATH, &padded, "413"),
        ] {
            let mut reply = target.raw(&fixture, &lease, path, body).await;
            assert_eq!(status(&mut reply).await, expected, "{path}");
        }
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn only_a_signed_refusal_counts_as_an_admission_failure() {
    use crate::relay::client::OnboardingError;
    timeout(LONG, async {
        let fixture = start(Options::default()).await;
        let hop = hop(fixture.addr).await;
        let target = Peer::target(&fixture);
        let (url, gateway, task) = buffering_gateway(fixture.addr).await;
        let keys = format!("{url}{}", http_api::OHTTP_KEYS_PATH);
        let onboard = |relay: String, keys: Option<String>| {
            let (origin, pin) = (fixture.origin_url(), fixture.pin);
            let root = fixture.mesh.authority.root_spki();
            let (device, credential) = (target.device.clone(), &target.credential);
            async move {
                Client::request_credential_ohttp_for_test(
                    &origin,
                    pin,
                    root,
                    &device,
                    credential,
                    "renew",
                    &relay,
                    keys.as_deref(),
                )
                .await
            }
        };
        for status in [401, 403] {
            // The hop refuses, for example because of its own access rules.
            hop.faults.status.store(status, Ordering::SeqCst);
            assert!(matches!(
                target.dial(&fixture, &hop.url, None, "poll").await,
                Err(DialError::Transport)
            ));
            assert!(matches!(
                onboard(hop.url.clone(), None).await,
                Err(OnboardingError::Transport)
            ));
            // A gateway makes the refusal up, inside the encryption.
            gateway.inner_status.store(status, Ordering::SeqCst);
            assert!(matches!(
                target.dial(&fixture, &url, Some(&keys), "poll").await,
                Err(DialError::Transport)
            ));
            assert!(matches!(
                onboard(url.clone(), Some(keys.clone())).await,
                Err(OnboardingError::Transport)
            ));
        }
        hop.faults.status.store(0, Ordering::SeqCst);
        // The hop delivers `open` twice; the relay recognizes the replay.
        hop.faults.duplicate.store(true, Ordering::SeqCst);
        assert!(matches!(
            target.dial(&fixture, &hop.url, None, "poll").await,
            Err(DialError::Clock)
        ));
        hop.faults.duplicate.store(false, Ordering::SeqCst);
        // The relay itself refuses a credential of a mesh it does not serve.
        let other = fixture.temp.0.join("other-mesh");
        let other = RootAuthority::init(&other, "other", fixture.now(), VALIDITY).unwrap();
        assert!(matches!(
            Client::dial_ohttp_for_test(
                &fixture.origin_url(),
                fixture.pin,
                other.authority.root_spki(),
                Arc::new(other.device),
                other.credential.as_bytes(),
                false,
                &hop.url,
                None,
                "poll",
            )
            .await,
            Err(DialError::Admission)
        ));
        // Clocks more than five minutes apart.
        let skew = crate::relay::http_auth::CLOCK_SKEW_MS + 60_000;
        fixture.clock.manual().unwrap().advance(skew);
        assert!(matches!(
            target.dial(&fixture, &hop.url, None, "poll").await,
            Err(DialError::Clock)
        ));
        assert!(matches!(
            onboard(hop.url.clone(), None).await,
            Err(OnboardingError::Clock)
        ));
        task.abort();
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn onboarding_requests_waiting_for_a_silent_root_leave_rpcs_available() {
    timeout(LONG, async {
        let mut fixture = start(small(16, 16)).await;
        let url = format!("http://{}{}", fixture.addr, http_api::OHTTP_POST_PATH);
        let target = Peer::target(&fixture);
        let mut root = Client::dial_ohttp_for_test(
            &fixture.origin_url(),
            fixture.pin,
            fixture.mesh.authority.root_spki(),
            target.device.clone(),
            &target.credential,
            true,
            &url,
            None,
            "poll",
        )
        .await
        .unwrap();
        let mut waiting = tokio::task::JoinSet::new();
        for index in 0..40 {
            let (joined, member) = fixture.add_member(&format!("renewing-{index}"));
            let (origin, pin, url) = (fixture.origin_url(), fixture.pin, url.clone());
            let root = fixture.mesh.authority.root_spki().to_vec();
            waiting.spawn(async move {
                Client::request_credential_ohttp_for_test(
                    &origin,
                    pin,
                    &root,
                    &joined.device,
                    member.as_bytes(),
                    "renew",
                    &url,
                    None,
                )
                .await
                .is_ok()
            });
        }
        // Everything over the limit is refused at once; the rest waits.
        for _ in 0..24 {
            let refused = timeout(Duration::from_secs(8), waiting.join_next()).await;
            assert!(!refused.expect("a quick refusal").unwrap().unwrap());
        }
        let started = Instant::now();
        assert!(root.call(list()).await.is_ok());
        assert!(started.elapsed() < Duration::from_secs(2));
        // The root wakes up and answers what the relay kept for it.
        let mut answered = 0;
        while let Ok(push) = timeout(Duration::from_secs(1), root.next_push()).await {
            let Push::AuthorityRequest(request) = push.unwrap() else {
                continue;
            };
            let member = fixture
                .mesh
                .authority
                .renew(
                    &manifest::strict_base64(&request.presentation).unwrap(),
                    &manifest::strict_base64(&request.device_spki).unwrap(),
                    fixture.now(),
                    VALIDITY,
                )
                .unwrap();
            root.call(Request::AuthorityReply {
                v: VERSION,
                id: uuid::Uuid::new_v4().to_string(),
                request_id: request.request_id,
                member: Some(base64_encode(member.as_bytes())),
                error: None,
            })
            .await
            .unwrap();
            answered += 1;
        }
        let mut renewed = 0;
        while let Some(result) = waiting.join_next().await {
            renewed += usize::from(result.unwrap());
        }
        assert_eq!((answered, renewed), (16, 16));
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_rpc_over_quota_waits_instead_of_ending_the_session() {
    timeout(LONG, async {
        let fixture = start(Options {
            http_replay_cap: Some(6),
            ..Default::default()
        })
        .await;
        let hop = hop(fixture.addr).await;
        let target = Peer::target(&fixture);
        let mut client = target.online(&fixture, &hop.url, None, "poll").await;
        loop {
            let before = hop.faults.requests.load(Ordering::SeqCst);
            match timeout(Duration::from_secs(2), client.call(list())).await {
                Ok(result) => assert!(result.is_ok(), "the session ended over a quota"),
                Err(_) => {
                    let tries = hop.faults.requests.load(Ordering::SeqCst) - before;
                    assert!((3..=8).contains(&tries), "{tries} requests in two seconds");
                    break;
                }
            }
        }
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
        // The handshake window is also how long the relay keeps an idle
        // connection. The hop reuses its connection for every request, and a
        // round here takes as long as the store's commits do: with the 500 ms
        // of `small` the relay closed that connection under the next request.
        let mut fixture = start(Options {
            handshake: Some(Duration::from_secs(10)),
            ..small(2, 2)
        })
        .await;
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
            sessions: vec!["pi/third".into()],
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
