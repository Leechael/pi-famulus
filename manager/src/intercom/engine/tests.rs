use super::*;
use super::super::config::Identity;
use super::super::frame::MAX_FRAME;
use super::super::link::LinkId;
use crate::intercom::Runtime;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const TEST_LINK: LinkId = LinkId::Mesh([9u8; 32]);

fn transport_runtime(cfg: Config) -> Shared {
    transport_runtime_on(cfg, crate::clock::Clock::default())
}
pub(in crate::intercom) fn transport_runtime_on(cfg: Config, clock: crate::clock::Clock) -> Shared {
    use std::{
        collections::{HashMap, HashSet, VecDeque},
        sync::Mutex,
    };
    let rt = Arc::new(Runtime {
            persistence: Default::default(),
        cfg,
        clock,
        identity: Identity {
            device_id: uuid::Uuid::new_v4().to_string(),
        },
        machine: "transport-fixture".into(),
        stop: tokio::sync::watch::channel(false).0,
        closing: tokio::sync::watch::channel(false).0,
        rpc_tasks: Mutex::new(Vec::new()),
        native: super::super::native::Native::new(),
        tool_status: tokio::sync::OnceCell::new(),
        mcp_url: Mutex::new(String::new()),
        state: Mutex::new(super::super::State {
            sessions: HashMap::new(),
            unpublished: HashMap::new(),
            exited: HashSet::new(),
            messages: HashMap::new(),
            history: HashSet::new(),
            pending_local: HashSet::new(),
            pending_remote: HashSet::new(),
            relay_workspaces: HashSet::new(),
            created: Vec::new(),
            supervised: false,
            incoming: Default::default(),
            subscriptions: HashMap::new(),
            idle_stable: HashMap::new(),
            next_epoch: 0,
            next_conn: 0,
            events: VecDeque::new(),
            seq: 0,
            links: Default::default(),
            port_conns: std::collections::HashSet::new(),
            aliases: HashMap::new(),
            mcp_status: String::new(),
            native_status: String::new(),
            mesh: Default::default(),
        }),
    });
    rt.state.lock().unwrap().links.insert(TEST_LINK);
    rt
}

#[tokio::test]
async fn parked_control_is_never_sent_on_another_link_writer() {
    let rt = transport_runtime(Config::default());
    let (mesh_tx, mut mesh_rx) = tokio::sync::mpsc::channel(4);
    {
        let mut state = rt.state.lock().unwrap();
        state.links.insert_synthetic();
        state.links.get_mut(TEST_LINK).connection.writer = Some(mesh_tx);
    }
    enqueue_control_on(
        &rt,
        LinkId::Synthetic,
        json!({"type":"idle_notice","id":"synthetic-parked"}),
    )
    .await
    .unwrap();
    enqueue_control_on(
        &rt,
        TEST_LINK,
        json!({"type":"idle_notice","id":"mesh-live"}),
    )
    .await
    .unwrap();

    let sent = tokio::time::timeout(Duration::from_secs(1), mesh_rx.recv())
        .await
        .expect("mesh control did not reach the mesh writer")
        .expect("mesh writer closed before receiving its control");
    assert_eq!(
        sent.value["id"], "mesh-live",
        "control from another link reached the mesh writer"
    );
    assert!(mesh_rx.try_recv().is_err());
    assert_eq!(
        rt.state
            .lock()
            .unwrap()
            .links
            .get(LinkId::Synthetic)
            .control_outbox[0]["id"],
        "synthetic-parked"
    );
}

