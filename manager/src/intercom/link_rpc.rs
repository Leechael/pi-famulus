use std::sync::{atomic::Ordering, Arc};
use super::{
    frame::{transfer_time, MAX_FRAME},
    link::{log_lost_receipt, LinkId, LinkState, RECEIPTS_HELD},
    mesh::transport::Traffic,
    str_field, Runtime, State,
};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::oneshot;

struct PendingCall<'a> {
    runtime: &'a Runtime,
    link_id: LinkId,
    generation: u64,
    id: String,
}
impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        let mut state = match self.runtime.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(link) = state.links.try_get_mut(self.link_id) {
            link.connection.take_pending(self.generation, &self.id);
        }
    }
}
pub(super) fn is_control(frame: &Value) -> bool {
    matches!(str_field(frame, "type"), "idle_cancel" | "idle_notice")
}
pub(super) fn park_controls(link: &mut LinkState, mut frames: std::collections::VecDeque<Value>) {
    frames.append(&mut link.control_outbox);
    link.control_outbox = frames;
    while link.control_outbox.len() > 256 {
        link.control_outbox.pop_front();
        eprintln!("intercom: outbox full; dropped oldest idle control");
    }
}
pub(super) fn take_parked_controls(
    state: &mut super::State,
    link_id: LinkId,
) -> std::collections::VecDeque<Value> {
    state
        .links
        .try_get_mut(link_id)
        .map(|link| std::mem::take(&mut link.control_outbox))
        .unwrap_or_default()
}
pub(super) fn missing_link(id: LinkId, action: &str) -> &'static str {
    eprintln!("intercom: cannot {action}: link {id:?} was removed");
    "not connected to peer"
}

pub(super) async fn enqueue_control_on(
    rt: &Runtime,
    link_id: LinkId,
    frame: Value,
) -> Result<(), String> {
    if !is_control(&frame) {
        return Err("only idle_cancel and idle_notice may be queued".into());
    }
    loop {
        let mut generation = {
            let state = rt.state.lock().unwrap();
            let Some(link) = state.links.try_get(link_id) else {
                return Err(missing_link(link_id, "queue idle control").into());
            };
            link.connection.generation
        };
        loop {
            let writer = rt
                .state
                .lock()
                .unwrap()
                .links
                .try_get(link_id)
                .ok_or_else(|| missing_link(link_id, "queue idle control"))?
                .connection
                .writer
                .clone();
            let Some(writer) = writer else { break };
            if writer.send(frame.clone().into()).await.is_ok() {
                // A torn-down session may have parked controls after the current
                // session drained the outbox at setup; flush them through the
                // healthy writer instead of waiting for the next reconnect.
                let parked = take_parked_controls(&mut rt.state.lock().unwrap(), link_id);
                let mut stranded: std::collections::VecDeque<Value> = Default::default();
                for old in parked {
                    if let Err(error) = writer.send(old.into()).await {
                        stranded.push_back(error.0.value);
                    }
                }
                if !stranded.is_empty() {
                    let mut state = rt.state.lock().unwrap();
                    if let Some(link) = state.links.try_get_mut(link_id) {
                        park_controls(link, stranded);
                    } else {
                        missing_link(link_id, "requeue stranded idle controls");
                    }
                }
                return Ok(());
            }
            // The send failed on a stale writer: retry once against the writer of
            // a newer connection before parking the frame for a future session.
            let state = rt.state.lock().unwrap();
            let link = state
                .links
                .try_get(link_id)
                .ok_or_else(|| missing_link(link_id, "retry idle control"))?;
            if link.connection.generation == generation {
                break;
            }
            generation = link.connection.generation;
        }
        let mut state = rt.state.lock().unwrap();
        // A healthy session may have installed its writer and drained an empty
        // outbox while this task was descheduled. Never park behind that final
        // drain: retry against the new generation while holding the state lock
        // long enough to make the park-vs-retry decision atomic with setup.
        let link = state
            .links
            .try_get_mut(link_id)
            .ok_or_else(|| missing_link(link_id, "park idle control"))?;
        if link.connection.writer.is_some() && link.connection.generation != generation {
            drop(state);
            continue;
        }
        if link.control_outbox.len() >= 256 {
            link.control_outbox.pop_front();
            eprintln!("intercom: outbox full; dropped oldest idle control");
        }
        link.control_outbox.push_back(frame);
        return Ok(());
    }
}
/// Reports what became of a message to the device that sent it. The receipt
/// is held first, and leaves its place only for room it has been given on
/// the connection the device's link uses: nothing here waits, so nothing
/// can be given up half way. What stays held is written by that connection
/// when it next has room, or by the link's next one. `root` is the mesh the
/// message came in, or `None` for the one the device is linked in now.
pub(super) fn owe_receipt(rt: &Runtime, id: LinkId, root: Option<&str>, receipt: Value) {
    let lost = {
        let mut state = rt.state.lock().unwrap();
        let root = root.map(str::to_owned).unwrap_or_else(|| {
            let linked = state
                .links
                .try_get(id)
                .map(|link| link.connection.mesh_root.clone());
            linked
                .filter(|root| !root.is_empty())
                .unwrap_or_else(|| state.mesh.local_root())
        });
        let in_use = state.links.try_get(id).and_then(|link| {
            link.connection
                .writer
                .as_ref()
                .map(|_| link.connection.generation)
        });
        let lost = state
            .mesh
            .receipts
            .hold(id, receipt, root, rt.clock.now_ms(), in_use);
        hand_over_receipts(&mut state, id);
        lost
    };
    if let Some(receipt) = lost {
        log_lost_receipt(
            id,
            &receipt,
            &format!("{RECEIPTS_HELD} others wait for the device"),
        );
    }
}

