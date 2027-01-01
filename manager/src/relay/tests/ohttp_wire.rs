use super::*;
use crate::relay::client::{Client, DialError, OnboardingError, ValidatedDelivery};
use crate::relay::http_api;
use crate::relay::http_auth;
use crate::relay::manifest::{self, Publisher, Row};
use crate::relay::ohttp::{
    bhttp,
    key_config::{KeyConfig, KeyRing},
    rfc9458,
};
use crate::relay::serve::Options;
use crate::relay::store::recipient_receipt::{Binding, Status};
use crate::relay::submission::{Routing, Submission};
use crate::relay::wire::{Outcome, Push, Request, VERSION};
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::{CACHE_CONTROL, CONTENT_TYPE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request as HyperRequest, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const TARGET: &str = "pi/ohttp-target";
const SOURCE: &str = "pi/ohttp-source";
const BYTES: &[u8] = b"ohttp-e2ee-payload";

pub(crate) struct OhttpFixture {
    stop: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
    pub(crate) addr: SocketAddr,
    pub(crate) pin: [u8; 32],
    pub(crate) mesh: InitializedMesh,
    pub(crate) temp: TempDir,
    pub(crate) clock: Clock,
    pub(crate) key_ring: KeyRing,
    pub(super) faults: Arc<Faults>,
}

impl OhttpFixture {
    async fn start(http_lease_ttl: Option<Duration>) -> Self {
        Self::start_with(
            Options {
                plaintext_endpoints: true,
                http_lease_ttl,
                ..Default::default()
            },
            super::super::policy::InNetwork,
        )
        .await
    }

    pub(crate) async fn start_with<Z: super::super::policy::Authorizer>(
        options: Options,
        authorizer: Z,
    ) -> Self {
        let wall_now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let temp = TempDir::new();
        let mesh =
            RootAuthority::init(&temp.0.join("mesh"), "machine", wall_now, VALIDITY).unwrap();
        let root = mesh.authority.root_spki().to_vec();
        let mut tenants = super::super::policy::EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        let identity = independent_relay_identity();
        let pin = identity::mesh_id(identity.spki());
        let key_ring = KeyRing::single(KeyConfig::generate(1));
        let db = temp.0.join("relay.sqlite3");
        let clock = Clock::manual_for_test();
        // Align relay clock close to wall clock so HTTP v2 timestamp skew check accepts real client requests.
        clock.resume_at(wall_now);
        let store = SqliteStore::open(&db, clock.clone(), Policy::default())
            .await
            .unwrap();
        // Accepted sockets inherit the small buffer, so what a client does not
        // read stays with the relay instead of vanishing into the kernel.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_send_buffer_size(16 * 1024).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1024).unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let (obs, _events) = mpsc::channel(64);
        let faults = Arc::new(Faults::default());
        let task = tokio::spawn(serve::run_proxy_with_ohttp(
            listener,
            identity,
            Some(key_ring.clone()),
            (
                super::super::admission::Roots::new(vec![root]).unwrap(),
                super::super::policy::RelayPolicy::new(
                    super::super::policy::MemberAuthenticator,
                    authorizer,
                    tenants,
                ),
            ),
            store,
            clock.clone(),
            (
                Observer {
                    events: Some(obs),
                    faults: faults.clone(),
                    connect_grant_gate: Arc::new(Gate::default()),
                    request_gate: Arc::new(Gate::default()),
                    shutdown_gate: Arc::new(Gate::default()),
                    write_gate: Arc::new(Gate::default()),
                    lists: Default::default(),
                    lose_pushes: Default::default(),
                    accept_faults: None,
                },
                options,
            ),
            stopped,
        ));
        Self {
            stop,
            task,
            addr,
            pin,
            mesh,
            temp,
            clock,
            key_ring,
            faults,
        }
    }

    pub(crate) fn origin_url(&self) -> reqwest::Url {
        reqwest::Url::parse(&format!("http://{}/relay/v2", self.addr)).unwrap()
    }

    pub(crate) fn now(&self) -> u64 {
        self.clock.now_ms()
    }

    pub(crate) fn device_fp(&self) -> String {
        identity::fingerprint(self.mesh.device.spki())
    }

    pub(crate) fn add_member(
        &mut self,
        name: &str,
    ) -> (identity::JoinedMesh, identity::CredentialBytes) {
        let now = self.now();
        let invite = self
            .mesh
            .authority
            .create_invite(now, VALIDITY, vec![])
            .unwrap();
        let joined =
            identity::join_local(&self.temp.0.join(name), invite.expose_secret(), name, now)
                .unwrap();
        let member = self
            .mesh
            .authority
            .admit_first(
                joined.credential.as_bytes(),
                joined.device.spki(),
                now,
                VALIDITY,
            )
            .unwrap();
        (joined, member)
    }

    pub(crate) async fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.task.await.unwrap();
    }
}