#[test]
fn setup_time_control_drain_takes_only_the_selected_links_outbox() {
    let rt = transport_runtime(Config::default());
    let batch = {
        let mut state = rt.state.lock().unwrap();
        state.links.insert_synthetic();
        state
            .links
            .get_mut(TEST_LINK)
            .control_outbox
            .push_back(json!({"id":"mesh-parked"}));
        state
            .links
            .get_mut(LinkId::Synthetic)
            .control_outbox
            .push_back(json!({"id":"synthetic-parked"}));
        take_parked_controls(&mut state, LinkId::Synthetic)
    };
    assert_eq!(batch.len(), 1, "setup drain selected the wrong outbox");
    assert_eq!(
        batch[0]["id"], "synthetic-parked",
        "setup drain selected another link's parked control"
    );
    assert_eq!(
        rt.state
            .lock()
            .unwrap()
            .links
            .get(TEST_LINK)
            .control_outbox[0]["id"],
        "mesh-parked"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn mesh_send_rejects_a_body_whose_encoded_frame_exceeds_the_peer_frame_limit() {
    let rt = transport_runtime(Config::default());
    let (writer, mut wire) = mpsc::channel(8);
    {
        let mut state = rt.state.lock().unwrap();
        state.links.get_mut(TEST_LINK).connection.writer = Some(writer);
        state.mesh.force_up([9u8; 32], TEST_LINK);
    }
    // Each quote doubles when JSON-escaped, so the raw body fits but the frame does not.
    let body = "\"".repeat(MAX_FRAME / 2 + 1);
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        send_on(
            &rt,
            TEST_LINK,
            "pi/origin",
            "pi/remote",
            &body,
            "",
            "oversized-id",
            None,
        ),
    )
    .await
    .expect("oversized mesh send waited for a reply instead of failing");
    assert!(result.unwrap_err().contains("too large"));
    assert!(
        wire.try_recv().is_err(),
        "oversized send reached the peer writer"
    );
}

#[tokio::test]
async fn closed_mesh_send_is_unavailable_when_unwritten_and_unknown_when_written() {
    let peer = [7u8; 32];
    let id = LinkId::Mesh(peer);
    let rt = transport_runtime(Config::default());
    let (writer, _wire) = mpsc::channel(8);
    {
        let mut state = rt.state.lock().unwrap();
        state.links.insert(id);
        let connection = &mut state.links.get_mut(id).connection;
        connection.writer = Some(writer);
        connection.generation = 1;
        state.mesh.force_up(peer, id);
    }

    let unwritten = {
        let rt = rt.clone();
        tokio::spawn(async move {
            send_on(
                &rt,
                id,
                "pi/origin",
                "pi/target",
                "body",
                "",
                "mid-unwritten",
                None,
            )
            .await
        })
    };
    let waited = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        {
            let state = rt.state.lock().unwrap();
            if !state.links.get(id).connection.pending.is_empty() {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < waited,
            "unwritten send never registered a waiter"
        );
        tokio::task::yield_now().await;
    }
    {
        let mut state = rt.state.lock().unwrap();
        state.links.get_mut(id).connection.settle_generation(1);
    }
    let unwritten = tokio::time::timeout(Duration::from_secs(2), unwritten)
        .await
        .expect("unwritten send did not finish")
        .unwrap()
        .unwrap();
    assert_eq!(unwritten["status"], "unavailable", "{unwritten}");

    let (writer, mut wire) = mpsc::channel(8);
    {
        let mut state = rt.state.lock().unwrap();
        let connection = &mut state.links.get_mut(id).connection;
        connection.writer = Some(writer);
        connection.generation = 2;
        state.mesh.force_up(peer, id);
    }
    let written = {
        let rt = rt.clone();
        tokio::spawn(async move {
            send_on(
                &rt,
                id,
                "pi/origin",
                "pi/target",
                "body",
                "",
                "mid-written",
                None,
            )
            .await
        })
    };
    let packet = tokio::time::timeout(Duration::from_secs(2), wire.recv())
        .await
        .expect("written send never reached the writer")
        .expect("writer closed");
    let rpc_id = str_field(&packet.value, "id").to_string();
    {
        let mut state = rt.state.lock().unwrap();
        let connection = &mut state.links.get_mut(id).connection;
        connection.written.insert((2, rpc_id));
        connection.settle_generation(2);
    }
    let written = tokio::time::timeout(Duration::from_secs(2), written)
        .await
        .expect("written send did not finish")
        .unwrap()
        .unwrap();
    assert_eq!(written["status"], "unknown", "{written}");
    let _ = wire;
}

#[tokio::test]
async fn mesh_queued_ack_is_protocol_error_at_the_caller() {
    let peer = [8u8; 32];
    let id = LinkId::Mesh(peer);
    let rt = transport_runtime(Config::default());
    let (writer, mut wire) = mpsc::channel(8);
    {
        let mut state = rt.state.lock().unwrap();
        state.links.insert(id);
        let connection = &mut state.links.get_mut(id).connection;
        connection.writer = Some(writer);
        connection.generation = 1;
        state.mesh.force_up(peer, id);
    }
    let send = {
        let rt = rt.clone();
        tokio::spawn(async move {
            send_on(
                &rt,
                id,
                "pi/origin",
                "pi/target",
                "body",
                "",
                "mid-queued",
                None,
            )
            .await
        })
    };
    let packet = tokio::time::timeout(Duration::from_secs(2), wire.recv())
        .await
        .expect("send never reached the writer")
        .expect("writer closed");
    let rpc_id = str_field(&packet.value, "id").to_string();
    let mid = str_field(&packet.value, "message_id").to_string();
    let tx = {
        let mut state = rt.state.lock().unwrap();
        state
            .links
            .get_mut(id)
            .connection
            .take_pending(1, &rpc_id)
            .expect("missing waiter")
    };
    tx.send(json!({
        "type": "send",
        "id": rpc_id,
        "rpc_reply": true,
        "message_id": mid,
        "status": "queued"
    }))
    .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), send)
        .await
        .expect("queued ack send did not finish")
        .unwrap()
        .unwrap();
    assert!(
        result.get("error").and_then(Value::as_str).is_some_and(|e| e.contains("protocol")),
        "{result}"
    );
}

