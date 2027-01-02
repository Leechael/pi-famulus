use super::{
    ingress::PathTaken,
    link::LinkId,
    str_field, Runtime, Shared,
};
use serde_json::{json, Value};

type Abandon<T> = std::sync::Arc<dyn Fn(Vec<T>) + Send + Sync>;
type Runner<T> =
    std::sync::Arc<dyn Fn(T) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync>;
/// Per-key FIFO lanes: one worker per busy key keeps that key's items in
/// arrival order, a shared semaphore caps how many keys run at once, and a
/// byte budget caps what all lanes hold. Dropping the lanes aborts workers;
/// `shutdown` instead lets each in-flight item settle and abandons its queue.
pub(super) struct Lanes<T> {
    pub(super) inner: std::sync::Arc<LanesInner<T>>,
    workers: std::sync::Mutex<tokio::task::JoinSet<()>>,
}
pub(super) struct LanesInner<T> {
    pub(super) queues: std::sync::Mutex<LaneQueues<T>>,
    permits: std::sync::Arc<tokio::sync::Semaphore>,
    per_key: usize,
    keys: usize,
    budget: usize,
    max_items: usize,
    size: fn(&T) -> usize,
    run: Runner<T>,
    abandon: Abandon<T>,
    closing: std::sync::atomic::AtomicBool,
}
pub(super) struct LaneQueues<T> {
    pub(super) lanes: std::collections::HashMap<String, std::collections::VecDeque<T>>,
    bytes: usize,
    items: usize,
}
/// Removes a worker's lane if it dies mid-item (panic or abort) so later
/// pushes start a fresh worker instead of queueing behind a dead one, and
/// hands the stranded items to `abandon`.
struct LaneWorker<T> {
    inner: std::sync::Arc<LanesInner<T>>,
    key: String,
    retired: bool,
}
impl<T> Drop for LaneWorker<T> {
    fn drop(&mut self) {
        if self.retired {
            return;
        }
        let stranded = {
            let mut queues = self.inner.queues.lock().unwrap_or_else(|e| e.into_inner());
            let queue = queues.lanes.remove(&self.key).unwrap_or_default();
            let freed: usize = queue.iter().map(self.inner.size).sum();
            queues.bytes = queues.bytes.saturating_sub(freed);
            queues.items = queues.items.saturating_sub(queue.len());
            queue
        };
        if !stranded.is_empty() {
            (self.inner.abandon)(stranded.into());
        }
    }
}