/// Simulated Oblivious Relay (Topology A): blindly forwards POST bytes + Content-Type
/// to origin `/ohttp`, with an optional toggle to reject chunked OHTTP with 415.
async fn spawn_oblivious_relay(
    origin_addr: SocketAddr,
    reject_chunked: Arc<AtomicBool>,
) -> (SocketAddr, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let target = format!("http://{origin_addr}{}", http_api::OHTTP_POST_PATH);
    let client = crate::intercom::config::http_client().build().unwrap();
    tokio::spawn(async move {
        loop {
            let tcp = tokio::select! {
                _ = &mut stop_rx => break,
                res = listener.accept() => match res {
                    Ok((tcp, _)) => tcp,
                    Err(_) => break,
                }
            };
            let target = target.clone();
            let client = client.clone();
            let reject_chunked = reject_chunked.clone();
            tokio::spawn(async move {
                let io = TokioIo::new(tcp);
                let svc = service_fn(move |req: HyperRequest<Incoming>| {
                    let target = target.clone();
                    let client = client.clone();
                    let reject_chunked = reject_chunked.clone();
                    async move {
                        let ct = req
                            .headers()
                            .get(CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        if reject_chunked.load(Ordering::Relaxed)
                            && ct.starts_with(http_api::CT_OHTTP_CHUNKED_REQ)
                        {
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::UNSUPPORTED_MEDIA_TYPE)
                                    .body(Full::new(Bytes::new()).boxed_unsync())
                                    .unwrap(),
                            );
                        }
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let mut resp = client
                            .post(&target)
                            .header(CONTENT_TYPE, &ct)
                            .body(body)
                            .send()
                            .await
                            .unwrap();
                        let status = StatusCode::from_u16(resp.status().as_u16()).unwrap();
                        let resp_ct = resp
                            .headers()
                            .get(CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("application/octet-stream")
                            .to_string();
                        // Forward as it arrives; a stream stays open while idle.
                        let (tx, rx) = mpsc::channel(4);
                        tokio::spawn(async move {
                            while let Ok(Some(bytes)) = resp.chunk().await {
                                if tx.send(Ok(Frame::data(bytes))).await.is_err() {
                                    return;
                                }
                            }
                        });
                        let stream = futures_util::stream::unfold(rx, |mut rx| async {
                            rx.recv().await.map(|frame| (frame, rx))
                        });
                        Ok(Response::builder()
                            .status(status)
                            .header(CONTENT_TYPE, resp_ct)
                            .header(CACHE_CONTROL, "private, no-store")
                            .body(StreamBody::new(stream).boxed_unsync())
                            .unwrap())
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (addr, stop_tx)
}

/// Simulated Edge OHTTP Gateway (Topology B): serves `/.well-known/ohttp-gateway`,
/// decapsulates `message/ohttp-req`, forwards plain HTTP to origin `/relay/v2/*`,
/// and re-encapsulates the response.
async fn spawn_edge_gateway(origin_addr: SocketAddr) -> (SocketAddr, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let ring = KeyRing::single(KeyConfig::generate(9));
    let client = crate::intercom::config::http_client().build().unwrap();
    tokio::spawn(async move {
        loop {
            let tcp = tokio::select! {
                _ = &mut stop_rx => break,
                res = listener.accept() => match res {
                    Ok((tcp, _)) => tcp,
                    Err(_) => break,
                }
            };
            let ring = ring.clone();
            let client = client.clone();
            tokio::spawn(async move {
                let io = TokioIo::new(tcp);
                let svc = service_fn(move |req: HyperRequest<Incoming>| {
                    let ring = ring.clone();
                    let client = client.clone();
                    async move {
                        if req.method() == Method::GET
                            && req.uri().path() == http_api::OHTTP_KEYS_PATH
                        {
                            let list = ring.encode_public_list().unwrap();
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, http_api::CT_OHTTP_KEYS)
                                    .body(Full::new(Bytes::from(list)))
                                    .unwrap(),
                            );
                        }
                        let ct = req
                            .headers()
                            .get(CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        if ct.starts_with(http_api::CT_OHTTP_CHUNKED_REQ) {
                            return Ok(Response::builder()
                                .status(StatusCode::UNSUPPORTED_MEDIA_TYPE)
                                .body(Full::new(Bytes::new()))
                                .unwrap());
                        }
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let (plain, server) =
                            rfc9458::ServerExchange::decapsulate(&ring, &body).unwrap();
                        let bhttp_req = bhttp::decode_request(&plain).unwrap();
                        let url = format!("http://{origin_addr}{}", bhttp_req.path);
                        let mut out = client.post(&url).body(bhttp_req.content);
                        for field in &bhttp_req.headers {
                            out = out.header(field.name.as_str(), field.value.as_slice());
                        }
                        let resp = out.send().await.unwrap();
                        let status = resp.status().as_u16();
                        let mut headers = Vec::new();
                        for (k, v) in resp.headers() {
                            let name = k.as_str().to_ascii_lowercase();
                            if !matches!(
                                name.as_str(),
                                "content-length" | "transfer-encoding" | "connection"
                            ) {
                                headers.push(bhttp::Field {
                                    name,
                                    value: v.as_bytes().to_vec(),
                                });
                            }
                        }
                        let content = resp.bytes().await.unwrap().to_vec();
                        let bhttp_resp = bhttp::BhttpResponse {
                            status,
                            headers,
                            content,
                        };
                        let encoded = bhttp::encode_response(&bhttp_resp).unwrap();
                        let wire = server.encapsulate_response(&encoded).unwrap();
                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header(CONTENT_TYPE, http_api::CT_OHTTP_RES)
                            .body(Full::new(Bytes::from(wire)))
                            .unwrap())
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (addr, stop_tx)
}

async fn run_e2e_send_deliver_receipt(
    fixture: &mut OhttpFixture,
    relay_url: &str,
    gateway_url: Option<&str>,
    streaming: &str,
    expected_label: &str,
) {
    let now = fixture.now();
    let (sender, sender_member) = fixture.add_member("sender");
    let sender_device = Arc::new(sender.device);
    let rx_device = Arc::new(DeviceIdentity::load(&fixture.temp.0.join("mesh")).unwrap());
    let mut tx = Client::dial_ohttp_for_test(
        &fixture.origin_url(),
        fixture.pin,
        fixture.mesh.authority.root_spki(),
        Arc::clone(&sender_device),
        sender_member.as_bytes(),
        false,
        relay_url,
        gateway_url,
        streaming,
    )
    .await
    .unwrap();
    let mut rx = Client::dial_ohttp_for_test(
        &fixture.origin_url(),
        fixture.pin,
        fixture.mesh.authority.root_spki(),
        Arc::clone(&rx_device),
        fixture.mesh.credential.as_bytes(),
        false,
        relay_url,
        gateway_url,
        streaming,
    )
    .await
    .unwrap();
    let root = fixture.mesh.authority.root_spki();
    for (client, device, credential, session, dir) in [
        (
            &mut tx,
            &*sender_device,
            sender_member.as_bytes(),
            SOURCE,
            "sender",
        ),
        (
            &mut rx,
            &*rx_device,
            fixture.mesh.credential.as_bytes(),
            TARGET,
            "mesh",
        ),
    ] {
        let manifest = Publisher {
            state: &fixture.temp.0.join(dir),
            root,
            device,
            credential,
        }
        .publish(
            now,
            now + 60_000,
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
            client
                .call(Request::Snapshot {
                    v: VERSION,
                    id: uuid::Uuid::new_v4().to_string(),
                    member: base64_encode(credential),
                    manifest: base64_encode(&manifest),
                })
                .await
                .unwrap(),
            Outcome::Snapshot { applied, conflicts }
                if applied == [session] && conflicts.is_empty()
        ));
    }
    let msg_id = format!("ohttp-{}", uuid::Uuid::new_v4());
    let routing = Routing {
        message_id: msg_id.clone(),
        expected_recipient_device_id: fixture.device_fp(),
        to_session: TARGET.into(),
        from_session: Some(SOURCE.into()),
        reply_to: Some(SOURCE.into()),
        from_mode: "prompting".into(),
        created_at_ms: now + 1,
        expires_at_ms: now + VALIDITY + 1,
    };
    let submission = Submission::sign(
        root,
        &sender_device,
        sender_member.as_bytes(),
        routing,
        BYTES,
    )
    .unwrap();
    let opaque = manifest::strict_base64(&submission.opaque).unwrap();
    assert!(matches!(
        tx.call(Request::Send {
            v: VERSION,
            id: uuid::Uuid::new_v4().to_string(),
            submission,
        })
        .await
        .unwrap(),
        Outcome::Accepted { message_id, status, deduplicated: false }
            if message_id == msg_id && matches!(status.as_str(), "queued" | "accepted")
    ));

    let Push::Deliver(delivery) = rx.next_push().await.unwrap() else {
        panic!("expected Deliver push");
    };
    assert_eq!(rx.transport_label(), expected_label);
    let validated = ValidatedDelivery::verify(delivery, root, &rx_device, TARGET, now + 2).unwrap();
    assert_eq!(validated.opaque, opaque);
    assert_eq!(validated.fixture_bytes, BYTES);

    let binding = Binding {
        root: identity::fingerprint(root),
        origin_device_id: validated.origin.clone(),
        recipient_device_id: fixture.device_fp(),
        to_session: TARGET.into(),
        message_id: msg_id.clone(),
        envelope_commitment: manifest::digest(&opaque),
    };
    let proof = binding.sign(&rx_device, Status::Delivered).unwrap();
    assert!(matches!(
        rx.call(Request::Receipt {
            v: VERSION,
            id: uuid::Uuid::new_v4().to_string(),
            origin_device_id: binding.origin_device_id.clone(),
            message_id: msg_id.clone(),
            status: Status::Delivered.as_str().into(),
            proof: base64_encode(&proof),
        })
        .await
        .unwrap(),
        Outcome::ReceiptAck { message_id, status } if message_id == msg_id && status == Status::Delivered.as_str()
    ));

    let Push::Receipt(receipt) = tx.next_push().await.unwrap() else {
        panic!("expected Receipt push");
    };
    assert_eq!(receipt.message_id, msg_id);
    assert_eq!(receipt.status, Status::Delivered.as_str());
    assert_eq!(tx.transport_label(), expected_label);
}

#[tokio::test]
async fn ohttp_topology_a_chunked_streaming_e2e() {
    timeout(TEST_LIMIT, async {
        let mut fixture = OhttpFixture::start(None).await;
        let (relay_addr, relay_stop) =
            spawn_oblivious_relay(fixture.addr, Arc::new(AtomicBool::new(false))).await;
        let relay_url = format!("http://{relay_addr}/");
        run_e2e_send_deliver_receipt(&mut fixture, &relay_url, None, "auto", "ohttp-chunked").await;
        let _ = relay_stop.send(());
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ohttp_topology_a_415_fallback_to_poll_e2e() {
    timeout(TEST_LIMIT, async {
        let mut fixture = OhttpFixture::start(None).await;
        let (relay_addr, relay_stop) =
            spawn_oblivious_relay(fixture.addr, Arc::new(AtomicBool::new(true))).await;
        let relay_url = format!("http://{relay_addr}/");
        run_e2e_send_deliver_receipt(&mut fixture, &relay_url, None, "auto", "ohttp-poll").await;
        let _ = relay_stop.send(());
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ohttp_topology_b_edge_gateway_e2e() {
    timeout(TEST_LIMIT, async {
        let mut fixture = OhttpFixture::start(None).await;
        let (gw_addr, gw_stop) = spawn_edge_gateway(fixture.addr).await;
        let relay_url = format!("http://{gw_addr}/");
        let gw_url = format!("http://{gw_addr}{}", http_api::OHTTP_KEYS_PATH);
        run_e2e_send_deliver_receipt(
            &mut fixture,
            &relay_url,
            Some(&gw_url),
            "auto",
            "ohttp-poll",
        )
        .await;
        let _ = gw_stop.send(());
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ohttp_onboarding_first_and_renew() {
    timeout(TEST_LIMIT, async {
        let mut fixture = OhttpFixture::start(None).await;
        let (relay_addr, relay_stop) =
            spawn_oblivious_relay(fixture.addr, Arc::new(AtomicBool::new(false))).await;
        let relay_url = format!("http://{relay_addr}/");
        let now = fixture.now();
        let root_device = Arc::new(DeviceIdentity::load(&fixture.temp.0.join("mesh")).unwrap());
        let mut root_client = Client::dial_ohttp_for_test(
            &fixture.origin_url(),
            fixture.pin,
            fixture.mesh.authority.root_spki(),
            Arc::clone(&root_device),
            fixture.mesh.credential.as_bytes(),
            true,
            &relay_url,
            None,
            "poll",
        )
        .await
        .unwrap();

        let invite = fixture
            .mesh
            .authority
            .create_invite(now, VALIDITY, vec![])
            .unwrap();
        let joined = identity::join_local(
            &fixture.temp.0.join("leaf-ohttp"),
            invite.expose_secret(),
            "leaf",
            now,
        )
        .unwrap();

        // Spawn root authority responder.
        let root_spki = fixture.mesh.authority.root_spki().to_vec();
        let mut authority = RootAuthority::load(&fixture.temp.0.join("mesh")).unwrap();
        let responder = tokio::spawn(async move {
            for _ in 0..2 {
                let Push::AuthorityRequest(req) = root_client.next_push().await.unwrap() else {
                    panic!("expected AuthorityRequest");
                };
                let dev_spki = manifest::strict_base64(&req.device_spki).unwrap();
                let pres = manifest::strict_base64(&req.presentation).unwrap();
                let issued = if req.kind == "first" {
                    authority
                        .admit_first(&pres, &dev_spki, now, VALIDITY)
                        .unwrap()
                } else {
                    authority.renew(&pres, &dev_spki, now, VALIDITY).unwrap()
                };
                root_client
                    .call(Request::AuthorityReply {
                        v: VERSION,
                        id: uuid::Uuid::new_v4().to_string(),
                        request_id: req.request_id,
                        member: Some(base64_encode(issued.as_bytes())),
                        error: None,
                    })
                    .await
                    .unwrap();
            }
        });

        let first_cred = Client::request_credential_ohttp_for_test(
            &fixture.origin_url(),
            fixture.pin,
            &root_spki,
            &joined.device,
            joined.credential.as_bytes(),
            "first",
            &relay_url,
            None,
        )
        .await
        .unwrap();
        assert!(identity::verify(&root_spki, Some(&first_cred), joined.device.spki(), now).is_ok());

        // Mint an expired member credential now that `admit_first` registered the device.
        let expired_cred = fixture
            .mesh
            .authority
            .issue_for(joined.device.spki(), now - VALIDITY, VALIDITY)
            .unwrap();
        let renewed = Client::request_credential_ohttp_for_test(
            &fixture.origin_url(),
            fixture.pin,
            &root_spki,
            &joined.device,
            expired_cred.as_bytes(),
            "renew",
            &relay_url,
            None,
        )
        .await
        .unwrap();
        assert!(identity::verify(&root_spki, Some(&renewed), joined.device.spki(), now).is_ok());

        responder.await.unwrap();
        let _ = relay_stop.send(());
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ohttp_security_boundaries() {
    timeout(TEST_LIMIT, async {
        let fixture = OhttpFixture::start(None).await;
        let (relay_addr, relay_stop) =
            spawn_oblivious_relay(fixture.addr, Arc::new(AtomicBool::new(false))).await;
        let relay_url = format!("http://{relay_addr}/");
        let dev = Arc::new(DeviceIdentity::load(&fixture.temp.0.join("mesh")).unwrap());

        // 1. Wrong SPKI pin -> DialError::Pin / OnboardingError::Pin.
        let wrong_pin = [0xAA_u8; 32];
        assert!(matches!(
            Client::dial_ohttp_for_test(
                &fixture.origin_url(),
                wrong_pin,
                fixture.mesh.authority.root_spki(),
                Arc::clone(&dev),
                fixture.mesh.credential.as_bytes(),
                false,
                &relay_url,
                None,
                "poll",
            )
            .await,
            Err(DialError::Pin)
        ));
        assert!(matches!(
            Client::request_credential_ohttp_for_test(
                &fixture.origin_url(),
                wrong_pin,
                fixture.mesh.authority.root_spki(),
                &dev,
                fixture.mesh.credential.as_bytes(),
                "renew",
                &relay_url,
                None,
            )
            .await,
            Err(OnboardingError::Pin)
        ));

        let http = crate::intercom::config::http_client().build().unwrap();
        let key_cfg = fixture.key_ring.get(1).unwrap().clone();
        let ohttp_post = format!("http://{}{}", fixture.addr, http_api::OHTTP_POST_PATH);

        // 2. Wrong Content-Type -> 415.
        let resp = http
            .post(&ohttp_post)
            .header(CONTENT_TYPE, "application/json")
            .body(b"{}".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 415);

        // 3. Oversize message/ohttp-req body (> 1 MiB) -> 413.
        let big = vec![0_u8; http_api::MAX_OHTTP_REQ_BODY + 1];
        let resp = http
            .post(&ohttp_post)
            .header(CONTENT_TYPE, http_api::CT_OHTTP_REQ)
            .body(big)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 413);

        // 4. SSRF inner BHTTP path (/relay/v1, /etc/passwd, GET /relay/v2/rpc) -> 403.
        for (method, path) in [
            ("POST", "/relay/v1"),
            ("POST", "/etc/passwd"),
            ("GET", "/relay/v2/rpc"),
        ] {
            let bhttp_req = bhttp::encode_request(&bhttp::BhttpRequest {
                method: method.into(),
                scheme: "https".into(),
                authority: "relay.example".into(),
                path: path.into(),
                headers: vec![],
                content: vec![],
            })
            .unwrap();
            let (enc, _ex) = rfc9458::ClientExchange::encapsulate(&key_cfg, &bhttp_req).unwrap();
            let resp = http
                .post(&ohttp_post)
                .header(CONTENT_TYPE, http_api::CT_OHTTP_REQ)
                .body(enc)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), 403, "{method} {path} must be 403");
        }

        // 5. Replayed client nonce -> inner 401.
        let root_fp = identity::fingerprint(fixture.mesh.authority.root_spki());
        let ts = fixture.now();
        let nonce = http_auth::random_nonce().unwrap();
        let body = b"{}";
        let sig = http_auth::sign_request(
            &dev,
            &fixture.pin,
            "POST",
            http_api::OPEN_PATH,
            &root_fp,
            fixture.mesh.credential.as_bytes(),
            ts,
            &nonce,
            body,
            "",
            false,
            "",
        )
        .unwrap();
        let send_signed = || {
            let bhttp_req = bhttp::encode_request(&bhttp::BhttpRequest {
                method: "POST".into(),
                scheme: "http".into(),
                authority: fixture.addr.to_string(),
                path: http_api::OPEN_PATH.into(),
                headers: vec![
                    bhttp::Field {
                        name: http_api::HDR_ROOT.as_str().into(),
                        value: root_fp.as_bytes().to_vec(),
                    },
                    bhttp::Field {
                        name: http_api::HDR_MEMBER.as_str().into(),
                        value: http_auth::encode_b64(fixture.mesh.credential.as_bytes())
                            .into_bytes(),
                    },
                    bhttp::Field {
                        name: http_api::HDR_TS.as_str().into(),
                        value: ts.to_string().into_bytes(),
                    },
                    bhttp::Field {
                        name: http_api::HDR_NONCE.as_str().into(),
                        value: http_auth::encode_b64(&nonce).into_bytes(),
                    },
                    bhttp::Field {
                        name: http_api::HDR_CLIENT_SIG.as_str().into(),
                        value: http_auth::encode_b64(&sig).into_bytes(),
                    },
                ],
                content: body.to_vec(),
            })
            .unwrap();
            let (enc, ex) = rfc9458::ClientExchange::encapsulate(&key_cfg, &bhttp_req).unwrap();
            let http = http.clone();
            let ohttp_post = ohttp_post.clone();
            async move {
                let resp = http
                    .post(&ohttp_post)
                    .header(CONTENT_TYPE, http_api::CT_OHTTP_REQ)
                    .body(enc)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(resp.status().as_u16(), 200);
                let plain = ex.open_response(&resp.bytes().await.unwrap()).unwrap();
                bhttp::decode_response(&plain).unwrap().status
            }
        };
        assert_eq!(send_signed().await, 200);
        // A replay says nothing about membership, so it is not a `401`.
        assert_eq!(send_signed().await, 425);

        let _ = relay_stop.send(());
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ohttp_tampered_response_signature_rejected_as_pin_error() {
    timeout(TEST_LIMIT, async {
        let fixture = OhttpFixture::start(None).await;
        // Tamper by serving an edge gateway that rewrites x-relay-sig on every response.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = listener.local_addr().unwrap();
        let origin_addr = fixture.addr;
        let ring = KeyRing::single(KeyConfig::generate(12));
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let client = crate::intercom::config::http_client().build().unwrap();
        tokio::spawn(async move {
            loop {
                let tcp = tokio::select! {
                    _ = &mut stop_rx => break,
                    res = listener.accept() => match res {
                        Ok((tcp, _)) => tcp,
                        Err(_) => break,
                    }
                };
                let ring = ring.clone();
                let client = client.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(tcp);
                    let svc = service_fn(move |req: HyperRequest<Incoming>| {
                        let ring = ring.clone();
                        let client = client.clone();
                        async move {
                            if req.method() == Method::GET {
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header(CONTENT_TYPE, http_api::CT_OHTTP_KEYS)
                                        .body(Full::new(Bytes::from(
                                            ring.encode_public_list().unwrap(),
                                        )))
                                        .unwrap(),
                                );
                            }
                            let body = req.into_body().collect().await.unwrap().to_bytes();
                            let (plain, server) =
                                rfc9458::ServerExchange::decapsulate(&ring, &body).unwrap();
                            let bhttp_req = bhttp::decode_request(&plain).unwrap();
                            let url = format!("http://{origin_addr}{}", bhttp_req.path);
                            let mut out = client.post(&url).body(bhttp_req.content);
                            for field in &bhttp_req.headers {
                                out = out.header(field.name.as_str(), field.value.as_slice());
                            }
                            let resp = out.send().await.unwrap();
                            let status = resp.status().as_u16();
                            let mut headers = Vec::new();
                            for (k, v) in resp.headers() {
                                let name = k.as_str().to_ascii_lowercase();
                                if name == http_api::HDR_RELAY_SIG.as_str() {
                                    headers.push(bhttp::Field {
                                        name,
                                        value: http_auth::encode_b64(&[0_u8; 64]).into_bytes(),
                                    });
                                } else if !matches!(
                                    name.as_str(),
                                    "content-length" | "transfer-encoding" | "connection"
                                ) {
                                    headers.push(bhttp::Field {
                                        name,
                                        value: v.as_bytes().to_vec(),
                                    });
                                }
                            }
                            let content = resp.bytes().await.unwrap().to_vec();
                            let enc = bhttp::encode_response(&bhttp::BhttpResponse {
                                status,
                                headers,
                                content,
                            })
                            .unwrap();
                            Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, http_api::CT_OHTTP_RES)
                                .body(Full::new(Bytes::from(
                                    server.encapsulate_response(&enc).unwrap(),
                                )))
                                .unwrap())
                        }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });
        let dev = Arc::new(DeviceIdentity::load(&fixture.temp.0.join("mesh")).unwrap());
        let relay_url = format!("http://{gw_addr}/");
        let gw_url = format!("http://{gw_addr}{}", http_api::OHTTP_KEYS_PATH);
        assert!(matches!(
            Client::dial_ohttp_for_test(
                &fixture.origin_url(),
                fixture.pin,
                fixture.mesh.authority.root_spki(),
                dev,
                fixture.mesh.credential.as_bytes(),
                false,
                &relay_url,
                Some(&gw_url),
                "poll",
            )
            .await,
            Err(DialError::Pin)
        ));
        let _ = stop_tx.send(());
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ohttp_unacked_delivery_redelivered_after_lease_ttl() {
    timeout(Duration::from_secs(20), async {
        let mut fixture = OhttpFixture::start(Some(Duration::from_secs(3))).await;
        let now = fixture.now();
        let (sender, sender_member) = fixture.add_member("sender");
        let root = fixture.mesh.authority.root_spki();
        let http = crate::intercom::config::http_client().build().unwrap();
        let key_cfg = fixture.key_ring.get(1).unwrap().clone();
        let ohttp_post = format!("http://{}{}", fixture.addr, http_api::OHTTP_POST_PATH);

        let raw_post =
            |device: &DeviceIdentity, cred: &[u8], lease: &str, path: &str, body: Vec<u8>| {
                let root_fp = identity::fingerprint(root);
                let ts = fixture.now();
                let nonce = http_auth::random_nonce().unwrap();
                let sig = http_auth::sign_request(
                    device,
                    &fixture.pin,
                    "POST",
                    path,
                    &root_fp,
                    cred,
                    ts,
                    &nonce,
                    &body,
                    "",
                    false,
                    lease,
                )
                .unwrap();
                let bhttp_req = bhttp::encode_request(&bhttp::BhttpRequest {
                    method: "POST".into(),
                    scheme: "http".into(),
                    authority: fixture.addr.to_string(),
                    path: path.into(),
                    headers: vec![
                        bhttp::Field {
                            name: http_api::HDR_ROOT.as_str().into(),
                            value: root_fp.as_bytes().to_vec(),
                        },
                        bhttp::Field {
                            name: http_api::HDR_MEMBER.as_str().into(),
                            value: http_auth::encode_b64(cred).into_bytes(),
                        },
                        bhttp::Field {
                            name: http_api::HDR_TS.as_str().into(),
                            value: ts.to_string().into_bytes(),
                        },
                        bhttp::Field {
                            name: http_api::HDR_NONCE.as_str().into(),
                            value: http_auth::encode_b64(&nonce).into_bytes(),
                        },
                        bhttp::Field {
                            name: http_api::HDR_CLIENT_SIG.as_str().into(),
                            value: http_auth::encode_b64(&sig).into_bytes(),
                        },
                        bhttp::Field {
                            name: http_api::HDR_LEASE.as_str().into(),
                            value: lease.as_bytes().to_vec(),
                        },
                    ],
                    content: body,
                })
                .unwrap();
                let (enc, ex) = rfc9458::ClientExchange::encapsulate(&key_cfg, &bhttp_req).unwrap();
                let http = http.clone();
                let ohttp_post = ohttp_post.clone();
                async move {
                    let resp = http
                        .post(&ohttp_post)
                        .header(CONTENT_TYPE, http_api::CT_OHTTP_REQ)
                        .body(enc)
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(resp.status().as_u16(), 200);
                    let plain = ex.open_response(&resp.bytes().await.unwrap()).unwrap();
                    bhttp::decode_response(&plain).unwrap()
                }
            };

        let open = |device, cred| {
            let opened = raw_post(device, cred, "", http_api::OPEN_PATH, b"{}".to_vec());
            async move {
                let opened = opened.await;
                assert_eq!(opened.status, 200);
                serde_json::from_slice::<http_api::OpenResponse>(&opened.content)
                    .unwrap()
                    .lease
            }
        };
        let sender_lease = open(&sender.device, sender_member.as_bytes()).await;
        let lease = open(&fixture.mesh.device, fixture.mesh.credential.as_bytes()).await;

        // Publish recipient and sender snapshots.
        for (dev, cred, lease, session, dir) in [
            (
                &sender.device,
                sender_member.as_bytes(),
                &sender_lease,
                SOURCE,
                "sender",
            ),
            (
                &fixture.mesh.device,
                fixture.mesh.credential.as_bytes(),
                &lease,
                TARGET,
                "mesh",
            ),
        ] {
            let manifest = Publisher {
                state: &fixture.temp.0.join(dir),
                root,
                device: dev,
                credential: cred,
            }
            .publish(
                now,
                now + 60_000,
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
            let body = serde_json::to_vec(&Request::Snapshot {
                v: VERSION,
                id: uuid::Uuid::new_v4().to_string(),
                member: base64_encode(cred),
                manifest: base64_encode(&manifest),
            })
            .unwrap();
            assert_eq!(
                raw_post(dev, cred, lease, http_api::RPC_PATH, body)
                    .await
                    .status,
                200
            );
        }

        // Send a message.
        let submission = Submission::sign(
            root,
            &sender.device,
            sender_member.as_bytes(),
            Routing {
                message_id: "ttl-redeliver-1".into(),
                expected_recipient_device_id: fixture.device_fp(),
                to_session: TARGET.into(),
                from_session: Some(SOURCE.into()),
                reply_to: Some(SOURCE.into()),
                from_mode: "prompting".into(),
                created_at_ms: now + 1,
                expires_at_ms: now + VALIDITY + 1,
            },
            BYTES,
        )
        .unwrap();
        let send_body = serde_json::to_vec(&Request::Send {
            v: VERSION,
            id: uuid::Uuid::new_v4().to_string(),
            submission,
        })
        .unwrap();
        assert_eq!(
            raw_post(
                &sender.device,
                sender_member.as_bytes(),
                &sender_lease,
                http_api::RPC_PATH,
                send_body
            )
            .await
            .status,
            200
        );

        // First poll receives item but deliberately does NOT ack it.
        let poll_body = serde_json::to_vec(&http_api::PollRequest {
            acks: vec![],
            max_items: Some(1),
            wait_ms: Some(1000),
            ..Default::default()
        })
        .unwrap();
        let first = raw_post(
            &fixture.mesh.device,
            fixture.mesh.credential.as_bytes(),
            &lease,
            http_api::POLL_PATH,
            poll_body.clone(),
        )
        .await;
        assert_eq!(first.status, 200);
        let first_parsed: http_api::PollResponse = serde_json::from_slice(&first.content).unwrap();
        assert_eq!(first_parsed.items.len(), 1);
        assert!(first_parsed.items[0].ack_id.is_some());

        // Past the 3 s lease TTL plus the 1 s maintenance interval. Only waiting
        // too briefly could break this, and no request runs meanwhile.
        tokio::time::sleep(Duration::from_millis(5500)).await;

        // The swept lease is refused with a signed, distinguishable status.
        let swept = raw_post(
            &fixture.mesh.device,
            fixture.mesh.credential.as_bytes(),
            &lease,
            http_api::POLL_PATH,
            poll_body.clone(),
        )
        .await;
        assert_eq!(swept.status, 409);
        assert!(swept
            .headers
            .iter()
            .any(|field| field.name == http_api::HDR_RELAY_SIG.as_str()));
        let lease = open(&fixture.mesh.device, fixture.mesh.credential.as_bytes()).await;

        // Reconnect flow republishes the recipient's Snapshot on the fresh lease.
        let reconnect_manifest = Publisher {
            state: &fixture.temp.0.join("mesh"),
            root,
            device: &fixture.mesh.device,
            credential: fixture.mesh.credential.as_bytes(),
        }
        .publish(
            fixture.now(),
            fixture.now() + 60_000,
            vec![Row {
                id: TARGET.into(),
                name: None,
                harness: "pi".into(),
                cwd: None,
                plaintext: None,
                endpoint: None,
            }],
            None,
        )
        .unwrap();
        let snap_body = serde_json::to_vec(&Request::Snapshot {
            v: VERSION,
            id: uuid::Uuid::new_v4().to_string(),
            member: base64_encode(fixture.mesh.credential.as_bytes()),
            manifest: base64_encode(&reconnect_manifest),
        })
        .unwrap();
        assert_eq!(
            raw_post(
                &fixture.mesh.device,
                fixture.mesh.credential.as_bytes(),
                &lease,
                http_api::RPC_PATH,
                snap_body
            )
            .await
            .status,
            200
        );

        let second = raw_post(
            &fixture.mesh.device,
            fixture.mesh.credential.as_bytes(),
            &lease,
            http_api::POLL_PATH,
            poll_body,
        )
        .await;
        assert_eq!(second.status, 200);
        let second_parsed: http_api::PollResponse =
            serde_json::from_slice(&second.content).unwrap();
        assert_eq!(
            second_parsed.items.len(),
            1,
            "unacked delivery must be redelivered after lease TTL expiry"
        );

        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[test]
fn ohttp_keys_file_persists_with_private_mode() {
    let temp = TempDir::new();
    let path = temp.0.join("ohttp-keys.bin");
    let first = KeyRing::load_or_generate(&path).unwrap();
    let reloaded = KeyRing::load_or_generate(&path).unwrap();
    assert_eq!(
        first.encode_public_list().unwrap(),
        reloaded.encode_public_list().unwrap()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[cfg(unix)]
#[test]
fn creating_ohttp_keys_leaves_a_shared_config_directory_readable() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new();
    std::fs::set_permissions(&temp.0, std::fs::Permissions::from_mode(0o755)).unwrap();
    KeyRing::load_or_generate(&temp.0.join("ohttp-keys.bin")).unwrap();
    let mode = std::fs::metadata(&temp.0).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755);
}