#[tokio::test]
async fn mcp_refuses_to_start_without_a_token_or_on_an_unapproved_public_address() {
    let rt = |listen: &str, token: &str, allow: bool| {
        transport_runtime(Config {
            mcp_listen: listen.into(),
            mcp_token: token.into(),
            mcp_allow_non_loopback: allow,
            ..Config::default()
        })
    };
    let error = super::super::http::start(
        rt("127.0.0.1:0", " ", false),
        tokio::sync::watch::channel(false).1,
    )
    .await
    .unwrap_err();
    assert!(error.contains("unauthenticated"), "{error}");
    let error = super::super::http::start(
        rt("0.0.0.0:0", "secret", false),
        tokio::sync::watch::channel(false).1,
    )
    .await
    .unwrap_err();
    assert!(error.contains("mcp_allow_non_loopback"), "{error}");
    super::super::http::start(
        rt("127.0.0.1:0", "secret", false),
        tokio::sync::watch::channel(false).1,
    )
    .await
    .unwrap()
    .abort();
}

#[tokio::test]
async fn mcp_wrong_tokens_on_loopback_cannot_lock_out_the_real_client() {
    let rt = transport_runtime(Config {
        mcp_listen: "127.0.0.1:0".into(),
        mcp_token: "secret".into(),
        ..Config::default()
    });
    let server = super::super::http::start(rt.clone(), rt.stop.subscribe())
        .await
        .unwrap();
    let url = rt.mcp_url.lock().unwrap().clone();
    let client = super::super::config::http_client().build().unwrap();
    let post = |token: &'static str| {
        client
            .post(&url)
            .bearer_auth(token)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#)
            .send()
    };
    for _ in 0..20 {
        assert_eq!(post("guess").await.unwrap().status(), 401);
    }
    assert_eq!(
        post("secret").await.unwrap().status(),
        200,
        "another local user's bad tokens must not lock out this user's MCP client"
    );
    server.abort();
}

#[tokio::test]
async fn webhook_secrets_are_never_sent_over_cleartext_to_a_remote_host() {
    let endpoint = super::super::config::Endpoint {
        name: "hook".into(),
        url: "http://192.0.2.1:9/hook".into(),
        secret: "secret".into(),
        auth: "bearer".into(),
        relay_plaintext: false,
    };
    let message = WebhookMessage {
        id: "id",
        from: "pi/a",
        reply_to: "",
        body: "body",
    };
    let error = post_webhook_message(
        &Config::default(),
        &endpoint,
        &message,
        &crate::clock::Clock::from_env(),
    )
    .await
    .unwrap_err();
    assert!(error.contains("non-https"), "{error}");
}

#[tokio::test]
async fn mcp_rejects_bodies_larger_than_one_message_frame_at_ingress() {
    let rt = transport_runtime(Config {
        mcp_listen: "127.0.0.1:0".into(),
        mcp_token: "secret".into(),
        ..Config::default()
    });
    let server = super::super::http::start(rt.clone(), rt.stop.subscribe())
        .await
        .unwrap();
    let url = rt.mcp_url.lock().unwrap().clone();
    let response = super::super::config::http_client().build().unwrap()
        .post(url)
        .bearer_auth("secret")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(vec![b' '; MAX_FRAME + 1])
        .send()
        .await
        .unwrap();
    server.abort();
    assert_eq!(response.status(), 413);
}

