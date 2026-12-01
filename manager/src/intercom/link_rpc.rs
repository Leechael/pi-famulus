use super::{
    frame::MAX_FRAME,
    link::{LegacyActive, LinkId, LinkState},
    str_field, Runtime,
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
        eprintln!("intercom relay: outbox full; dropped oldest idle control");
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
    "not connected to relay"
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
            let link = state.links.try_get(link_id)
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
        let link = state.links.try_get_mut(link_id)
            .ok_or_else(|| missing_link(link_id, "park idle control"))?;
        if link.connection.writer.is_some() && link.connection.generation != generation {
            drop(state);
            continue;
        }
        if link.control_outbox.len() >= 256 {
            link.control_outbox.pop_front();
            eprintln!("intercom relay: outbox full; dropped oldest idle control");
        }
        link.control_outbox.push_back(frame);
        return Ok(());
    }
}
pub(super) fn status_from_call_error(error: &str) -> &'static str {
    if error == "not connected to relay" {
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
    let (capability, generation, connected, legacy_gate) = {
        let state = rt.state.lock().unwrap();
        let Some(link) = state.links.try_get(link_id) else {
            drop(state);
            let error = missing_link(link_id, "send message");
            rt.record_status(mid, "unavailable", false);
            return Ok(json!({"message_id":mid,"status":"unavailable","error":error}));
        };
        (
            link.connection.message_ids,
            link.connection.generation,
            link.connection.writer.is_some(),
            link.legacy_gate.clone(),
        )
    };
    let mesh = matches!(link_id, LinkId::Mesh(_));
    let connected = connected
        && match link_id {
            LinkId::Mesh(peer_id) => rt.state.lock().unwrap().mesh.peer_up(&peer_id),
            _ => true,
        };
    if !connected {
        rt.record_status(mid, "unavailable", false);
        return Ok(
            json!({"message_id":mid,"status":"unavailable","error":"not connected to relay"}),
        );
    }
    if !mesh && origin.starts_with("claude/") && !capability {
        rt.state.lock().unwrap().forget_delivery(mid);
        return Err(
            "upgrade relay: native Claude sends require send_message_id_v1 correlation support"
                .into(),
        );
    }
    let mut request =
        json!({"type":"send","to":target,"body":body,"reply_to":origin,"from_mode":mode});
    if mesh || capability {
        request["message_id"] = json!(mid);
    }
    // Leave headroom for the request id call_on adds.
    if request.to_string().len() + 64 > MAX_FRAME {
        rt.state.lock().unwrap().forget_delivery(mid);
        return Err(format!(
            "message too large for relay: encoded send frame exceeds {MAX_FRAME} bytes"
        ));
    }
    let _gate = if capability {
        None
    } else {
        Some(
            tokio::time::timeout(Duration::from_secs(15), legacy_gate.lock())
                .await
                .map_err(|_| "legacy relay admission timed out".to_string())?,
        )
    };
    if !mesh {
        let rows = rt.directory().await;
        let snapshot =
            json!({"type":"snapshot","machine_id":rt.machine,"sessions":snapshot_rows(rows)});
        let writer = {
            let mut state = rt.state.lock().unwrap();
            let link = state.links.try_get_mut(link_id)
                .ok_or_else(|| missing_link(link_id, "send snapshot"))?;
            if link.connection.generation != generation {
                return Err("relay connection changed before send".into());
            }
            if !capability {
                link.legacy_active = Some(LegacyActive {
                    private_id: mid.into(),
                    current_id: mid.into(),
                    origin: origin.into(),
                    target: target.into(),
                });
            }
            link.connection
                .writer
                .clone()
                .ok_or("not connected to relay")?
        };
        if writer.send(snapshot.into()).await.is_err() {
            if let Some(link) = rt.state.lock().unwrap().links.try_get_mut(link_id) {
                link.legacy_active = None;
            }
            return Err("relay connection changed before send".into());
        }
    }
    let response = call_on(rt, link_id, request, generation, fence).await;
    let mut state = rt.state.lock().unwrap();
    let active = if !capability {
        state.links.try_get_mut(link_id).and_then(|link| link.legacy_active.take())
    } else {
        None
    };
    match response {
        Ok(value) => {
            let assigned = str_field(&value, "message_id");
            let status = if str_field(&value, "status").is_empty() {
                "accepted"
            } else {
                str_field(&value, "status")
            };
            if assigned.is_empty()
                || (capability || mesh) && assigned != mid
                || super::deliveries::rank(status) == 0
                || str_field(&value, "type") != "send"
                || (mesh && status == "queued")
            {
                state.forget_delivery(mid);
                return Ok(
                    json!({"message_id":mid,"error":"protocol error: invalid relay send acknowledgement"}),
                );
            }
            if !capability {
                let current = active
                    .as_ref()
                    .map(|a| a.current_id.as_str())
                    .unwrap_or(mid);
                if current != mid && current != assigned {
                    return Ok(
                        json!({"message_id":current,"status":"unknown","error":"legacy relay ACK conflicts with early receipt; outcome unknown"}),
                    );
                }
                if current != assigned {
                    state.rekey_delivery(current, assigned)?;
                }
            }
            if let Some(delivery) = state.messages.get_mut(assigned) {
                delivery.consider(status, true, rt.clock.now_ms());
            }
            let mut out = json!({"message_id":assigned,"status":status});
            if str_field(&value, "last_hop") == "unencrypted" {
                out["last_hop"] = json!("unencrypted");
            }
            Ok(out)
        }
        Err(error) => {
            let id = active
                .as_ref()
                .map(|a| a.current_id.as_str())
                .unwrap_or(mid);
            let status = status_from_call_error(&error);
            if let Some(delivery) = state.messages.get_mut(id) {
                delivery.consider(status, true, rt.clock.now_ms());
            }
            Ok(json!({"message_id":id,"status":status,"error":error}))
        }
    }
}
pub async fn call(rt: &Runtime, mut req: Value) -> Result<Value, String> {
    let to = {
        let to = str_field(&req, "to");
        if to.is_empty() {
            str_field(&req, "session_id").to_string()
        } else {
            to.to_string()
        }
    };
    if to.is_empty() {
        return Err("not connected to relay".into());
    }
    let link_id = match rt.resolve_with_link(&to).await {
        Ok((_, Some(link_id))) => link_id,
        Ok((_, None)) => return Err("not connected to relay".into()),
        Err(error) => return Err(error),
    };
    let inbound = req["type"] == "inbound";
    if inbound && matches!(link_id, LinkId::Mesh(_)) {
        req["type"] = json!("send");
        if str_field(&req, "to").is_empty() {
            req["to"] = json!(to);
        }
    }
    let mut out = call_on_link(rt, link_id, req).await?;
    if inbound {
        out["type"] = json!("inbound");
    }
    Ok(out)
}
pub(super) async fn call_machine(rt: &Runtime, machine: &str, req: Value) -> Result<Value, String> {
    let link_id = {
        let state = rt.state.lock().unwrap();
        if let Ok(Some(id)) = state.links.mesh_for_label(machine) {
            id
        } else if let Some((id, _, _)) = state
            .links
            .mesh_identity_rows()
            .into_iter()
            .find(|(_, _, fp)| fp == machine)
        {
            id
        } else {
            return Err("unknown machine".into());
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
    let (tx, rx) = oneshot::channel();
    let writer = {
        let mut state = rt.state.lock().unwrap();
        let connection = &mut state.links.try_get_mut(link_id)
            .ok_or_else(|| missing_link(link_id, "call peer"))?
            .connection;
        if connection.generation != generation {
            return Err("relay connection changed before send".into());
        }
        let writer = connection.writer.clone().ok_or("not connected to relay")?;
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
        Err("not connected to relay".into())
    } else {
        tokio::select! {
            v = rx => match v {
                Ok(v) if str_field(&v, "type") == "error" => Err(format!(
                    "{}: {}",
                    str_field(&v, "code"),
                    str_field(&v, "message")
                )),
                Ok(v) => Ok(v),
                Err(_) => Err("relay send outcome unknown".into()),
            },
            _ = rt.clock.sleep("intercom-send-ack", Duration::from_secs(15)) => {
                Err("relay send outcome unknown".into())
            }
        }
    };
    result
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

pub(super) fn snapshot_rows_with_webhooks(rt: &Runtime, sessions: Vec<Value>) -> Vec<Value> {
    let mut rows = snapshot_rows(sessions);
    for endpoint in &rt.cfg.endpoints {
        rows.push(json!({
            "id": format!("webhook/{}", endpoint.name),
            "name": endpoint.name,
            "harness": "webhook",
            "status": "idle",
            "cwd": "",
            "plaintext": true
        }));
    }
    rows
}