/// Capacity knobs for a [`Lanes`] table: the worker pool size plus the
/// per-lane, lane-count, byte and item bounds enforced on `push`.
#[derive(Clone, Copy)]
pub(super) struct LaneCaps {
    pub(super) workers: usize,
    pub(super) per_key: usize,
    pub(super) keys: usize,
    pub(super) budget: usize,
    pub(super) max_items: usize,
}
impl<T: Send + 'static> Lanes<T> {
    pub(super) fn new(caps: LaneCaps, size: fn(&T) -> usize, run: Runner<T>, abandon: Abandon<T>) -> Self {
        Self {
            inner: std::sync::Arc::new(LanesInner {
                queues: std::sync::Mutex::new(LaneQueues {
                    lanes: Default::default(),
                    bytes: 0,
                    items: 0,
                }),
                permits: std::sync::Arc::new(tokio::sync::Semaphore::new(caps.workers)),
                per_key: caps.per_key,
                keys: caps.keys,
                budget: caps.budget,
                max_items: caps.max_items,
                size,
                run,
                abandon,
                closing: std::sync::atomic::AtomicBool::new(false),
            }),
            workers: Default::default(),
        }
    }
    pub(super) async fn shutdown(self) {
        use std::sync::atomic::Ordering;
        // Closing the permit pool wakes workers that have not started an item.
        // A worker already running keeps its owned permit, settles that item,
        // then exits and hands its remaining lane to `abandon`.
        self.inner.closing.store(true, Ordering::Release);
        self.inner.permits.close();
        let mut workers = self.workers.into_inner().unwrap();
        if tokio::time::timeout(std::time::Duration::from_secs(11), async {
            while workers.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            // Preserve side-effecting work even if a boundary regresses and
            // exceeds its own timeout; detachment bounds reconnect teardown.
            workers.detach_all();
        }
    }

    /// Hands every item that no worker has taken to `abandon` and refuses
    /// new ones. Returns how many there were.
    pub(super) fn abandon_queued(&self) -> usize {
        let stranded: Vec<T> = {
            let mut queues = self.inner.queues.lock().unwrap_or_else(|e| e.into_inner());
            self.inner.closing.store(true, std::sync::atomic::Ordering::Release);
            queues.bytes = 0;
            queues.items = 0;
            queues.lanes.values_mut().flat_map(std::mem::take).collect()
        };
        let count = stranded.len();
        if count > 0 {
            (self.inner.abandon)(stranded);
        }
        count
    }

    #[cfg(test)]
    pub(super) fn add_worker_permit(&self) {
        self.inner.permits.add_permits(1);
    }

    /// Returns the item back when its lane, the lane table, the byte budget
    /// or the global item cap is full.
    pub(super) fn push(&self, key: &str, item: T) -> Result<(), T> {
        use std::sync::atomic::Ordering;
        if self.inner.closing.load(Ordering::Acquire) {
            return Err(item);
        }
        let size = (self.inner.size)(&item);
        let mut queues = self.inner.queues.lock().unwrap();
        if self.inner.closing.load(Ordering::Acquire) {
            return Err(item);
        }
        if queues.bytes.saturating_add(size) > self.inner.budget {
            return Err(item);
        }
        if queues.items >= self.inner.max_items {
            return Err(item);
        }
        if let Some(queue) = queues.lanes.get_mut(key) {
            if queue.len() >= self.inner.per_key {
                return Err(item);
            }
            queue.push_back(item);
            queues.bytes += size;
            queues.items += 1;
            return Ok(());
        }
        if queues.lanes.len() >= self.inner.keys {
            return Err(item);
        }
        queues
            .lanes
            .insert(key.to_string(), std::collections::VecDeque::from([item]));
        queues.bytes += size;
        queues.items += 1;
        drop(queues);
        let mut worker = LaneWorker {
            inner: self.inner.clone(),
            key: key.to_string(),
            retired: false,
        };
        let mut workers = self.workers.lock().unwrap();
        while workers.try_join_next().is_some() {}
        let inner = self.inner.clone();
        workers.spawn(async move {
            loop {
                let Ok(_permit) = inner.permits.clone().acquire_owned().await else {
                    break;
                };
                let next = {
                    let mut queues = inner.queues.lock().unwrap();
                    let next = queues
                        .lanes
                        .get_mut(&worker.key)
                        .and_then(|queue| queue.pop_front());
                    match &next {
                        Some(item) => {
                            let freed = (inner.size)(item);
                            queues.bytes = queues.bytes.saturating_sub(freed);
                            queues.items = queues.items.saturating_sub(1);
                        }
                        None => {
                            queues.lanes.remove(&worker.key);
                            worker.retired = true;
                        }
                    }
                    next
                };
                let Some(item) = next else { break };
                (inner.run)(item).await;
                // Retire an empty lane before giving up the permit. Waiting for
                // another one, it would count as a busy lane while idle.
                let mut queues = inner.queues.lock().unwrap();
                if queues
                    .lanes
                    .get(&worker.key)
                    .is_none_or(|queue| queue.is_empty())
                {
                    queues.lanes.remove(&worker.key);
                    drop(queues);
                    worker.retired = true;
                    drop(worker);
                    break;
                }
            }
        });
        Ok(())
    }
}
pub(crate) const DELIVERY_WORKERS: usize = 32;
pub(crate) const DELIVERY_PER_TARGET: usize = 256;
pub(crate) const DELIVERY_TARGETS: usize = 1024;
pub(crate) const DELIVERY_ITEMS: usize = 4096;
pub(crate) const DELIVERY_BYTES: usize = 64 * 1024 * 1024;
pub(super) struct MeshDelivery {
    pub(super) from_link: LinkId,
    pub(super) peer_label: String,
    pub(super) replay: Option<super::replay::Verified>,
    pub(super) frame: Value,
    pub(super) webhook_ack: Option<tokio::sync::oneshot::Receiver<()>>,
}

