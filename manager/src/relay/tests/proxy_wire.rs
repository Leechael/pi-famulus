use super::*;
use crate::intercom::mesh::handshake::client_plain_websocket_upgrade;
use crate::relay::client::{Client, DialError, OnboardingError, ValidatedDelivery};
use crate::relay::manifest::{self, Publisher, Row};
use crate::relay::serve::{Limits, Options};
use crate::relay::store::recipient_receipt::{Binding, Status};
use crate::relay::submission::{Routing, Submission};
use crate::relay::wire::{Authority, Outcome, Push, Request, VERSION};
use tokio::io::AsyncWriteExt;
use tokio_tungstenite::tungstenite::Message;

const TARGET: &str = "pi/target";
const SOURCE: &str = "pi/source";
const BYTES: &[u8] = b"proxy-payload";

fn host(addr: std::net::SocketAddr) -> String {
    addr.to_string()
}

async fn connect_proxy(fixture: &Fixture) -> Client {
    Client::dial_proxy_plain(
        fixture.addr,
        fixture.pin,
        fixture.mesh.authority.root_spki(),
        &fixture.mesh.device,
        fixture.mesh.credential.as_bytes(),
        &host(fixture.addr),
    )
    .await
    .unwrap()
}

fn request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[tokio::test]
async fn proxy_ws_delivers_and_acks() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start_proxy().await;
        let (sender, member) = super::delivery_wire::add_member(&mut fixture, "sender");
        let mut tx = Client::dial_proxy_plain(
            fixture.addr,
            fixture.pin,
            fixture.mesh.authority.root_spki(),
            &sender.device,
            member.as_bytes(),
            &host(fixture.addr),
        )
        .await
        .unwrap();
        let mut rx = connect_proxy(&fixture).await;
        let root = fixture.mesh.authority.root_spki();
        for (client, device, credential, session, dir) in [
            (&mut tx, &sender.device, member.as_bytes(), SOURCE, "sender"),
            (
                &mut rx,
                &fixture.mesh.device,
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
                client
                    .call(Request::Snapshot {
                        v: VERSION,
                        id: request_id(),
                        member: base64_encode(credential),
                        manifest: base64_encode(&manifest),
                    })
                    .await
                    .unwrap(),
                Outcome::Snapshot { applied, conflicts }
                    if applied == [session] && conflicts.is_empty()
            ));
        }
        let routing = Routing {
            message_id: "proxy-1".into(),
            expected_recipient_device_id: fixture.device(),
            to_session: TARGET.into(),
            from_session: Some(SOURCE.into()),
            reply_to: Some(SOURCE.into()),
            from_mode: "prompting".into(),
            created_at_ms: NOW + 1,
            expires_at_ms: NOW + VALIDITY + 1,
        };
        let submission =
            Submission::sign(root, &sender.device, member.as_bytes(), routing, BYTES).unwrap();
        let opaque = manifest::strict_base64(&submission.opaque).unwrap();
        let binding = Binding {
            root: fixture.root(),
            origin_device_id: identity::fingerprint(sender.device.spki()),
            recipient_device_id: fixture.device(),
            to_session: TARGET.into(),
            message_id: "proxy-1".into(),
            envelope_commitment: manifest::digest(&opaque),
        };
        assert!(matches!(
            tx.call(Request::Send {
                v: VERSION,
                id: request_id(),
                submission,
            })
            .await
            .unwrap(),
            Outcome::Accepted { message_id, deduplicated: false, .. } if message_id == "proxy-1"
        ));
        let Push::Deliver(delivery) = rx.next_push().await.unwrap() else {
            panic!("expected delivery");
        };
        let got =
            ValidatedDelivery::verify(delivery, root, &fixture.mesh.device, TARGET, NOW).unwrap();
        let proof = binding
            .sign(&fixture.mesh.device, Status::Delivered)
            .unwrap();
        assert!(matches!(
            rx.call(Request::Receipt {
                v: VERSION,
                id: request_id(),
                origin_device_id: binding.origin_device_id.clone(),
                message_id: binding.message_id.clone(),
                status: Status::Delivered.as_str().into(),
                proof: base64_encode(&proof),
            })
            .await
            .unwrap(),
            Outcome::ReceiptAck { .. }
        ));
        let Push::Receipt(push) = tx.next_push().await.unwrap() else {
            panic!("expected receipt");
        };
        assert_eq!(push.authority, Authority::Recipient);
        assert_eq!(push.message_id, binding.message_id);
        let _ = got;
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn proxy_rejects_wrong_pin_and_flipped_authority() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start_proxy().await;
        let mut wrong = fixture.pin;
        wrong[0] ^= 1;
        assert!(matches!(
            Client::dial_proxy_plain(
                fixture.addr,
                wrong,
                fixture.mesh.authority.root_spki(),
                &fixture.mesh.device,
                fixture.mesh.credential.as_bytes(),
                &host(fixture.addr),
            )
            .await,
            Err(DialError::Pin)
        ));
        let (joined, member) = super::delivery_wire::add_member(&mut fixture, "leaf");
        let deadline = Instant::now() + TEST_LIMIT;
        let tcp = TcpStream::connect(fixture.addr).await.unwrap();
        let mut ws = client_plain_websocket_upgrade(tcp, &host(fixture.addr), deadline)
            .await
            .unwrap();
        let client_nonce = crate::relay::app_auth::random_nonce().unwrap();
        let authority_host = host(fixture.addr);
        ws.send(
            crate::relay::wire::frame(&serde_json::json!({
                "type": "relay_init",
                "v": VERSION,
                "client_nonce": crate::relay::app_auth::encode_nonce(&client_nonce),
                "authority": authority_host,
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        let challenge: serde_json::Value = match ws.next().await.unwrap().unwrap() {
            Message::Text(text) => serde_json::from_str(&text).unwrap(),
            _ => panic!("expected challenge"),
        };
        let relay_spki = crate::intercom::mesh::handshake::base64_decode(
            challenge["relay_spki"].as_str().unwrap(),
        )
        .unwrap();
        let server_nonce =
            crate::relay::app_auth::decode_nonce(challenge["server_nonce"].as_str().unwrap())
                .unwrap();
        let root_fp = identity::fingerprint(fixture.mesh.authority.root_spki());
        let transcript = crate::relay::app_auth::client_transcript(
            &client_nonce,
            &server_nonce,
            &relay_spki,
            &root_fp,
            &crate::relay::app_auth::member_digest(member.as_bytes()),
            "",
            &authority_host,
            false,
        )
        .unwrap();
        let mut msg = Vec::new();
        msg.extend_from_slice(crate::relay::app_auth::CLIENT_AUTH_DOMAIN);
        msg.push(0);
        msg.extend_from_slice(&transcript);
        let auth_sig = joined.device.sign(&msg).unwrap();
        ws.send(
            crate::relay::wire::frame(&serde_json::json!({
                "type": "relay_hello",
                "v": VERSION,
                "root": root_fp,
                "member": base64_encode(member.as_bytes()),
                "authority": true,
                "auth_sig": crate::intercom::mesh::handshake::base64_encode(&auth_sig),
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        let frame = ws.next().await;
        assert!(
            frame.is_none() || frame.is_some_and(|item| item.map(|m| m.is_close()).unwrap_or(true)),
            "hello.authority flipped against the signed transcript must be refused"
        );
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn proxy_first_and_renew_reach_restricted_path() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start_proxy().await;
        let invite = fixture
            .mesh
            .authority
            .create_invite(NOW, VALIDITY, vec![])
            .unwrap();
        let first = join_local(
            &fixture.temp.0.join("first"),
            invite.expose_secret(),
            "first",
            NOW,
        )
        .unwrap();
        assert!(matches!(
            Client::request_credential_proxy(
                fixture.addr,
                fixture.pin,
                fixture.mesh.authority.root_spki(),
                &first.device,
                first.credential.as_bytes(),
                "first",
                &host(fixture.addr),
            )
            .await,
            Err(OnboardingError::RootOffline)
        ));
        let (joined, member) = super::delivery_wire::add_member(&mut fixture, "renewed");
        let expired = fixture
            .mesh
            .authority
            .issue_for(joined.device.spki(), NOW - VALIDITY, VALIDITY)
            .unwrap();
        assert!(matches!(
            Client::request_credential_proxy(
                fixture.addr,
                fixture.pin,
                fixture.mesh.authority.root_spki(),
                &joined.device,
                expired.as_bytes(),
                "renew",
                &host(fixture.addr),
            )
            .await,
            Err(OnboardingError::RootOffline)
        ));
        let _ = member;
        assert!(Client::request_credential_proxy(
            fixture.addr,
            fixture.pin,
            fixture.mesh.authority.root_spki(),
            &fixture.mesh.device,
            fixture.mesh.credential.as_bytes(),
            "garbage",
            &host(fixture.addr),
        )
        .await
        .is_err());
        fixture.stop().await;
    })
    .await
    .unwrap();
}

/// Connects to a relay whose handshake window was made short. On a loaded
/// machine a handshake can run out of that window after its upgrade got the
/// permit. That says nothing about the permit, so it is tried again: only a
/// refused upgrade is a failure, and that one is no `Admission`.
async fn connect_within_short_window(fixture: &Fixture) -> Client {
    loop {
        let dialed = Client::dial_proxy_plain(
            fixture.addr,
            fixture.pin,
            fixture.mesh.authority.root_spki(),
            &fixture.mesh.device,
            fixture.mesh.credential.as_bytes(),
            &host(fixture.addr),
        )
        .await;
        if !matches!(dialed, Err(DialError::Admission)) {
            return dialed.unwrap();
        }
    }
}

#[tokio::test]
async fn proxy_idle_and_non_ws_release_handshake_permit() {
    timeout(TEST_LIMIT, async {
        let (temp, mesh) = Fixture::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let mut tenants = super::super::policy::EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        let fixture = Fixture::start_proxy_with(
            temp,
            mesh,
            vec![root],
            super::super::policy::RelayPolicy::new(
                super::super::policy::MemberAuthenticator,
                super::super::policy::InNetwork,
                tenants,
            ),
            Options {
                limits: Limits {
                    handshakes: 1,
                    admitted: 8,
                },
                plaintext_endpoints: true,
                handshake: Some(Duration::from_millis(200)),
                ..Default::default()
            },
        )
        .await;
        // Only an upgrade takes the handshake permit, so idle TCP blocks nobody.
        let idle = TcpStream::connect(fixture.addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        connect_within_short_window(&fixture).await;
        drop(idle);
        let mut keep = TcpStream::connect(fixture.addr).await.unwrap();
        keep.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: keep-alive\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        connect_within_short_window(&fixture).await;
        drop(keep);
        let hung = TcpStream::connect(fixture.addr).await.unwrap();
        let mut silent = client_plain_websocket_upgrade(
            hung,
            &host(fixture.addr),
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(
            Client::dial_proxy_plain(
                fixture.addr,
                fixture.pin,
                fixture.mesh.authority.root_spki(),
                &fixture.mesh.device,
                fixture.mesh.credential.as_bytes(),
                &host(fixture.addr),
            )
            .await
            .is_err(),
            "upgraded WS waiting for relay_init must occupy the handshake permit"
        );
        // The relay hangs up when the window of the silent handshake ends, and
        // gives the permit back with that.
        while silent.next().await.is_some_and(|frame| frame.is_ok()) {}
        connect_within_short_window(&fixture).await;
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn dual_listeners_stop_drains_store() {
    timeout(TEST_LIMIT, async {
        let (temp, mesh) = Fixture::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let mut tenants = super::super::policy::EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        let identity = super::independent_relay_identity();
        let pin = identity::mesh_id(identity.spki());
        let db = temp.0.join("relay.sqlite3");
        let clock = Clock::manual_for_test();
        clock.resume_at(NOW);
        let store = SqliteStore::open(&db, clock.clone(), Policy::default())
            .await
            .unwrap();
        let rpk = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rpk_addr = rpk.local_addr().unwrap();
        let http_addr = http.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let (obs, _events) = mpsc::channel(8);
        let task = tokio::spawn(serve::run_dual(
            rpk,
            http,
            identity,
            (
                super::super::admission::Roots::new(vec![root]).unwrap(),
                super::super::policy::RelayPolicy::new(
                    super::super::policy::MemberAuthenticator,
                    super::super::policy::InNetwork,
                    tenants,
                ),
            ),
            store,
            clock,
            (
                Observer {
                    events: Some(obs),
                    faults: Arc::new(Faults::default()),
                    connect_grant_gate: Arc::new(Gate::default()),
                    request_gate: Arc::new(Gate::default()),
                    shutdown_gate: Arc::new(Gate::default()),
                    write_gate: Arc::new(Gate::default()),
                    lists: Default::default(),
                    lose_pushes: Default::default(),
                    accept_faults: None,
                },
                Options {
                    plaintext_endpoints: true,
                    ..Default::default()
                },
            ),
            stopped,
        ));
        let tcp = TcpStream::connect(rpk_addr).await.unwrap();
        let mut rpk_ws = dial_relay_socket(tcp, &mesh.device, pin, Instant::now() + TEST_LIMIT)
            .await
            .unwrap();
        rpk_ws
            .send(text(hello(
                &identity::fingerprint(mesh.authority.root_spki()),
                mesh.credential.as_bytes(),
            )))
            .await
            .unwrap();
        assert_eq!(reply(&mut rpk_ws).await["type"], "relay_ready");
        Client::dial_proxy_plain(
            http_addr,
            pin,
            mesh.authority.root_spki(),
            &mesh.device,
            mesh.credential.as_bytes(),
            &host(http_addr),
        )
        .await
        .unwrap();
        stop.send(()).unwrap();
        task.await.unwrap().unwrap();
        drop(temp);
        drop(mesh);
    })
    .await
    .unwrap();
}