/// Hands the receipts that wait for a device to the connection its link
/// uses, as far as the inbox of that connection has room now.
pub(super) fn hand_over_receipts(state: &mut State, id: LinkId) {
    let Some(connection) = state.links.try_get(id).map(|link| &link.connection) else {
        return;
    };
    let (Some(writer), generation) = (connection.writer.clone(), connection.generation) else {
        return;
    };
    while let Ok(room) = writer.try_reserve() {
        match state.take_receipt(id, generation, None) {
            Some(receipt) => room.send(receipt.into()),
            None => return,
        }
    }
}

pub(super) fn status_from_call_error(error: &str) -> &'static str {
    if matches!(
        error,
        "not connected to peer" | "link connection changed before send"
    ) {
        return "unavailable";
    }
    let code = error.split_once(':').map(|(code, _)| code).unwrap_or(error);
    match code {
        "unavailable" => "unavailable",
        "unknown_session" => "unknown_session",
        "refused" => "refused",
        "ambiguous" => "ambiguous",
        _ => "unknown",
    }
}

const ACK_WAIT: Duration = Duration::from_secs(15);

/// Ends when the answer to a request is overdue. It has `ACK_WAIT` and the
/// transfer time of the request, and longer while the link is still moving
/// bytes: the request may wait behind a large frame of ours, and the answer
/// behind one of the peer's. No longer than a transfer may add.
async fn ack_overdue(rt: &Runtime, traffic: Arc<Traffic>, request_len: usize) {
    let now = rt.clock.now_ms();
    let most = now.saturating_add((ACK_WAIT + transfer_time(2 * MAX_FRAME)).as_millis() as u64);
    let mut heard = traffic.inbound.load(Ordering::Relaxed);
    let mut wait = ACK_WAIT + transfer_time(request_len);
    loop {
        rt.clock.sleep("intercom-send-ack", wait).await;
        let left = most.saturating_sub(rt.clock.now_ms());
        if left == 0 || !traffic.moving(&mut heard) {
            return;
        }
        wait = Duration::from_millis(left.min(5_000));
    }
}