#[tokio::test]
async fn delivery_lanes_keep_per_target_order_and_cap_concurrency() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    let log = Arc::new(Mutex::new(Vec::<(String, &'static str)>::new()));
    let running = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let (release, gate) = tokio::sync::watch::channel(false);
    let lanes = {
        let (log, running, peak) = (log.clone(), running.clone(), peak.clone());
        Lanes::new(
            LaneCaps {
                workers: 3,
                per_key: 4,
                keys: 16,
                budget: usize::MAX,
                max_items: usize::MAX,
            },
            |_| 1,
            Arc::new(move |item: String| {
                let (log, running, peak, mut gate) =
                    (log.clone(), running.clone(), peak.clone(), gate.clone());
                Box::pin(async move {
                    peak.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    log.lock().unwrap().push((item.clone(), "start"));
                    let _ = gate.wait_for(|open| *open).await;
                    tokio::task::yield_now().await;
                    log.lock().unwrap().push((item, "end"));
                    running.fetch_sub(1, Ordering::SeqCst);
                })
            }),
            Arc::new(|_| {}),
        )
    };
    for n in 0..4 {
        lanes.push("pi/a", format!("a{n}")).unwrap();
    }
    assert_eq!(
        lanes.push("pi/a", "a-overflow".into()),
        Err("a-overflow".into()),
        "a full per-target lane must reject instead of growing"
    );
    for key in 0..8 {
        lanes
            .push(&format!("pi/k{key}"), format!("k{key}"))
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(running.load(Ordering::SeqCst), 3);
    release.send_replace(true);
    tokio::time::timeout(Duration::from_secs(3), async {
        while log.lock().unwrap().len() < 24 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        peak.load(Ordering::SeqCst) <= 3,
        "deliveries exceeded the worker cap"
    );
    let lane_a: Vec<_> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|(item, _)| item.starts_with('a'))
        .cloned()
        .collect();
    let expected: Vec<_> = (0..4)
        .flat_map(|n| [(format!("a{n}"), "start"), (format!("a{n}"), "end")])
        .collect();
    assert_eq!(
        lane_a, expected,
        "one target's deliveries overlapped or reordered"
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        while !lanes.inner.queues.lock().unwrap().lanes.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("idle lanes must release their table entry");
    lanes.push("pi/a", "a-after".into()).unwrap();
}

#[tokio::test]
async fn delivery_lane_shutdown_waits_for_the_in_flight_item_without_starting_the_queue() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    let finished = Arc::new(AtomicUsize::new(0));
    let abandoned = Arc::new(Mutex::new(Vec::<String>::new()));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let started_tx = Arc::new(Mutex::new(Some(started_tx)));
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
    let lanes = Lanes::new(
        LaneCaps {
            workers: 1,
            per_key: 4,
            keys: 4,
            budget: usize::MAX,
            max_items: usize::MAX,
        },
        |_| 1,
        {
            let (finished, started_tx, release_rx) =
                (finished.clone(), started_tx.clone(), release_rx.clone());
            Arc::new(move |item: String| {
                let (finished, started_tx, release_rx) =
                    (finished.clone(), started_tx.clone(), release_rx.clone());
                Box::pin(async move {
                    if let Some(started) = started_tx.lock().unwrap().take() {
                        let _ = started.send(());
                    }
                    if item == "active" {
                        if let Some(release) = release_rx.lock().await.take() {
                            let _ = release.await;
                        }
                    }
                    finished.fetch_add(1, Ordering::SeqCst);
                })
            })
        },
        {
            let abandoned = abandoned.clone();
            Arc::new(move |items| abandoned.lock().unwrap().extend(items))
        },
    );
    lanes.push("pi/a", "active".into()).unwrap();
    lanes.push("pi/a", "queued".into()).unwrap();
    started_rx.await.unwrap();
    let mut shutdown = tokio::spawn(lanes.shutdown());
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut shutdown)
            .await
            .is_err(),
        "shutdown cancelled its in-flight delivery"
    );
    release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), shutdown)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(finished.load(Ordering::SeqCst), 1);
    assert_eq!(*abandoned.lock().unwrap(), ["queued"]);
}

