use super::*;
use crate::{
    intercom::{config::Endpoint, endpoints},
    relay::endpoint as protocol,
};
use rusqlite::params;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const HOOK: &str = "webhook/alerts";
const SECRET: &str = "production-configured-test-secret";
const BODY: &str = "plaintext only to the explicitly qualified webhook";

#[tokio::test]
async fn root_revocation_preserves_endpoint_post_evidence_and_rejects_receipts() {
    let mut f = Fixture::start().await;
    let (joined, member) = add_member(&mut f, "revoked-endpoint-sender");
    let sender = LinkConfig {
        root: joined.root_spki.clone(),
        device: Arc::new(joined.device),
        credential: member.as_bytes().to_vec(),
    };
    let mut cfg = Config {
        state_dir: f.temp.0.clone(),
        endpoints: vec![Endpoint {
            name: "root-hook".into(),
            url: "http://127.0.0.1:9/hook".into(),
            secret: SECRET.into(),
            auth: "hmac".into(),
            relay_plaintext: true,
        }],
        ..Config::default()
    };
    cfg.remote_messages = "prompt".into();
    let rt = engine::transport_runtime_on(cfg.clone(), clock());
    let (tx, _rx) = mpsc::channel(8);
    rt.state.lock().unwrap().sessions.insert(
        TARGET.into(),
        Session {
            value: json!({"id":TARGET,"harness":"pi"}),
            owner: 1,
            epoch: 1,
            tx,
            disconnect: None,
            caps: Default::default(),
            idle_since: None,
        },
    );
    let root = link_config(&cfg);
    let keys = Arc::new(e2ee::Keys::load(&cfg.state_dir.join("mesh"), &root).unwrap());
    let handle = make_handle(&cfg, root.clone(), keys);
    let sender_fp = identity::fingerprint(sender.device.spki());
    let sender_endpoint = protocol::Address {
        id: "webhook/source".into(),
        owner: sender_fp.clone(),
        generation: uuid::Uuid::new_v4(),
    };
    let source_dir = f.temp.0.join("revoked-endpoint-sender");
    let manifest = Publisher {
        state: &source_dir,
        root: &sender.root,
        device: &sender.device,
        credential: &sender.credential,
    }
    .publish_endpoints(
        NOW,
        vec![manifest::endpoint_row(
            sender_endpoint.clone(),
            "revoked-endpoint-sender",
        )],
    )
    .unwrap();
    handle
        .directory
        .lock()
        .unwrap()
        .refresh(
            vec![crate::relay::wire::Listed {
                manifest: base64_encode(&manifest),
                member: base64_encode(&sender.credential),
                online: vec![],
            }],
            NOW,
        )
        .unwrap();
    rt.state.lock().unwrap().incoming.replay.relay = Some(handle.clone());

    let local_endpoint = endpoints::relay_addresses(&rt, root.device.spki())
        .unwrap()
        .remove(0);
    let route = protocol::Route {
        endpoint: local_endpoint,
        message_id: "revoked-plaintext-delivery".into(),
        from: Some(SOURCE.into()),
        created_at_ms: NOW,
        expires_at_ms: NOW + 1000,
    };
    let submission = protocol::Submission::sign(
        &sender.root,
        &sender.device,
        &sender.credential,
        route,
        "body".into(),
    )
    .unwrap();
    let delivery_binding = submission
        .clone()
        .verify(&sender.root, NOW)
        .unwrap()
        .binding();
    let signed_ingress = protocol::ingress::Signed::sign(
        &sender.root,
        &sender.device,
        &sender.credential,
        protocol::ingress::Route {
            endpoint: sender_endpoint.clone(),
            recipient_device: identity::fingerprint(root.device.spki()),
            target: TARGET.into(),
            message_id: "revoked-endpoint-ingress".into(),
            expiry: NOW + 1000,
        },
        "reply".into(),
    )
    .unwrap();
    assert!(
        manifest::member(&sender.root, sender.credential.clone(), NOW)
            .is_ok_and(|member| member.evidence.not_after_ms > NOW)
    );
    assert!(handle.active_config(&rt));
    assert_ne!(rt.cfg.remote_messages, "refuse");
    assert!(handle.permits_peer(&rt, sender.device.spki()));
    assert!(handle.directory.lock().unwrap().accepts_sender(
        &delivery_binding.origin,
        &sender.credential,
        NOW,
    ));
    assert!(endpoints::relay_addresses(&rt, root.device.spki())
        .unwrap()
        .contains(&delivery_binding.endpoint));
    assert!(crate::intercom::relay_link::endpoint::verify_ingress(&rt, &signed_ingress).is_ok());

    let claim = protocol::Claim {
        origin: sender_fp.clone(),
        message_id: "revoked-plaintext-delivery".into(),
        nonce: uuid::Uuid::new_v4(),
    };
    let mut inactive = handle.clone();
    inactive.identity_stamp = identity::mesh_stamp(&cfg.state_dir.join("inactive-identity"));
    assert!(!inactive.active_config(&rt));
    assert!(matches!(
        crate::intercom::relay_link::endpoint::deliver(
            &rt,
            &inactive,
            &claim,
            submission.clone(),
            NOW + 1000,
        )
        .await
        .unwrap(),
        crate::intercom::relay_link::endpoint::Finish::Release
    ));

    let registry = cfg.state_dir.join("mesh/mesh-registry.json");
    let registry_backup = cfg.state_dir.join("mesh/mesh-registry.backup");
    std::fs::rename(&registry, &registry_backup).unwrap();
    std::fs::create_dir(&registry).unwrap();
    let mut transient = handle.clone();
    transient.identity_stamp = identity::mesh_stamp(&cfg.state_dir);
    assert!(transient.active_config(&rt));
    assert!(matches!(
        crate::intercom::relay_link::endpoint::deliver(
            &rt,
            &transient,
            &claim,
            submission.clone(),
            NOW + 1000,
        )
        .await
        .unwrap(),
        crate::intercom::relay_link::endpoint::Finish::Release
    ));
    std::fs::remove_dir(&registry).unwrap();
    std::fs::rename(&registry_backup, &registry).unwrap();

    let polled_binding = protocol::Binding {
        root: identity::fingerprint(&sender.root),
        endpoint: sender_endpoint,
        origin: identity::fingerprint(root.device.spki()),
        message_id: "revoked-endpoint-receipt".into(),
        commitment: [6; 32],
    };
    let recipient_binding = crate::relay::store::recipient_receipt::Binding {
        root: identity::fingerprint(&sender.root),
        origin_device_id: identity::fingerprint(root.device.spki()),
        recipient_device_id: sender_fp.clone(),
        to_session: TARGET.into(),
        message_id: "revoked-recipient-receipt".into(),
        envelope_commitment: [7; 32],
    };
    rt.with_ingress(|db| {
        db.submit(
            &handle.scope,
            &recipient_binding,
            sender.device.spki(),
            NOW + 1_000,
            b"ciphertext",
        )
    })
    .unwrap()
    .unwrap();

    f.mesh.authority.revoke(sender.device.spki()).unwrap();
    let mut revoked = handle.clone();
    revoked.identity_stamp = identity::mesh_stamp(&cfg.state_dir);
    assert!(revoked.active_config(&rt));
    assert!(!revoked.permits_peer(&rt, sender.device.spki()));

    let endpoint_receipt = protocol::Receipt::sign(
        polled_binding.clone(),
        protocol::Status::Delivered,
        &sender.device,
        &sender.credential,
    )
    .unwrap();
    assert_eq!(
        crate::intercom::relay_link::endpoint::verified_receipt_status(
            &rt,
            &revoked,
            &polled_binding,
            &endpoint_receipt,
            NOW,
        ),
        None,
        "a revoked endpoint owner receipt was accepted"
    );

    let recipient_proof = base64_encode(
        &recipient_binding
            .sign(
                &sender.device,
                crate::relay::store::recipient_receipt::Status::Delivered,
            )
            .unwrap(),
    );
    project(
        &rt,
        &revoked,
        crate::relay::wire::ReceiptPush {
            message_id: recipient_binding.message_id.clone(),
            status: "delivered".into(),
            authority: Authority::Recipient,
            proof: Some(recipient_proof),
        },
    )
    .await;
    assert_eq!(
        settled_proof(&cfg, &recipient_binding.message_id),
        0,
        "a revoked recipient's receipt was stored"
    );

    let finish = crate::intercom::relay_link::endpoint::deliver(
        &rt,
        &revoked,
        &claim,
        submission.clone(),
        NOW + 1000,
    )
    .await
    .unwrap();
    let (receipt, unknown) = finish.parts();
    assert!(!unknown);
    let receipt = receipt.unwrap();
    assert_eq!(
        receipt
            .verify(&delivery_binding, &sender.root, NOW)
            .unwrap()
            .0,
        protocol::Status::Dropped,
    );

    let db = Database::open(cfg.state_dir.join("mesh/device-ingress.sqlite3")).unwrap();
    db.execute(
        "INSERT INTO endpoint_post VALUES (?1,?2,?3,?4,?5,?6,'delivered')",
        params![
            delivery_binding.root,
            delivery_binding.endpoint.owner,
            delivery_binding.origin,
            delivery_binding.message_id,
            &delivery_binding.commitment[..],
            (NOW + 1000) as i64,
        ],
    )
    .unwrap();
    rt.clock.resume_at(NOW + 1000);
    let recorded = crate::intercom::relay_link::endpoint::deliver(
        &rt,
        &revoked,
        &claim,
        submission.clone(),
        NOW + 1000,
    )
    .await
    .unwrap();
    let (receipt, unknown) = recorded.parts();
    assert!(!unknown);
    assert_eq!(
        receipt
            .unwrap()
            .verify(&delivery_binding, &sender.root, NOW)
            .unwrap()
            .0,
        protocol::Status::Delivered,
        "recorded HTTP success became a false dropped proof",
    );

    db.execute(
        "UPDATE endpoint_post SET outcome=NULL WHERE root=?1 AND owner=?2 AND origin=?3 AND id=?4",
        params![
            delivery_binding.root,
            delivery_binding.endpoint.owner,
            delivery_binding.origin,
            delivery_binding.message_id,
        ],
    )
    .unwrap();
    let uncertain = crate::intercom::relay_link::endpoint::deliver(
        &rt,
        &revoked,
        &claim,
        submission,
        NOW + 1000,
    )
    .await
    .unwrap();
    let (receipt, unknown) = uncertain.parts();
    assert!(unknown, "an uncertain HTTP POST became a terminal proof");
    assert!(receipt.is_none());
    assert!(crate::intercom::relay_link::endpoint::verify_ingress(&rt, &signed_ingress).is_err());
    f.stop().await;
}