#[allow(clippy::too_many_arguments)] // Keep link selection explicit at the transport boundary.
pub(super) async fn send_on(
    rt: &Runtime,
    link_id: LinkId,
    origin: &str,
    target: &str,
    body: &str,
    mode: &str,
    mid: &str,
    fence: Option<tokio::sync::OwnedMutexGuard<()>>,
) -> Result<Value, String> {
    let (generation, connected, plaintext_endpoint) = {
        let state = rt.state.lock().unwrap();
        let Some(link) = state.links.try_get(link_id) else {
            drop(state);
            let error = missing_link(link_id, "send message");
            rt.record_status(mid, "unavailable", false);
            return Ok(json!({"message_id":mid,"status":"unavailable","error":error}));
        };
        #[cfg(not(test))]
        let LinkId::Mesh(peer_id) = link_id;
        #[cfg(test)]
        let peer_id = match link_id {
            LinkId::Mesh(peer_id) => peer_id,
            LinkId::Synthetic => return Err("send requires a mesh link".into()),
        };
        (
            link.connection.generation,
            link.connection.writer.is_some() && state.mesh.peer_up(&peer_id),
            state
                .messages
                .get(mid)
                .and_then(|delivery| delivery.target_endpoint.as_ref())
                .is_some_and(super::plaintext_target),
        )
    };
    if !connected {
        rt.record_status(mid, "unavailable", false);
        return Ok(
            json!({"message_id":mid,"status":"unavailable","error":"not connected to peer"}),
        );
    }
    let mut request = json!({"type":"send","to":target,"body":body,"reply_to":origin,
        "from_mode":mode,"message_id":mid});
    if !plaintext_endpoint {
        let created_at_ms = rt.clock.now_ms();
        request["created_at_ms"] = json!(created_at_ms);
        request["expires_at_ms"] = json!(created_at_ms.saturating_add(super::prekey::QUEUE_TTL_MS));
    }
    // Leave headroom for the request id call_on adds.
    if request.to_string().len() + 64 > MAX_FRAME {
        rt.state.lock().unwrap().forget_delivery(mid);
        return Err(format!(
            "message too large: encoded send frame exceeds {MAX_FRAME} bytes"
        ));
    }
    let response = call_on(rt, link_id, request, generation, fence).await;
    let mut state = rt.state.lock().unwrap();
    match response {
        Ok(value) => {
            let assigned = str_field(&value, "message_id");
            let status = if str_field(&value, "status").is_empty() {
                "accepted"
            } else {
                str_field(&value, "status")
            };
            if assigned != mid
                || super::deliveries::rank(status) == 0
                || str_field(&value, "type") != "send"
                || status == "queued"
            {
                state.forget_delivery(mid);
                return Ok(
                    json!({"message_id":mid,"error":"protocol error: invalid peer send acknowledgement"}),
                );
            }
            if let Some(delivery) = state.messages.get_mut(mid) {
                delivery.consider(status, true, rt.clock.now_ms());
            }
            let mut out = json!({"message_id":mid,"status":status});
            if str_field(&value, "last_hop") == "unencrypted" {
                out["last_hop"] = json!("unencrypted");
            }
            Ok(out)
        }
        Err(error) => {
            let status = status_from_call_error(&error);
            if let Some(delivery) = state.messages.get_mut(mid) {
                delivery.consider(status, true, rt.clock.now_ms());
            }
            Ok(json!({"message_id":mid,"status":status,"error":error}))
        }
    }
}
pub(super) async fn call_machine(rt: &Runtime, machine: &str, req: Value) -> Result<Value, String> {
    let link_id = {
        let state = rt.state.lock().unwrap();
        match state.links.mesh_for_label(machine) {
            Ok(Some(id)) => id,
            Err(candidates) => {
                return Err(format!("ambiguous machine {machine:?}: {candidates:?}"))
            }
            Ok(None) => state
                .links
                .mesh_identity_rows()
                .into_iter()
                .find_map(|(id, _, fp)| (fp == machine).then_some(id))
                .ok_or("unknown machine")?,
        }
    };
    call_on_link(rt, link_id, req).await
}
pub(super) async fn call_on_link(
    rt: &Runtime,
    link_id: LinkId,
    req: Value,
) -> Result<Value, String> {
    let generation = rt
        .state
        .lock()
        .unwrap()
        .links
        .try_get(link_id)
        .ok_or_else(|| missing_link(link_id, "call peer"))?
        .connection
        .generation;
    call_on(rt, link_id, req, generation, None).await
}
pub(super) async fn call_on(
    rt: &Runtime,
    link_id: LinkId,
    mut req: Value,
    generation: u64,
    fence: Option<tokio::sync::OwnedMutexGuard<()>>,
) -> Result<Value, String> {
    let id = uuid::Uuid::new_v4().to_string();
    req["id"] = json!(id);
    let request_len = req.to_string().len();
    let traffic;
    let (tx, rx) = oneshot::channel();
    let writer = {
        let mut state = rt.state.lock().unwrap();
        let connection = &mut state
            .links
            .try_get_mut(link_id)
            .ok_or_else(|| missing_link(link_id, "call peer"))?
            .connection;
        if connection.generation != generation {
            return Err("link connection changed before send".into());
        }
        let writer = connection.writer.clone().ok_or("not connected to peer")?;
        traffic = connection.traffic.clone();
        connection.pending.insert((generation, id.clone()), tx);
        writer
    };
    let _pending = PendingCall {
        runtime: rt,
        link_id,
        generation,
        id: id.clone(),
    };
    let sent = writer
        .send(super::Push {
            value: req,
            written: None,
            fence,
        })
        .await;
    let result = if sent.is_err() {
        Err("not connected to peer".into())
    } else {
        tokio::select! {
            v = rx => match v {
                Ok(v) if str_field(&v, "type") == "error" => Err(format!(
                    "{}: {}",
                    str_field(&v, "code"),
                    str_field(&v, "message")
                )),
                Ok(v) => Ok(v),
                Err(_) => Err("peer send outcome unknown".into()),
            },
            _ = ack_overdue(rt, traffic, request_len) => {
                Err("peer send outcome unknown".into())
            }
        }
    };
    result
}