#[tokio::test]
async fn delivery_lanes_cap_bytes_survive_a_panicking_item_and_abort_on_drop() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    let finished = Arc::new(AtomicUsize::new(0));
    let abandoned = Arc::new(Mutex::new(Vec::<String>::new()));
    let (release, gate) = tokio::sync::watch::channel(false);
    let lanes = {
        let (finished, abandoned) = (finished.clone(), abandoned.clone());
        Lanes::new(
            LaneCaps {
                workers: 4,
                per_key: 8,
                keys: 8,
                budget: 10,
                max_items: usize::MAX,
            },
            |item: &String| item.len(),
            Arc::new(move |item: String| {
                let (finished, mut gate) = (finished.clone(), gate.clone());
                Box::pin(async move {
                    let _ = gate.wait_for(|open| *open).await;
                    if item == "boom" {
                        panic!("delivery panicked");
                    }
                    finished.fetch_add(1, Ordering::SeqCst);
                })
            }),
            Arc::new(move |items: Vec<String>| abandoned.lock().unwrap().extend(items)),
        )
    };
    lanes.push("pi/a", "aaaaaa".into()).unwrap();
    assert_eq!(
        lanes.push("pi/b", "bbbbb".into()),
        Err("bbbbb".into()),
        "queued bytes must stay within the budget across lanes"
    );
    lanes.push("pi/b", "bbbb".into()).unwrap();
    release.send_replace(true);
    tokio::time::timeout(Duration::from_secs(3), async {
        while finished.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    release.send_replace(false);
    lanes.push("pi/p", "boom".into()).unwrap();
    lanes.push("pi/p", "q1".into()).unwrap();
    tokio::task::yield_now().await;
    release.send_replace(true);
    tokio::time::timeout(Duration::from_secs(1), async {
        while lanes
            .inner
            .queues
            .lock()
            .unwrap()
            .lanes
            .contains_key("pi/p")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a panicked worker must release its lane");
    assert_eq!(
        *abandoned.lock().unwrap(),
        ["q1"],
        "items stranded behind a panicked worker must be handed back for a nack"
    );
    lanes.push("pi/p", "ok".into()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while finished.load(Ordering::SeqCst) < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the lane must accept work after its worker panicked");
    release.send_replace(false);
    lanes.push("pi/held", "held".into()).unwrap();
    tokio::task::yield_now().await;
    let inner = lanes.inner.clone();
    drop(lanes);
    tokio::time::timeout(Duration::from_secs(1), async {
        while !inner.queues.lock().unwrap().lanes.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("dropping the lanes must abort their workers");
    assert_eq!(finished.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn delivery_lanes_charge_the_full_encoded_frame_and_cap_global_items() {
    // A small body with oversized non-body metadata must be charged for the
    // whole encoded frame: the queue retains the entire Value, so the old
    // body-plus-overhead sizing under-counted what the lane table held.
    let mut metadata_frame = json!({"type":"deliver","session_id":"pi/a","body":"tiny"});
    metadata_frame["attachment"] = json!("x".repeat(20_000));
    let encoded = metadata_frame.to_string().len() + 256;
    let lanes = Lanes::new(
        LaneCaps {
            workers: 1,
            per_key: 8,
            keys: 8,
            budget: encoded - 1,
            max_items: usize::MAX,
        },
        |frame: &Value| frame.to_string().len() + 256,
        std::sync::Arc::new(|_: Value| Box::pin(async {})),
        std::sync::Arc::new(|_: Vec<Value>| {}),
    );
    let rejected = lanes.push("pi/a", metadata_frame.clone());
    assert!(
        rejected.is_err(),
        "metadata-heavy frame fit a byte budget that only charged the body"
    );
    assert_eq!(rejected.unwrap_err(), metadata_frame);
    let mut light = metadata_frame;
    light["attachment"] = json!("x".repeat(16));
    lanes.push("pi/a", light.clone()).unwrap();
    // A global item-count cap backstops the byte budget for many tiny frames.
    let counted = Lanes::new(
        LaneCaps {
            workers: 1,
            per_key: 100,
            keys: 100,
            budget: usize::MAX,
            max_items: 2,
        },
        |_: &Value| 1,
        std::sync::Arc::new(|_: Value| Box::pin(async {})),
        std::sync::Arc::new(|_: Vec<Value>| {}),
    );
    counted.push("pi/a", light.clone()).unwrap();
    counted.push("pi/b", light.clone()).unwrap();
    assert_eq!(
        counted.push("pi/c", light.clone()),
        Err(light),
        "global item cap did not reject the third queued delivery"
    );
}

#[tokio::test]
async fn a_finished_lane_makes_room_while_every_worker_is_busy() {
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let wait = gate.clone();
    let lanes = Lanes::new(
        LaneCaps {
            workers: 1,
            per_key: 8,
            keys: 2,
            budget: usize::MAX,
            max_items: usize::MAX,
        },
        |_: &&str| 1,
        std::sync::Arc::new(move |item: &str| {
            let wait = wait.clone();
            Box::pin(async move {
                match item {
                    // Long enough for the next worker to queue for the permit.
                    "quick" => tokio::time::sleep(Duration::from_millis(100)).await,
                    "stuck" => drop(wait.acquire().await),
                    _ => {}
                }
            })
        }),
        std::sync::Arc::new(|_: Vec<&str>| {}),
    );
    lanes.push("pi/quick", "quick").unwrap();
    lanes.push("pi/stuck", "stuck").unwrap();
    let freed = async {
        while lanes.push("pi/next", "next").is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(2), freed)
        .await
        .expect("a lane without work still counted");
    gate.close();
    lanes.shutdown().await;
}

#[tokio::test]
async fn enqueue_control_retries_the_new_writer_and_flushes_the_parked_outbox() {
    let rt = transport_runtime(Config::default());
    // A dead writer for generation 1: the frame cannot be delivered and must
    // park in the outbox.
    let (dead_tx, dead_rx) = mpsc::channel::<super::super::Push>(8);
    drop(dead_rx);
    {
        let mut state = rt.state.lock().unwrap();
        state.links.get_mut(TEST_LINK).connection.generation = 1;
        state.links.get_mut(TEST_LINK).connection.writer = Some(dead_tx);
    }
    enqueue_control_on(
        &rt,
        TEST_LINK,
        json!({"type":"idle_notice","id":"parked"}),
    )
        .await
        .unwrap();
    assert_eq!(
        rt.state.lock().unwrap().links.get(TEST_LINK).control_outbox.len(),
        1,
        "failed send must park the control frame"
    );
    // A healthy writer appears under a new generation; the parked frame must
    // not strand until the next session setup.
    let (live_tx, mut live_rx) = mpsc::channel::<super::super::Push>(8);
    {
        let mut state = rt.state.lock().unwrap();
        state.links.get_mut(TEST_LINK).connection.generation = 2;
        state.links.get_mut(TEST_LINK).connection.writer = Some(live_tx);
    }
    enqueue_control_on(
        &rt,
        TEST_LINK,
        json!({"type":"idle_cancel","id":"fresh"}),
    )
        .await
        .unwrap();
    let first = live_rx.recv().await.unwrap().value;
    let second = live_rx.recv().await.unwrap().value;
    assert_eq!(str_field(&first, "id"), "fresh");
    assert_eq!(
        str_field(&second, "id"),
        "parked",
        "the outbox frame stranded after the healthy connection took over"
    );
    assert!(rt.state.lock().unwrap().links.get(TEST_LINK).control_outbox.is_empty());
}

#[tokio::test]
async fn remote_op_pool_rejects_past_capacity_and_finishes_side_effects() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let mut tasks = tokio::task::JoinSet::new();
    let (release, gate) = tokio::sync::watch::channel(false);
    let completed = Arc::new(AtomicUsize::new(0));
    for _ in 0..REMOTE_OP_TASKS {
        let (mut gate, completed) = (gate.clone(), completed.clone());
        assert!(
            spawn_remote_op(&mut tasks, async move {
                let _ = gate.wait_for(|open| *open).await;
                completed.fetch_add(1, Ordering::SeqCst);
            }),
            "pool rejected spawn {REMOTE_OP_TASKS}"
        );
    }
    assert!(
        !spawn_remote_op(&mut tasks, async move {}),
        "unbounded spawn accepted past the operation cap"
    );
    release.send_replace(true);
    tokio::time::timeout(Duration::from_secs(1), async {
        while tasks.join_next().await.is_some() {}
    })
    .await
    .expect("session-independent operation bookkeeping stalled");
    assert_eq!(
        completed.load(Ordering::SeqCst),
        REMOTE_OP_TASKS,
        "a relay disconnect cancelled side-effecting operation bookkeeping"
    );
    assert!(
        spawn_remote_op(&mut tasks, async move {}),
        "pool did not accept work after draining"
    );
    while tasks.try_join_next().is_some() {}
}