#[tokio::test]
async fn endpoint_post_conflict_and_capacity_return_signed_drop_so_claim_can_advance() {
    const CAPACITY: usize = 4096;
    let mut f = Fixture::start().await;
    let (joined, member) = add_member(&mut f, "capacity-endpoint-sender");
    let sender = LinkConfig {
        root: joined.root_spki.clone(),
        device: Arc::new(joined.device),
        credential: member.as_bytes().to_vec(),
    };
    let mut cfg = Config {
        state_dir: f.temp.0.clone(),
        endpoints: vec![Endpoint {
            name: "capacity-hook".into(),
            url: "http://127.0.0.1:9/hook".into(),
            secret: SECRET.into(),
            auth: "hmac".into(),
            relay_plaintext: true,
        }],
        ..Config::default()
    };
    cfg.remote_messages = "prompt".into();
    let rt = engine::transport_runtime_on(cfg.clone(), clock());
    let root = link_config(&cfg);
    let keys = Arc::new(e2ee::Keys::load(&cfg.state_dir.join("mesh"), &root).unwrap());
    let handle = make_handle(&cfg, root.clone(), keys);
    let sender_dir = f.temp.0.join("capacity-endpoint-sender");
    let manifest = Publisher {
        state: &sender_dir,
        root: &sender.root,
        device: &sender.device,
        credential: &sender.credential,
    }
    .publish_endpoints(NOW, vec![])
    .unwrap();
    handle
        .directory
        .lock()
        .unwrap()
        .refresh(
            vec![crate::relay::wire::Listed {
                manifest: base64_encode(&manifest),
                member: base64_encode(&sender.credential),
                online: vec![],
            }],
            NOW,
        )
        .unwrap();
    let endpoint = endpoints::relay_addresses(&rt, root.device.spki())
        .unwrap()
        .remove(0);
    let route = protocol::Route {
        endpoint,
        message_id: "capacity-head".into(),
        from: Some(SOURCE.into()),
        created_at_ms: NOW,
        expires_at_ms: NOW + 100_000,
    };
    let submission = protocol::Submission::sign(
        &sender.root,
        &sender.device,
        &sender.credential,
        route,
        "body".into(),
    )
    .unwrap();
    let binding = submission
        .clone()
        .verify(&sender.root, NOW)
        .unwrap()
        .binding();
    let mut db = Database::open(cfg.state_dir.join("mesh/device-ingress.sqlite3")).unwrap();
    let claim = protocol::Claim {
        origin: binding.origin.clone(),
        message_id: binding.message_id.clone(),
        nonce: uuid::Uuid::new_v4(),
    };
    db.execute(
        "INSERT INTO endpoint_post VALUES (?1,?2,?3,?4,X'00',?5,NULL)",
        params![
            binding.root,
            binding.endpoint.owner,
            binding.origin,
            binding.message_id,
            (NOW + 100_000) as i64
        ],
    )
    .unwrap();
    let conflict = crate::intercom::relay_link::endpoint::deliver(
        &rt,
        &handle,
        &claim,
        submission.clone(),
        NOW + 100_000,
    )
    .await
    .expect("binding conflict must settle the claim instead of blocking its FIFO head");
    let (receipt, unknown) = conflict.parts();
    assert!(!unknown);
    assert_eq!(
        receipt
            .expect("binding conflict must produce a terminal signed receipt")
            .verify(&binding, &sender.root, NOW)
            .unwrap()
            .0,
        protocol::Status::Dropped,
    );
    db.execute(
        "DELETE FROM endpoint_post WHERE root=?1 AND owner=?2 AND origin=?3 AND id=?4",
        params![
            binding.root,
            binding.endpoint.owner,
            binding.origin,
            binding.message_id
        ],
    )
    .unwrap();
    let tx = db.transaction().unwrap();
    for n in 0..CAPACITY {
        tx.execute(
            "INSERT INTO endpoint_post VALUES (?1,?2,?3,?4,X'00',?5,NULL)",
            params![
                binding.root,
                binding.endpoint.owner,
                binding.origin,
                format!("full-{n}"),
                (NOW + 100_000) as i64
            ],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    drop(db);
    let finish = crate::intercom::relay_link::endpoint::deliver(
        &rt,
        &handle,
        &claim,
        submission,
        NOW + 100_000,
    )
    .await
    .expect("capacity must settle the claim instead of releasing its FIFO head");
    let (receipt, unknown) = finish.parts();
    assert!(!unknown);
    assert_eq!(
        receipt
            .expect("capacity must produce a terminal signed receipt")
            .verify(&binding, &sender.root, NOW)
            .unwrap()
            .0,
        protocol::Status::Dropped,
    );
    f.stop().await;
}

/// What the bridge of `cfg` reports for message `mid` once that is `status`.
/// The failure names the message, the status and what was reported last.
async fn wait_status(cfg: &Config, mid: &str, status: &str) -> Value {
    let mut last = Value::Null;
    let reached = tokio::time::timeout(LIMIT, async {
        loop {
            last = localrpc::call_raw(cfg, json!({"op":"message_status","message_id":mid}))
                .await
                .unwrap();
            if last["status"] == status {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        reached.is_ok(),
        "message {mid} was not reported as {status:?} within {LIMIT:?}; last report: {last}"
    );
    last
}

/// The next request the webhook receives: its JSON body, its headers and the
/// connection, not yet answered. `what` names the request in the failure when
/// none arrives, which also says whether a connection was made.
async fn post(
    listener: &tokio::net::TcpListener,
    what: &str,
) -> (Value, String, tokio::net::TcpStream) {
    let mut connected = false;
    let request = tokio::time::timeout(LIMIT, async {
        let (socket, _) = listener.accept().await.unwrap();
        connected = true;
        let mut reader = BufReader::new(socket);
        let mut headers = String::new();
        let mut length = 0;
        loop {
            let mut header = String::new();
            assert_ne!(reader.read_line(&mut header).await.unwrap(), 0);
            if header == "\r\n" {
                break;
            }
            if let Some(n) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                length = n.trim().parse().unwrap();
            }
            headers.push_str(&header);
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await.unwrap();
        (
            serde_json::from_slice(&body).unwrap(),
            headers,
            reader.into_inner(),
        )
    })
    .await;
    request.unwrap_or_else(|_| {
        let seen = if connected {
            "a connection was made and its request did not arrive in full"
        } else {
            "no connection was made"
        };
        panic!("the webhook did not receive {what} within {LIMIT:?}: {seen}")
    })
}

fn persisted_submission(f: &Fixture, mid: &str) -> String {
    Database::open(&f.db)
        .unwrap()
        .query_row(
            "SELECT submission FROM endpoint_inbox WHERE message_id=?1",
            [mid],
            |r| r.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn production_endpoint_inbox_posts_once_and_proves_unencrypted_result() {
    let mut f = Fixture::start_external_endpoint_relay().await;
    let pin = f.pin;
    let (sender_cfg, sender_device) = manager_config(&mut f, "sender", pin);
    let (mut owner_cfg, owner) = manager_config(&mut f, "hook-owner", pin);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook_url = format!("http://{}/hook", listener.local_addr().unwrap());
    owner_cfg.endpoints.push(Endpoint {
        name: "alerts".into(),
        url: hook_url.clone(),
        secret: SECRET.into(),
        auth: "hmac".into(),
        relay_plaintext: true,
    });
    owner_cfg.endpoints.push(Endpoint {
        name: "private".into(),
        relay_plaintext: false,
        ..owner_cfg.endpoints[0].clone()
    });
    let identity::MeshIdentity::Ready(owner_identity) =
        identity::load_mesh(&owner_cfg.state_dir.join("mesh"))
    else {
        panic!("owner identity not loaded");
    };
    let hosting = intercom::start(owner_cfg.clone(), clock()).await.unwrap();
    let owner_plugin = Plugin::connect(&hosting, TARGET).await;
    let sender = intercom::start(sender_cfg.clone(), clock()).await.unwrap();
    let mut tx = Plugin::connect(&sender, SOURCE).await;
    let mut listing = Value::Null;
    let listed = tokio::time::timeout(LIMIT, async {
        loop {
            listing = tx.request(json!({"op":"list"})).await;
            if listing["sessions"].as_array().unwrap().iter().any(|r| {
                r["id"] == HOOK
                    && r["plaintext"] == true
                    && r["machine_id"] == owner
                    && r["machine_name"] == "hook-owner"
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        listed.is_ok(),
        "the sender did not list {HOOK} of hook-owner as a plaintext relay endpoint within {LIMIT:?}; \
         its last listing: {listing}"
    );

    let qualified_hook = format!("{HOOK}@{owner}");
    let stale_origin = "codex/stale-endpoint-origin";
    let stale = Plugin::connect(&sender, stale_origin).await;
    drop(stale);
    let sessions = || {
        let state = sender.runtime.state.lock().unwrap();
        state.sessions.keys().cloned().collect::<Vec<_>>()
    };
    let gone = tokio::time::timeout(LIMIT, async {
        while sessions().iter().any(|id| id == stale_origin) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        gone.is_ok(),
        "{stale_origin} was still a session of the sender {LIMIT:?} after its connection closed; \
         the sender's sessions: {:?}",
        sessions()
    );
    for origin in ["pi/spoofed-endpoint-origin", stale_origin] {
        let error = sender
            .runtime
            .send(origin, &qualified_hook, "forged origin", "", "")
            .await
            .expect_err("plaintext relay endpoint accepted a non-live origin");
        assert!(
            error == "invalid local sender" || error.contains("unknown session"),
            "origin={origin}: {error}"
        );
    }
    let private = format!("webhook/private@{owner}");
    for unqualified in ["alerts", HOOK, "aler", "webhook/ale@hook-owner", &private] {
        let response = tx
            .request(json!({"op":"send","to":unqualified,"body":BODY}))
            .await;
        assert!(response["error"].is_string(), "{response}");
    }

    let sent = tx
        .request(json!({"op":"send","to":qualified_hook,"body":BODY}))
        .await;
    assert_eq!(sent["status"], "queued", "{sent}");
    assert_eq!(sent["authority"], "relay", "{sent}");
    assert_eq!(sent["last_hop"], "unencrypted");
    let mid = sent["message_id"].as_str().unwrap();
    let raw = persisted_submission(&f, mid);
    let submission: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(submission["plaintext"], true);
    assert_eq!(submission["v"], 1);
    assert_eq!(submission["body"], BODY);
    assert!(submission.get("opaque").is_none());
    assert!(!raw.contains(&hook_url) && !raw.contains(SECRET));
    assert!(!row(
        &f,
        "SELECT EXISTS(SELECT 1 FROM messages WHERE message_id=?1)",
        mid
    ));

    let mut rx = owner_plugin;
    let (payload, headers, mut webhook) = post(&listener, "the POST of the first message").await;
    assert_eq!(payload["message"]["body"], BODY);
    assert_eq!(payload["message"]["to"], "alerts");
    assert_eq!(payload["message"]["from"], SOURCE);
    assert!(headers
        .to_ascii_lowercase()
        .contains("x-intercom-signature: sha256="));
    assert_eq!(
        wait_status(&sender_cfg, mid, "queued").await["last_hop"],
        "unencrypted"
    );
    webhook
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let receipt = tx
        .until("the receipt of the message the webhook answered 200", |v| {
            v["type"] == "receipt" && v["message_id"] == mid
        })
        .await;
    assert_eq!(receipt["status"], "delivered", "{receipt}");
    assert_eq!(receipt["last_hop"], "unencrypted");
    assert_eq!(receipt["owner_device"], owner);
    let proven = wait_status(&sender_cfg, mid, "delivered").await;
    assert_eq!(proven["last_hop"], "unencrypted");
    assert_eq!(proven["authority"], "relay");

    let allow = json!({"op":"endpoint_ingress","endpoint":HOOK,"secret":SECRET,"to":TARGET,"body":"a reply"});
    let mut wrong = allow.clone();
    wrong["secret"] = json!("wrong");
    assert!(localrpc::call_raw(&owner_cfg, wrong).await.unwrap()["error"].is_string());
    let mut nul_padded = allow.clone();
    nul_padded["secret"] = json!(format!("{SECRET}\0"));
    assert!(
        localrpc::call_raw(&owner_cfg, nul_padded).await.unwrap()["error"].is_string(),
        "a NUL extension must not authenticate as the configured secret"
    );
    let refused = localrpc::call_raw(
        &owner_cfg,
        json!({"op":"send","as":HOOK,"to":TARGET,"body":"spoof"}),
    )
    .await
    .unwrap();
    assert!(refused["error"]
        .as_str()
        .unwrap()
        .contains("no longer supported"));
    assert!(localrpc::call_raw(
        &owner_cfg,
        json!({"op":"send","reply_to":HOOK,"to":TARGET,"body":"spoof"})
    )
    .await
    .unwrap()["error"]
        .is_string());
    let ingress = localrpc::call_raw(&owner_cfg, allow).await.unwrap();
    assert_eq!(ingress["unverified_source"], true, "{ingress}");
    let delivered = rx
        .until("the reply the webhook sent in", |v| v["type"] == "deliver")
        .await;
    assert_eq!(delivered["body"], "a reply");
    assert_eq!(delivered["unverified_source"], true);
    assert!(delivered.get("proof").is_none() && delivered.get("reply_to").is_none());
    assert_eq!(delivered["message_id"], ingress["message_id"]);
    assert_eq!(
        wait_status(
            &owner_cfg,
            ingress["message_id"].as_str().unwrap(),
            "delivered"
        )
        .await["unverified_source"],
        true
    );
    // Model a crash after the durable reservation but before the local write
    // outcome was projected. The authenticated target may still report its
    // late read after restart; no other session may claim it.
    Database::open(owner_cfg.state_dir.join("mesh/device-ingress.sqlite3"))
        .unwrap()
        .execute(
            "UPDATE endpoint_ingress SET status='unknown' WHERE id=?1",
            [ingress["message_id"].as_str().unwrap()],
        )
        .unwrap();
    hosting.shutdown().await;
    drop(rx);
    let hosting = intercom::start(owner_cfg.clone(), clock()).await.unwrap();
    let mut wrong_reader = Plugin::connect(&hosting, SOURCE).await;
    let wrong = wrong_reader
        .request(json!({"op":"receipt","status":"read","message_id":delivered["message_id"]}))
        .await;
    assert_eq!(wrong["ok"], true, "{wrong}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        localrpc::call_raw(
            &owner_cfg,
            json!({"op":"message_status","message_id":delivered["message_id"]}),
        )
        .await
        .unwrap()["status"],
        "unknown",
        "mismatched reader advanced endpoint ingress"
    );
    drop(wrong_reader);
    let mut rx = Plugin::connect(&hosting, TARGET).await;
    let read = rx
        .request(json!({"op":"receipt","status":"read","message_id":delivered["message_id"]}))
        .await;
    assert_eq!(read["ok"], true, "{read}");
    assert_eq!(
        wait_status(&owner_cfg, ingress["message_id"].as_str().unwrap(), "read").await
            ["unverified_source"],
        true,
        "endpoint ingress durable projection did not advance to read after restart"
    );

    let mut authorized = Value::Null;
    let signed = tokio::time::timeout(LIMIT, async {
        loop {
            authorized = localrpc::call_raw(
                &owner_cfg,
                json!({"op":"endpoint_ingress","endpoint":HOOK,"secret":SECRET,
                "recipient_device":sender_device,"to":SOURCE,"body":"hosted reply"}),
            )
            .await
            .unwrap();
            if authorized["signed"].is_object() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        signed.is_ok(),
        "the restarted endpoint owner did not sign a reply for the sender's device within {LIMIT:?}, \
         which it does once it is back on the relay; its last answer: {authorized}"
    );
    let remote = json!({"op":"endpoint_ingress","signed":authorized["signed"]});
    let mut tampered = remote.clone();
    tampered["signed"]["body"] = json!("changed reply");
    assert!(localrpc::call_raw(&sender_cfg, tampered).await.unwrap()["error"].is_string());
    assert!(localrpc::call_raw(&owner_cfg, remote.clone())
        .await
        .unwrap()["error"]
        .is_string());
    let accepted = localrpc::call_raw(&sender_cfg, remote.clone())
        .await
        .unwrap();
    assert_eq!(accepted["unverified_source"], true, "{accepted}");
    let hosted = tx
        .until(
            "the signed reply of the webhook on the other machine",
            |v| v["type"] == "deliver",
        )
        .await;
    assert_eq!(hosted["body"], "hosted reply");
    assert_eq!(hosted["unverified_source"], true);
    assert!(localrpc::call_raw(&sender_cfg, remote).await.unwrap()["error"].is_string());

    // Replay the authentic submission directly through the owner after the
    // first reconnect. The durable POST journal must return its old proof
    // without opening a second HTTP connection.
    let submission: protocol::Submission = serde_json::from_str(&raw).unwrap();
    let binding = submission
        .clone()
        .verify(&owner_identity.root_spki, NOW)
        .unwrap()
        .binding();
    let owner_handle = hosting
        .runtime
        .state
        .lock()
        .unwrap()
        .incoming
        .replay
        .relay
        .clone()
        .unwrap();
    let replayed = crate::intercom::relay_link::endpoint::deliver(
        &hosting.runtime,
        &owner_handle,
        &protocol::Claim {
            origin: binding.origin.clone(),
            message_id: binding.message_id.clone(),
            nonce: uuid::Uuid::new_v4(),
        },
        submission,
        NOW + 1_000,
    )
    .await
    .unwrap();
    let (receipt, unknown) = replayed.parts();
    assert!(!unknown);
    assert_eq!(
        receipt
            .unwrap()
            .verify(&binding, &owner_identity.root_spki, NOW)
            .unwrap()
            .0,
        protocol::Status::Delivered
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err()
    );
    // Receiving an HTTP rejection proves that the request reached a server,
    // not that the webhook avoided its side effect. Do not sign "dropped".
    let failed = tx
        .request(json!({"op":"send","to":format!("{HOOK}@{owner}"),"body":"ambiguous"}))
        .await;
    let failed_mid = failed["message_id"].as_str().unwrap();
    assert_eq!(failed["status"], "queued", "{failed}");
    let (_, _, mut webhook) = post(&listener, "the POST of the message it then answers 503").await;
    webhook
        .write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let unknown = wait_status(&sender_cfg, failed_mid, "unknown").await;
    assert_eq!(unknown["authority"], "relay");
    assert!(row(
        &f,
        "SELECT receipt IS NULL AND submission IS NULL FROM endpoint_inbox WHERE message_id=?1",
        failed_mid
    ));

    // A subsequent item for the same endpoint must not be blocked by the
    // unsigned completion. Refusal to connect is proven pre-transmission.
    drop(listener);
    let refused = tx
        .request(json!({"op":"send","to":format!("{HOOK}@{owner}"),"body":"no connection"}))
        .await;
    let refused_mid = refused["message_id"].as_str().unwrap();
    assert_eq!(refused["status"], "queued", "{refused}");
    assert_eq!(
        wait_status(&sender_cfg, refused_mid, "dropped").await["authority"],
        "relay"
    );

    drop(rx);
    hosting.shutdown().await;
    sender.shutdown().await;
    std::fs::remove_dir(owner_cfg.sock.parent().unwrap()).unwrap();
    std::fs::remove_dir(sender_cfg.sock.parent().unwrap()).unwrap();
    f.stop().await;
}