pub(super) enum DirectAttempt {
    NoWrite,
    Reply(Value),
    Failed {
        status: &'static str,
        error: &'static str,
    },
}

pub(super) async fn device_attempt(
    rt: &Runtime,
    link_id: LinkId,
    root: &str,
    selected: Option<u64>,
    mut request: Value,
) -> DirectAttempt {
    use DirectAttempt::*;
    let unavailable = |error| Failed {
        status: "unavailable",
        error,
    };
    let unknown = || Failed {
        status: "unknown",
        error: "direct send outcome unknown",
    };
    let id = uuid::Uuid::new_v4().to_string();
    request["id"] = json!(id);
    let request_len = request.to_string().len();
    if request_len > MAX_FRAME {
        return unavailable("encoded send frame exceeds limit");
    }
    #[cfg(not(test))]
    let LinkId::Mesh(peer) = link_id;
    #[cfg(test)]
    let LinkId::Mesh(peer) = link_id
    else {
        return unavailable("invalid direct route");
    };
    let (tx, rx) = oneshot::channel();
    let (loss, mut certificate) = oneshot::channel();
    let traffic;
    let generation = {
        let mut state = rt.state.lock().unwrap();
        if *rt.stop.borrow() || *rt.closing.borrow() {
            return unavailable("intercom is shutting down");
        }
        let up = state.mesh.peer_up(&peer);
        let Some(connection) = state
            .links
            .try_get_mut(link_id)
            .map(|link| &mut link.connection)
        else {
            return NoWrite;
        };
        let Some(writer) = connection.writer.as_ref().filter(|_| up) else {
            return NoWrite;
        };
        if connection.mesh_root != root {
            return unavailable("direct route root mismatch");
        }
        let generation = connection.generation;
        traffic = connection.traffic.clone();
        match selected {
            None => return unavailable("direct route changed before admission"),
            Some(expected) if expected != generation => return NoWrite,
            Some(_) => {}
        }
        match writer.try_send(request.into()) {
            Ok(()) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                return unavailable("direct queue full")
            }
            // The returned packet never entered the generation's writer.
            // Clear the stale handle so later sends do not repeat this path.
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                connection.writer = None;
                return NoWrite;
            }
        }
        connection.pending.insert((generation, id.clone()), tx);
        connection
            .prewrite_loss
            .insert((generation, id.clone()), loss);
        generation
    };
    let _pending = PendingCall {
        runtime: rt,
        link_id,
        generation,
        id,
    };
    let mut stop = rt.stop.subscribe();
    let mut closing = rt.closing.subscribe();
    if *stop.borrow() || *closing.borrow() {
        return unavailable("intercom is shutting down");
    }
    tokio::select! {
        biased;
        _ = stop.changed() => unavailable("intercom is shutting down"),
        _ = closing.changed() => unavailable("intercom is shutting down"),
        result = rx => match result {
            Ok(_) if certificate.try_recv().is_ok() => NoWrite,
            Ok(reply) => Reply(reply),
            Err(_) => unknown(),
        },
        _ = ack_overdue(rt, traffic, request_len) => unknown(),
    }
}

pub(super) const REMOTE_OP_TASKS: usize = 64;

pub(super) fn spawn_remote_op(
    tasks: &mut tokio::task::JoinSet<()>,
    work: impl std::future::Future<Output = ()> + Send + 'static,
) -> bool {
    while tasks.try_join_next().is_some() {}
    if tasks.len() >= REMOTE_OP_TASKS {
        return false;
    }
    tasks.spawn(work);
    true
}
pub(super) fn snapshot_rows(rows: Vec<Value>) -> Vec<Value> {
    rows.into_iter()
        .filter(|v| {
            str_field(v, "machine_id").is_empty() && !str_field(v, "id").starts_with("webhook/")
        })
        .map(super::public_row)
        .collect()
}
