use super::*;
use crate::{intercom::config::Endpoint, relay::endpoint as protocol};
use rusqlite::params;
use tokio::io::AsyncReadExt;

const HOOK: &str = "webhook/alerts";
const SECRET: &str = "production-configured-test-secret";
const BODY: &str = "plaintext only to the explicitly qualified webhook";

async fn wait_status(cfg: &Config, mid: &str, status: &str) -> Value {
    tokio::time::timeout(LIMIT, async {
        loop {
            let result = localrpc::call_raw(cfg, json!({"op":"message_status","message_id":mid}))
                .await
                .unwrap();
            if result["status"] == status {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("endpoint status not observed")
}

async fn post(listener: &tokio::net::TcpListener) -> (Value, String, tokio::net::TcpStream) {
    tokio::time::timeout(LIMIT, async {
        let (socket, _) = listener.accept().await.unwrap();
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
    .await
    .unwrap()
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
async fn production_endpoint_inbox_posts_once_after_reconnect_and_proves_unencrypted_result() {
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
    let owner_plugin = Plugin::connect(&owner_cfg, TARGET).await;
    let sender = intercom::start(sender_cfg.clone(), clock()).await.unwrap();
    let mut tx = Plugin::connect(&sender_cfg, SOURCE).await;
    tokio::time::timeout(LIMIT, async {
        loop {
            let rows = tx.request(json!({"op":"list"})).await;
            if rows["sessions"].as_array().unwrap().iter().any(|r| {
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
    .await
    .unwrap();

    hosting.shutdown().await;
    drop(owner_plugin);
    wait_row(
        &f,
        "SELECT online=0 FROM devices WHERE device_id=?1",
        &owner,
    )
    .await;
    let private = format!("webhook/private@{owner}");
    for unqualified in ["alerts", HOOK, "aler", "webhook/ale@hook-owner", &private] {
        let response = tx
            .request(json!({"op":"send","to":unqualified,"body":BODY}))
            .await;
        assert!(response["error"].is_string(), "{response}");
    }

    let sent = tx
        .request(json!({"op":"send","to":format!("{HOOK}@{owner}"),"body":BODY}))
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

    // Save the authentic old relay delivery, then exercise the owner journal
    // by redelivering it after both the first POST and the manager restart.
    let hosting = intercom::start(owner_cfg.clone(), clock()).await.unwrap();
    let mut rx = Plugin::connect(&owner_cfg, TARGET).await;
    let (payload, headers, mut webhook) = post(&listener).await;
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
        .until(|v| v["type"] == "receipt" && v["message_id"] == mid)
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
    let delivered = rx.until(|v| v["type"] == "deliver").await;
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

    let authorized = localrpc::call_raw(
        &owner_cfg,
        json!({"op":"endpoint_ingress","endpoint":HOOK,"secret":SECRET,
        "recipient_device":sender_device,"to":SOURCE,"body":"hosted reply"}),
    )
    .await
    .unwrap();
    assert!(authorized["signed"].is_object(), "{authorized}");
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
    let hosted = tx.until(|v| v["type"] == "deliver").await;
    assert_eq!(hosted["body"], "hosted reply");
    assert_eq!(hosted["unverified_source"], true);
    assert!(localrpc::call_raw(&sender_cfg, remote).await.unwrap()["error"].is_string());

    hosting.shutdown().await;
    drop(rx);
    wait_row(
        &f,
        "SELECT online=0 FROM devices WHERE device_id=?1",
        &owner,
    )
    .await;
    // Model a relay which had lost its terminal update. It still has the
    // authentic submission; the owner's durable journal settles the replay.
    Database::open(&f.db)
        .unwrap()
        .execute(
            "UPDATE endpoint_inbox SET submission=?2, receipt=NULL WHERE message_id=?1",
            params![mid, raw],
        )
        .unwrap();
    let hosting = intercom::start(owner_cfg.clone(), clock()).await.unwrap();
    wait_row(
        &f,
        "SELECT receipt IS NOT NULL FROM endpoint_inbox WHERE message_id=?1",
        mid,
    )
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err()
    );
    let stored: String = Database::open(&f.db)
        .unwrap()
        .query_row(
            "SELECT receipt FROM endpoint_inbox WHERE message_id=?1",
            [mid],
            |r| r.get(0),
        )
        .unwrap();
    let receipt: protocol::Receipt = serde_json::from_str(&stored).unwrap();
    let sub: protocol::Submission = serde_json::from_str(&raw).unwrap();
    let bound = sub
        .verify(&owner_identity.root_spki, NOW)
        .unwrap()
        .binding();
    assert_eq!(
        receipt
            .verify(&bound, &owner_identity.root_spki, NOW)
            .unwrap()
            .0,
        protocol::Status::Delivered
    );
    // Receiving an HTTP rejection proves that the request reached a server,
    // not that the webhook avoided its side effect. Do not sign "dropped".
    let failed = tx.request(json!({"op":"send","to":format!("{HOOK}@{owner}"),"body":"ambiguous"})).await;
    let failed_mid = failed["message_id"].as_str().unwrap();
    assert_eq!(failed["status"], "queued", "{failed}");
    let (_, _, mut webhook) = post(&listener).await;
    webhook.write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
    let unknown = wait_status(&sender_cfg, failed_mid, "unknown").await;
    assert_eq!(unknown["authority"], "relay");
    assert!(row(&f, "SELECT receipt IS NULL AND submission IS NULL FROM endpoint_inbox WHERE message_id=?1", failed_mid));

    // A subsequent item for the same endpoint must not be blocked by the
    // unsigned completion. Refusal to connect is proven pre-transmission.
    drop(listener);
    let refused = tx.request(json!({"op":"send","to":format!("{HOOK}@{owner}"),"body":"no connection"})).await;
    let refused_mid = refused["message_id"].as_str().unwrap();
    assert_eq!(refused["status"], "queued", "{refused}");
    assert_eq!(wait_status(&sender_cfg, refused_mid, "dropped").await["authority"], "relay");

    hosting.shutdown().await;
    sender.shutdown().await;
    std::fs::remove_dir(owner_cfg.sock.parent().unwrap()).unwrap();
    std::fs::remove_dir(sender_cfg.sock.parent().unwrap()).unwrap();
    f.stop().await;
}