pub(super) fn delivery_lanes(rt: &Shared) -> Lanes<MeshDelivery> {
    let rt = rt.clone();
    session_lanes(
        // Charge the complete encoded frame, not just the body: the queue
        // retains the whole Value and headers/metadata can dominate a small
        // body, so sizing by body would let frames under-report their cost.
        |delivery: &MeshDelivery| delivery.frame.to_string().len() + delivery.peer_label.len() + 256,
        {
            let rt = rt.clone();
            std::sync::Arc::new(move |delivery| Box::pin(deliver(rt.clone(), delivery)))
        },
        std::sync::Arc::new(move |frames| abandon_deliveries(&rt, frames)),
    )
}
pub(super) fn session_lanes<T: Send + 'static>(
    size: fn(&T) -> usize,
    run: Runner<T>,
    abandon: Abandon<T>,
) -> Lanes<T> {
    Lanes::new(
        LaneCaps {
            workers: DELIVERY_WORKERS,
            per_key: DELIVERY_PER_TARGET,
            keys: DELIVERY_TARGETS,
            budget: DELIVERY_BYTES,
            max_items: DELIVERY_ITEMS,
        },
        size,
        run,
        abandon,
    )
}

/// Nacks deliveries stranded behind a lane worker that died, so senders get
/// a terminal receipt instead of waiting out their timeout.
fn abandon_deliveries(rt: &Shared, frames: Vec<MeshDelivery>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let rt = rt.clone();
    handle.spawn(async move {
        for MeshDelivery { from_link, frame, replay, webhook_ack, .. } in frames {
            if let Some(verified) = replay {
                // No worker took this item. The relay keeps its own and
                // delivers them again; a Direct one is gone unless an earlier
                // copy already started an injection.
                if matches!(verified.path, PathTaken::Direct { .. })
                    && matches!(rt.with_ingress(|db| db.holds(&verified.key)), Ok(Ok(false)))
                {
                    rt.settle_replay_rejection(&verified, deliver_target(&frame), "dropped").await;
                }
                continue;
            }
            if let Some(ack) = webhook_ack {
                let _ = ack.await;
            }
            let mid = str_field(&frame, "message_id");
            if !mid.is_empty() {
                send_receipt(&rt, from_link, mid, deliver_target(&frame), "dropped").await;
            }
        }
    });
}
pub(super) fn deliver_target(v: &Value) -> &str {
    if str_field(v, "session_id").is_empty() {
        str_field(v, "to")
    } else {
        str_field(v, "session_id")
    }
}
/// Reports what became of a message to the device that sent it: on the
/// connection its link uses, or on its next one while the link is down.
pub(super) async fn send_receipt(rt: &Runtime, link_id: LinkId, mid: &str, target: &str, status: &str) {
    let receipt = json!({"type":"receipt","message_id":mid,"from":target,"status":status});
    super::link_rpc::owe_receipt(rt, link_id, None, receipt);
}
// Every relay-initiated operation is refused, reads included: status and
// agent_read/agent_wait expose local session state and terminal contents.
pub(super) const REMOTE_REFUSED: &str = "cross-machine operation refused: remote_messages=refuse";
async fn deliver(rt: Shared, delivery: MeshDelivery) {
    let MeshDelivery {
        from_link: link_id,
        peer_label: label,
        frame: v,
        replay,
        webhook_ack,
    } = delivery;
    if let Some(verified) = replay {
        rt.inject_replay(verified, &label, &v).await;
        return;
    }
    let mid = str_field(&v, "message_id");
    let target = deliver_target(&v);
    if let Some(ack) = webhook_ack {
        // Enqueue the ACK before the receipt can reach the socket writer.
        // A dropped ACK sender also releases the lane: accepted work does
        // not depend on the originating socket surviving.
        let _ = ack.await;
        let row = json!({"id":target,"harness":"webhook"});
        let frame = json!({"message_id":mid,"from":label,"body":v["body"]});
        let status = match rt.inject_from_link(link_id, &row, frame, "", false, None).await {
            Ok(_) => "delivered",
            Err(error) if error.starts_with("injection outcome unknown:") => "unknown",
            Err(_) => "dropped",
        };
        send_receipt(&rt, link_id, mid, target, status).await;
        return;
    }
    let origin = str_field(&v, "reply_to");
    let refused = rt.cfg.remote_messages == "refuse";
    let result = if refused {
        Err(REMOTE_REFUSED.to_string())
    } else if target.is_empty() {
        Err("deliver without session_id".into())
    } else if !origin.is_empty() && !super::valid_intercom_id(origin) {
        Err(format!("deliver with invalid reply_to {origin:?}"))
    } else if let Err(error) = super::check_from_mode(str_field(&v, "from_mode")) {
        Err(error)
    } else {
        match rt.resolve_with_link(target).await {
            Ok((row, None)) if rt.local_agent(&row) => {
                // As in `inject_replay`: name the sender's device.
                let device = rt.state.lock().unwrap().links.try_get(link_id)
                    .map(|link| link.mesh_fingerprint.clone())
                    .filter(|device| !device.is_empty() && super::replay::takes_qualified_ids(&row));
                let qualify = |id: &str| match &device {
                    Some(device) => super::replay::qualify(id, device),
                    None => id.to_string(),
                };
                let mut from = qualify(str_field(&v, "from"));
                let mut frame = json!({"type":"deliver","session_id":target,"from":from,"body":v["body"],"reply_to":qualify(origin),"message_id":mid});
                if from.is_empty() {
                    from = label.clone();
                    frame["from"] = json!(from);
                }
                if !label.is_empty() {
                    frame["machine_id"] = json!(label);
                }
                rt.inject_from_link(
                    link_id,
                    &row,
                    frame,
                    str_field(&v, "from_mode"),
                    false,
                    None,
                )
                .await
            }
            Ok(_) => Err("accepted delivery target is no longer local".into()),
            Err(error) => Err(error),
        }
    };
    if mid.is_empty() {
        return;
    }
    let status = match result {
        Ok(_) => {
            if !target.starts_with("pi/") && !target.starts_with("codex/") {
                return;
            }
            rt.state
                .lock()
                .unwrap()
                .messages
                .get(mid)
                .filter(|delivery| super::deliveries::rank(&delivery.status) >= 3)
                .map(|delivery| delivery.status.clone())
                .unwrap_or_else(|| "delivered".into())
        }
        Err(_) if refused => "refused".into(),
        // Unlike the Go bridge, no harness reports a write that may have
        // happened as `dropped`: the session may still read the message.
        Err(error) if super::deliveries::outcome_unknown(&error) => {
            rt.record_status(mid, "unknown", false);
            "unknown".into()
        }
        Err(_) => "dropped".into(),
    };
    send_receipt(&rt, link_id, mid, target, &status).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        clock::Clock,
        intercom::{config::Config, engine, Push, Session},
        relay::tests::TempDir,
    };
    use tokio::sync::mpsc;

    const TARGET: &str = "pi/target";
    const LINK: LinkId = LinkId::Mesh([1; 32]);

    fn runtime(dir: &TempDir) -> (Shared, mpsc::Receiver<Push>, mpsc::Receiver<Push>) {
        let clock = Clock::manual_for_test();
        clock.resume_at(1_000_000);
        let rt = engine::transport_runtime_on(
            Config {
                state_dir: dir.0.clone(),
                ..Config::default()
            },
            clock,
        );
        let (tx, plugin) = mpsc::channel(8);
        let (writer, sent) = mpsc::channel(8);
        let mut state = rt.state.lock().unwrap();
        for (id, tx) in [(TARGET, tx), ("pi/sender", mpsc::channel(8).0)] {
            state.sessions.insert(
                id.into(),
                Session {
                    value: json!({"id":id,"harness":"pi"}),
                    owner: 1,
                    epoch: 1,
                    tx,
                    disconnect: None,
                    caps: Default::default(),
                    idle_since: None,
                },
            );
        }
        state.links.insert(LINK).connection.writer = Some(writer);
        drop(state);
        (rt, plugin, sent)
    }

    /// A write that may have reached the session is `unknown`, whatever the
    /// writer said about it, and the session`s later read settles it.
    #[tokio::test]
    async fn a_pi_write_that_may_have_happened_is_unknown_until_read() {
        for error in ["plugin write outcome unknown", "connection closed before write"] {
            let dir = TempDir::new();
            let (rt, mut plugin, mut sent) = runtime(&dir);
            let fail = async {
                let push = plugin.recv().await.unwrap();
                push.written.unwrap().send(Err(error.into())).unwrap();
            };

            let (local, ()) = tokio::join!(rt.send("pi/sender", TARGET, "body", "", ""), fail);
            let local = local.unwrap();
            assert_eq!(local["status"], "unknown", "{error}: {local}");
            let mid = str_field(&local, "message_id").to_string();
            rt.local_receipt(&mid, TARGET, "read").await;
            assert_eq!(rt.state.lock().unwrap().messages[&mid].status, "read");

            let delivery = MeshDelivery {
                from_link: LINK,
                peer_label: "peer".into(),
                replay: None,
                frame: json!({"session_id":TARGET,"from":"pi/far","reply_to":"pi/far","body":"body","message_id":"mesh-mid"}),
                webhook_ack: None,
            };
            let fail = async {
                let push = plugin.recv().await.unwrap();
                push.written.unwrap().send(Err(error.into())).unwrap();
            };
            tokio::join!(deliver(rt.clone(), delivery), fail);
            assert_eq!(sent.recv().await.unwrap().value["status"], "unknown", "{error}");
            rt.local_receipt("mesh-mid", TARGET, "read").await;
            assert_eq!(sent.recv().await.unwrap().value["status"], "read", "{error}");
        }
    }

    #[test]
    fn claude_and_codex_write_errors_are_uncertain_and_quoted_ids_are_not() {
        use super::super::deliveries::outcome_unknown;
        assert!(outcome_unknown("native send outcome unknown: write timeout"));
        assert!(outcome_unknown("Desktop write outcome unknown: timeout"));
        assert!(!outcome_unknown("native connect timed out"));
        assert!(!outcome_unknown("unknown session \"pi/x outcome unknown\""));
    }

    #[tokio::test]
    async fn a_write_that_never_started_is_dropped() {
        let dir = TempDir::new();
        let (rt, plugin, _sent) = runtime(&dir);
        drop(plugin);
        let result = rt.send("pi/sender", TARGET, "body", "", "").await.unwrap();
        assert_eq!(result["status"], "dropped", "{result}");
    }

    /// A peer with this fingerprint on `LINK`, listing `pi/far`.
    fn link_peer(rt: &Shared) -> String {
        let device = "ab".repeat(32);
        assert!(crate::relay::manifest::fingerprint(&device));
        let mut state = rt.state.lock().unwrap();
        let link = state.links.insert(LINK);
        link.mesh_label = "peer".into();
        link.mesh_fingerprint = device.clone();
        link.connection.mesh_root = "cd".repeat(32);
        link.connection.generation = 1;
        link.connection.directory = vec![json!({"id":"pi/far","machine_id":"peer","name":"far one","harness":"pi","notify_idle":true})];
        device
    }

    /// The level the session of `TARGET` announced in its hello.
    fn speak(rt: &Shared, protocol: Option<u32>) {
        let mut state = rt.state.lock().unwrap();
        state.sessions.get_mut(TARGET).unwrap().value["_protocol"] = json!(protocol);
    }

    /// An extension older than protocol 8 refuses `id@fingerprint` as an
    /// address, so its session keeps the bare id it can answer.
    #[tokio::test]
    async fn an_older_pi_session_gets_the_bare_reply_address_over_direct() {
        for protocol in [None, Some(7)] {
            let dir = TempDir::new();
            std::fs::create_dir_all(dir.0.join("mesh")).unwrap();
            let (rt, mut plugin, _sent) = runtime(&dir);
            speak(&rt, protocol);
            link_peer(&rt);
            let lanes = engine::delivery_lanes(&rt);
            let response = super::super::replay::direct(&rt, LINK, 1, &json!({"id":"rpc","message_id":"durable","to":TARGET,
                "body":"body","reply_to":"pi/far","created_at_ms":1_000_000,"expires_at_ms":1_060_000}), &lanes).await;
            assert_eq!(response["status"], "accepted", "{response}");
            let plain = MeshDelivery {
                from_link: LINK,
                peer_label: "peer".into(),
                replay: None,
                frame: json!({"session_id":TARGET,"from":"pi/far","reply_to":"pi/far","body":"body","message_id":"plain"}),
                webhook_ack: None,
            };
            let check = async {
                for _ in 0..2 {
                    let push = plugin.recv().await.unwrap();
                    assert_eq!(push.value["reply_to"], "pi/far", "{protocol:?}: {}", push.value);
                    assert_eq!(push.value["from"], "pi/far", "{protocol:?}: {}", push.value);
                    push.written.unwrap().send(Ok(())).unwrap();
                }
            };
            tokio::join!(deliver(rt.clone(), plain), check);
        }
    }

    /// A webhook POST whose effect cannot be ruled out is `unknown`; one the
    /// endpoint refused, or that never left, is `dropped`.
    #[tokio::test]
    async fn a_webhook_post_that_left_is_unknown_and_one_that_did_not_is_dropped() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // One answer (`""` closes without one), then nothing listens: the
        // retries are refused.
        for (answer, want) in [(Some("500 Internal Server Error"), "unknown"), (Some(""), "unknown"), (Some("400 Bad Request"), "dropped"), (None, "dropped")] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/hook", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let Some(answer) = answer else { return };
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                let _ = stream.read(&mut request).await.unwrap();
                let reply = format!("HTTP/1.1 {answer}\r\nconnection: close\r\ncontent-length: 0\r\n\r\n");
                if !answer.is_empty() {
                    stream.write_all(reply.as_bytes()).await.unwrap();
                }
            });
            let dir = TempDir::new();
            let cfg = Config {
                state_dir: dir.0.clone(),
                endpoints: vec![super::super::config::Endpoint {
                    name: "hook".into(), url, secret: "secret".into(), auth: "hmac".into(), relay_plaintext: false,
                }],
                ..Config::default()
            };
            let rt = engine::transport_runtime_on(cfg, Clock::manual_for_test());
            rt.state.lock().unwrap().sessions.insert("pi/sender".into(), Session {
                value: json!({"id":"pi/sender","harness":"pi"}),
                owner: 1, epoch: 1, tx: mpsc::channel(1).0, disconnect: None,
                caps: Default::default(), idle_since: None,
            });
            let result = rt.send("pi/sender", "webhook/hook", "body", "", "").await.unwrap();
            assert_eq!(result["status"], want, "{answer:?}: {result}");
            server.await.unwrap();
        }
    }

    /// A local session with the same id as the sender must not get the reply.
    #[tokio::test]
    async fn direct_deliveries_name_the_device_of_their_reply_route() {
        let dir = TempDir::new();
        std::fs::create_dir_all(dir.0.join("mesh")).unwrap();
        let (rt, mut plugin, _sent) = runtime(&dir);
        speak(&rt, Some(8));
        let device = link_peer(&rt);
        let lanes = engine::delivery_lanes(&rt);
        for (mid, origin) in [("bare", "pi/far".to_string()), ("qualified", format!("pi/far@{device}"))] {
            let response = super::super::replay::direct(&rt, LINK, 1, &json!({"id":"rpc","message_id":mid,"to":TARGET,
                "body":"body","reply_to":origin,"created_at_ms":1_000_000,"expires_at_ms":1_060_000}), &lanes).await;
            assert_eq!(response["status"], "accepted", "{response}");
            let push = plugin.recv().await.unwrap();
            // The durable ledger path names its injections itself.
            assert!(str_field(&push.value, "message_id").starts_with("remote-"), "{}", push.value);
            assert_eq!(push.value["reply_to"], format!("pi/far@{device}"), "{}", push.value);
            assert_eq!(push.value["from"], format!("pi/far@{device}"), "{}", push.value);
            push.written.unwrap().send(Ok(())).unwrap();
        }
        // The path without the durable ledger.
        let delivery = MeshDelivery {
            from_link: LINK,
            peer_label: "peer".into(),
            replay: None,
            frame: json!({"session_id":TARGET,"from":"pi/far","reply_to":"pi/far","body":"body","message_id":"plain"}),
            webhook_ack: None,
        };
        let check = async {
            let push = plugin.recv().await.unwrap();
            assert_eq!(push.value["reply_to"], format!("pi/far@{device}"), "{}", push.value);
            assert_eq!(push.value["from"], format!("pi/far@{device}"), "{}", push.value);
            push.written.unwrap().send(Ok(())).unwrap();
        };
        tokio::join!(deliver(rt.clone(), delivery), check);
    }

    /// The id a session was given to answer is also one it can watch.
    #[tokio::test]
    async fn an_idle_subscription_takes_a_device_qualified_id() {
        let dir = TempDir::new();
        let (rt, _plugin, _sent) = runtime(&dir);
        let device = link_peer(&rt);
        let (writer, mut requests) = mpsc::channel(8);
        rt.state.lock().unwrap().links.get_mut(LINK).connection.writer = Some(writer);
        let target = format!("pi/far@{device}");
        tokio::select! {
            result = rt.subscribe("pi/sender", &target) => panic!("no request to the peer: {result:?}"),
            () = async {
                while requests.recv().await.unwrap().value["type"] != "idle_subscribe" {}
            } => {}
        }
    }

    /// Only a Direct message that no worker took is proven unwritten: the
    /// relay redelivers its own, and a started injection may have written.
    #[tokio::test]
    async fn abandoned_replay_items_are_dropped_only_when_nothing_was_written() {
        use super::super::ingress::{Key, Lifetime, PathTaken, Semantics};
        use super::super::replay::Verified;
        let dir = TempDir::new();
        std::fs::create_dir_all(dir.0.join("mesh")).unwrap();
        let (rt, _plugin, mut sent) = runtime(&dir);
        let origin = "ab".repeat(32);
        let link = super::super::mesh::transport::device_link(&origin).unwrap();
        let (writer, mut receipts) = mpsc::channel(8);
        {
            let mut state = rt.state.lock().unwrap();
            let connection = &mut state.links.insert(link).connection;
            connection.mesh_root = "cd".repeat(32);
            connection.writer = Some(writer);
        }
        let lifetime: Lifetime = serde_json::from_value(json!({"created_at_ms":1_000_000,"expires_at_ms":1_060_000})).unwrap();
        let direct = PathTaken::Direct { generation: 1, epoch: rt.persistence.epoch.to_string() };
        let key = |id: &str| Key { root: "cd".repeat(32), origin: origin.clone(), id: id.into() };
        let item = |id: &str, path: PathTaken| MeshDelivery {
            from_link: link,
            peer_label: "peer".into(),
            replay: Some(Verified { key: key(id), path, lifetime }),
            frame: json!({"session_id":TARGET,"message_id":id}),
            webhook_ack: None,
        };
        let semantics = Semantics { target: TARGET, from: "", reply_to: "", mode: "", body: "body", lifetime };
        rt.with_ingress(|db| db.reserve(key("started"), &semantics, direct.clone(), 1_000_000).map(drop))
            .unwrap()
            .unwrap();
        let relay = PathTaken::Relay { scope: "scope".into(), generation: 1, recipient: "ef".repeat(32), commitment: [0; 32] };
        abandon_deliveries(&rt, vec![item("started", direct.clone()), item("relayed", relay), item("queued", direct)]);
        let receipt = tokio::time::timeout(std::time::Duration::from_secs(1), receipts.recv()).await.unwrap().unwrap().value;
        assert_eq!((str_field(&receipt, "message_id"), str_field(&receipt, "status")), ("queued", "dropped"), "{receipt}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(receipts.try_recv().is_err());
        assert!(sent.try_recv().is_err());
    }
}
