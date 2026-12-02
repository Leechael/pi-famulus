//! Manager adapter for the pre-4b relay fixture protocol. No production dialer.
use super::{
    ingress::{Key, Lifetime, PathTaken},
    link::LinkId,
    link_rpc::{self, DirectAttempt},
    mesh::identity::{self, DeviceIdentity},
    replay::{self, Verified},
    str_field, Runtime, Shared,
};
use crate::intercom::mesh::handshake::base64_encode;
use crate::relay::{
    directory::{Directory, Target},
    fixture_client::{Client, ValidatedDelivery},
    fixture_send::{Routing, Submission},
    manifest::{self, Invalid, Publisher},
    store::recipient_receipt::{Binding, Status},
    wire::{Authority, Outcome, Push, Request, VERSION},
};
use ring::{
    aead,
    rand::{SecureRandom, SystemRandom},
};
use serde_json::{json, Value};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};

#[cfg(test)]
mod tests;

const BUDGET: Duration = Duration::from_secs(5);
type Response = Result<Value, &'static str>;

pub(crate) struct Peer {
    pub(crate) addr: SocketAddr,
    pub(crate) pin: [u8; 32],
    pub(crate) root: Vec<u8>,
    pub(crate) device: DeviceIdentity,
    pub(crate) credential: Vec<u8>,
    // A harness-provisioned shared fixture key, not a production key agreement.
    pub(crate) fixture_key: [u8; 32],
}

#[derive(Clone)]
pub(super) struct Handle {
    config: Arc<Peer>,
    directory: Arc<Mutex<Directory>>,
    identity_stamp: identity::MeshStamp,
    scope: String,
    generation: u64,
    commands: mpsc::Sender<Command>,
}

enum Command {
    Refresh(oneshot::Sender<Result<(), Invalid>>),
    Send {
        target: Target,
        routing: Box<Routing>,
        body: String,
        result: oneshot::Sender<Response>,
    },
}

pub(crate) struct Running {
    handle: Handle,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Running {
    pub(crate) async fn refresh(&self) -> Result<(), Invalid> {
        let (tx, rx) = oneshot::channel();
        self.handle
            .commands
            .try_send(Command::Refresh(tx))
            .map_err(|_| Invalid)?;
        tokio::time::timeout(BUDGET, rx)
            .await
            .map_err(|_| Invalid)?
            .map_err(|_| Invalid)?
    }

    pub(crate) async fn stop(self) {
        self.stop.send_replace(true);
        let _ = self.task.await;
    }
}

pub(crate) async fn attach(rt: &Shared, peer: Arc<Peer>) -> Result<Running, Invalid> {
    let dir = rt.cfg.state_dir.join("mesh");
    let stamp = identity::mesh_stamp(&rt.cfg.state_dir);
    rt.with_ingress(|_| ()).map_err(|_| Invalid)?;
    let directory = Directory::open(&peer.root, &dir, Vec::new())?;
    let (commands, inbox) = mpsc::channel(8);
    let scope = format!(
        "{}@{}/{}/{}",
        base64_encode(&peer.pin),
        peer.addr,
        identity::fingerprint(&peer.root),
        identity::fingerprint(peer.device.spki())
    );
    let config = peer;
    let handle = {
        let mut state = rt.state.lock().unwrap();
        let ingress = &mut state.incoming.replay;
        if ingress.relay.is_some() || ingress.relay_admitting {
            return Err(Invalid);
        }
        ingress.relay_admitting = true;
        ingress.relay_generation += 1;
        Handle {
            scope,
            generation: ingress.relay_generation,
            config,
            directory: Arc::new(Mutex::new(directory)),
            identity_stamp: stamp,
            commands,
        }
    };
    // A dropped attach must not strand the admission slot.
    struct Admitting<'a>(&'a Runtime);
    impl Drop for Admitting<'_> {
        fn drop(&mut self) {
            self.0.state.lock().unwrap().incoming.replay.relay_admitting = false;
        }
    }
    let admission = Admitting(rt);
    let p = &handle.config;
    let mut client = Client::connect(p.addr, p.pin, &p.root, &p.device, &p.credential).await?;
    let snapshot = snapshot(rt, &handle).await;
    if !matches!(
        call(&mut client, snapshot?).await?,
        Outcome::Snapshot { .. }
    ) {
        return Err(Invalid);
    }
    list(rt, &handle, &mut client).await?;
    if !handle.active_config(rt) {
        return Err(Invalid);
    }
    rt.state.lock().unwrap().incoming.replay.relay = Some(handle.clone());
    drop(admission);
    let (stop, stopped) = watch::channel(false);
    let task = tokio::spawn(drive(rt.clone(), handle.clone(), client, inbox, stopped));
    Ok(Running { handle, stop, task })
}

async fn snapshot(rt: &Runtime, handle: &Handle) -> Result<Request, Invalid> {
    let now = rt.clock.now_ms();
    let p = &handle.config;
    let member = manifest::member(&p.root, p.credential.clone(), now)?;
    let rows = rt
        .directory_with_routes()
        .await
        .0
        .into_iter()
        .filter(|row| rt.local_agent(row) && replay::valid_device_session(str_field(row, "id")))
        .map(|row| manifest::Row {
            id: str_field(&row, "id").into(),
            harness: str_field(&row, "harness").into(),
            name: row["name"].as_str().map(str::to_owned),
            cwd: row["cwd"].as_str().map(str::to_owned),
        })
        .collect();
    let manifest = Publisher {
        state: &rt.cfg.state_dir.join("mesh"),
        root: &p.root,
        device: &p.device,
        credential: &p.credential,
    }
    .publish(now, member.evidence.not_after_ms, rows, None)?;
    Ok(Request::Snapshot {
        v: VERSION,
        id: rpc_id(),
        member: base64_encode(&p.credential),
        manifest: base64_encode(&manifest),
    })
}

async fn call(client: &mut Client, request: Request) -> Result<Outcome, Invalid> {
    tokio::time::timeout(BUDGET, client.call(request))
        .await
        .map_err(|_| Invalid)?
}

async fn list(rt: &Runtime, handle: &Handle, client: &mut Client) -> Result<(), Invalid> {
    let Outcome::List { manifests } = call(
        client,
        Request::List {
            v: VERSION,
            id: rpc_id(),
        },
    )
    .await?
    else {
        return Err(Invalid);
    };
    handle
        .directory
        .lock()
        .unwrap()
        .refresh(manifests, rt.clock.now_ms())
}

async fn drive(
    rt: Shared,
    handle: Handle,
    mut client: Client,
    mut inbox: mpsc::Receiver<Command>,
    mut stopped: watch::Receiver<bool>,
) {
    let mut maintenance = tokio::time::interval(Duration::from_millis(100));
    let mut refresh = tokio::time::interval(Duration::from_secs(3));
    refresh.tick().await;
    let mut deliveries = tokio::task::JoinSet::new();
    let mut stop = rt.stop.subscribe();
    let mut closing = rt.closing.subscribe();
    let mut changed = rt.state.lock().unwrap().mesh.wake.clone();
    // Cancellation drops the single client/writer and all pending RPCs before
    // the registration is cleared. Another generation cannot attach earlier.
    let run = async {
        loop {
            if !handle.active_config(&rt) {
                break;
            }
            tokio::select! {
                item = inbox.recv() => match item {
                    Some(Command::Refresh(reply)) => {
                        let result = list(&rt, &handle, &mut client).await;
                        let lost = result.is_err();
                        let _ = reply.send(result);
                        if lost { return Err(Invalid); }
                    }
                    Some(Command::Send {target,routing,body,result}) => {
                        if !result.is_closed() {
                            let ans = submit(&rt,&handle,&mut client,target,*routing,&body).await;
                            let _ = result.send(ans?);
                        }
                    }
                    None => break,
                },
                push = client.next_push(), if deliveries.len() < 16 => match push? {
                    Push::Deliver(deliver) => {
                        if let Ok((verified, label, frame)) = validate(&rt, &handle, deliver) {
                            let rt = rt.clone();
                            deliveries.spawn(async move { rt.inject_replay(verified, &label, &frame).await; });
                        }
                    }
                    Push::Receipt(receipt) => project(&rt, &handle, receipt).await,
                },
                _ = deliveries.join_next(), if !deliveries.is_empty() => {},
                _ = maintenance.tick() => flush(&rt,&handle,&mut client).await?,
                _ = refresh.tick() => list(&rt,&handle,&mut client).await?,
                _ = changed.notified() => {
                    if !matches!(call(&mut client,snapshot(&rt,&handle).await?).await?, Outcome::Snapshot { .. }) { return Err(Invalid); }
                    changed = rt.state.lock().unwrap().mesh.wake.clone();
                }
            }
        }
        Ok::<(), Invalid>(())
    };
    tokio::select! { biased; _ = stopped.changed() => {}, _ = stop.changed() => {}, _ = closing.changed() => {}, _ = run => {} }
    drop(client);
    drop(inbox);
    let mut state = rt.state.lock().unwrap();
    if state
        .incoming
        .replay
        .relay
        .as_ref()
        .is_some_and(|h| h.generation == handle.generation)
    {
        state.incoming.replay.relay = None;
    }
}

impl Handle {
    fn active_config(&self, rt: &Runtime) -> bool {
        !*rt.closing.borrow()
            && !*rt.stop.borrow()
            && self.identity_stamp == identity::mesh_stamp(&rt.cfg.state_dir)
    }
}

async fn submit(
    rt: &Runtime,
    h: &Handle,
    client: &mut Client,
    target: Target,
    routing: Routing,
    body: &str,
) -> Result<Response, Invalid> {
    let p = &h.config;
    if !h.active_config(rt)
        || !h
            .directory
            .lock()
            .unwrap()
            .still_pinned(&target, rt.clock.now_ms())
    {
        return Ok(Err("verified relay route expired or changed"));
    }
    let boxed = fixture_seal(&p.fixture_key, body.as_bytes())?;
    let sub = Submission::sign(&p.root, &p.device, &p.credential, routing.clone(), &boxed)?;
    let envelope = manifest::strict_base64(&sub.opaque)?;
    let binding = Binding {
        root: identity::fingerprint(&p.root),
        origin_device_id: identity::fingerprint(p.device.spki()),
        recipient_device_id: target.device().into(),
        to_session: target.session().into(),
        message_id: routing.message_id.clone(),
        envelope_commitment: manifest::digest(&envelope),
    };
    rt.with_ingress(|ledger| {
        ledger.submit(&h.scope, &binding, target.spki(), routing.expires_at_ms)
    })
    .map_err(|_| Invalid)?
    .map_err(|_| Invalid)?;
    let outcome = call(
        client,
        Request::Send {
            v: VERSION,
            id: rpc_id(),
            submission: sub,
        },
    )
    .await?;
    match outcome {
        Outcome::Accepted {
            message_id, status, ..
        } if message_id == routing.message_id => {
            Ok(Ok(json!({"message_id":message_id,"status":status})))
        }
        Outcome::Error { code, message } => Ok(Ok(
            json!({"message_id":routing.message_id,"error":message,"status":code}),
        )),
        _ => Err(Invalid),
    }
}

fn validate(
    rt: &Runtime,
    h: &Handle,
    deliver: crate::relay::wire::Deliver,
) -> Result<(Verified, String, Value), Invalid> {
    let target = deliver.routing.to_session.clone();
    if !replay::valid_device_session(&target) {
        return Err(Invalid);
    }
    let p = &h.config;
    let now = rt.clock.now_ms();
    let d = ValidatedDelivery::verify(deliver, &p.root, &p.device, &target, now)?;
    let binding = d.binding(&p.root);
    let member = manifest::member(&p.root, d.member, now)?;
    let r = d.routing;
    let from = r.from_session.as_deref().unwrap_or_default();
    let reply = r.reply_to.as_deref().unwrap_or_default();
    if [from, reply]
        .into_iter()
        .any(|s| !s.is_empty() && !replay::valid_device_session(s))
    {
        return Err(Invalid);
    }
    let body = fixture_open(&p.fixture_key, d.fixture_bytes)?;
    let verified = Verified {
        key: Key {
            root: binding.root,
            origin: d.origin,
            id: r.message_id,
        },
        path: PathTaken::Relay {
            scope: h.scope.clone(),
            generation: h.generation,
            recipient: binding.recipient_device_id,
            commitment: binding.envelope_commitment,
        },
        lifetime: Lifetime {
            created_at_ms: r.created_at_ms,
            expires_at_ms: r.expires_at_ms,
        },
    };
    Ok((
        verified,
        member.machine,
        json!({"session_id":target,"from":from,"reply_to":reply,"from_mode":r.from_mode,"body":body}),
    ))
}

async fn project(rt: &Runtime, h: &Handle, r: crate::relay::wire::ReceiptPush) {
    let Ok(Ok(Some((binding, spki)))) =
        rt.with_ingress(|db| db.submission(&h.scope, &r.message_id, rt.clock.now_ms()))
    else {
        return;
    };
    match (r.authority, r.proof) {
        (Authority::Relay, None) if matches!(r.status.as_str(), "held" | "queued" | "expired") => {
            rt.record(
                "relay_status",
                &r.message_id,
                &binding.to_session,
                &r.status,
            );
        }
        (Authority::Recipient, Some(proof))
            if manifest::strict_base64(&proof)
                .is_ok_and(|proof| binding.verify(&spki, &r.status, &proof).is_ok()) =>
        {
            let route_matches = rt
                .state
                .lock()
                .unwrap()
                .messages
                .get(&r.message_id)
                .is_some_and(|d| d.outbound_link.is_none() && d.remote_native);
            if route_matches {
                rt.record(
                    "relay_receipt",
                    &r.message_id,
                    &binding.to_session,
                    &r.status,
                );
                let _ = tokio::time::timeout(
                    BUDGET,
                    rt.receipt(&r.message_id, &binding.to_session, &r.status),
                )
                .await;
            }
        }
        _ => {}
    }
}

pub(super) fn queue_receipt(
    rt: &Runtime,
    key: &Key,
    target: &str,
    path: &PathTaken,
    boundary: u64,
    status: &str,
) {
    if !matches!(status, "delivered" | "read") {
        return;
    }
    let _ = rt.with_ingress(|ledger| {
        ledger.queue(key, target, path, boundary, status, rt.clock.now_ms())
    });
}

async fn flush(rt: &Runtime, h: &Handle, client: &mut Client) -> Result<(), Invalid> {
    let items = rt
        .with_ingress(|db| db.receipts(&h.scope, rt.clock.now_ms()))
        .map_err(|_| Invalid)?
        .map_err(|_| Invalid)?;
    for receipt in items {
        let (
            key,
            target,
            PathTaken::Relay {
                recipient,
                commitment,
                ..
            },
        ) = &receipt.route
        else {
            return Err(Invalid);
        };
        let status = if receipt.status == "read" {
            Status::Read
        } else {
            Status::Delivered
        };
        let binding = Binding {
            root: key.root.clone(),
            origin_device_id: key.origin.clone(),
            recipient_device_id: recipient.clone(),
            to_session: target.clone(),
            message_id: key.id.clone(),
            envelope_commitment: *commitment,
        };
        let proof = base64_encode(&binding.sign(&h.config.device, status)?);
        let outcome = call(
            client,
            Request::Receipt {
                v: VERSION,
                id: rpc_id(),
                origin_device_id: key.origin.clone(),
                message_id: key.id.clone(),
                status: receipt.status.clone(),
                proof,
            },
        )
        .await?;
        if matches!(outcome, Outcome::ReceiptAck { .. }) {
            rt.with_ingress(|db| db.ack(&h.scope, &receipt))
                .map_err(|_| Invalid)?
                .map_err(|_| Invalid)?;
        } else if !matches!(outcome, Outcome::Error { .. }) {
            return Err(Invalid);
        }
    }
    Ok(())
}

// The resolved candidate carries the exact identity and current mesh generation.
// A failover never repeats directory or policy resolution.
pub(super) async fn send(
    rt: &Runtime,
    origin: &str,
    query: &str,
    body: &str,
    mode: &str,
) -> Option<Result<Value, String>> {
    let h = rt.state.lock().unwrap().incoming.replay.relay.clone()?;
    let direct = rt.resolve_with_link(query).await;
    let root = identity::fingerprint(&h.config.root);
    let (session, device, direct_link, pinned) = match direct {
        Ok((_, None)) => return None,
        Ok((row, Some(id))) => {
            let state = rt.state.lock().unwrap();
            let link = state.links.try_get(id)?;
            let session = str_field(&row, "id");
            if !replay::valid_device_session(session) {
                return None;
            }
            let device = link.mesh_fingerprint.clone();
            let pinned = h
                .directory
                .lock()
                .unwrap()
                .resolve(&format!("{session}@{device}"), rt.clock.now_ms())
                .ok();
            (session.to_owned(), device, Some(id), pinned)
        }
        Err(_) => {
            let target = h
                .directory
                .lock()
                .unwrap()
                .resolve(query, rt.clock.now_ms())
                .ok()?;
            (
                target.session().to_owned(),
                target.device().to_owned(),
                None,
                Some(target),
            )
        }
    };
    Some(
        send_resolved(
            rt,
            h,
            origin,
            &session,
            &device,
            direct_link,
            pinned,
            root,
            body,
            mode,
        )
        .await,
    )
}

#[allow(clippy::too_many_arguments)]
async fn send_resolved(
    rt: &Runtime,
    h: Handle,
    origin: &str,
    session: &str,
    device: &str,
    link: Option<LinkId>,
    pinned: Option<Target>,
    root: String,
    body: &str,
    mode: &str,
) -> Result<Value, String> {
    if !h.active_config(rt) {
        return Err("relay configuration changed".into());
    }
    super::check_from_mode(mode)?;
    if rt.cfg.remote_messages == "refuse" {
        return Err(super::delivery::REMOTE_REFUSED.into());
    }
    if !origin.is_empty() {
        let (row, route) = rt.resolve_with_link(origin).await?;
        if route.is_some() || !rt.local_agent(&row) || str_field(&row, "id") != origin {
            return Err("invalid local sender".into());
        }
        if origin.starts_with("claude/") {
            rt.native.check_remote_source(origin)?;
        }
    }
    let now = rt.clock.now_ms();
    let credential = manifest::member(&h.config.root, h.config.credential.clone(), now)
        .map_err(|_| "relay membership unavailable")?;
    let expires = now
        .checked_add(super::prekey::QUEUE_TTL_MS)
        .ok_or("invalid time")?
        .min(credential.evidence.not_after_ms);
    let session_origin = (!origin.is_empty()).then(|| origin.to_owned());
    let mid = rpc_id();
    let routing = Routing {
        message_id: mid.clone(),
        expected_recipient_device_id: device.into(),
        to_session: session.into(),
        from_session: session_origin.clone(),
        reply_to: session_origin,
        from_mode: mode.into(),
        created_at_ms: now,
        expires_at_ms: expires,
    };
    let (link, generation) = {
        let mut state = rt.state.lock().unwrap();
        let candidate = link.or_else(|| {
            state
                .links
                .mesh_identity_rows()
                .into_iter()
                .find(|(_, _, fp)| fp == device)
                .map(|(id, _, _)| id)
        });
        let selected = candidate
            .and_then(|id| state.links.try_get(id))
            .and_then(|l| {
                l.connection
                    .writer
                    .as_ref()
                    .map(|_| l.connection.generation)
            });
        state.prune_deliveries(now);
        state.admit(&mid, origin, session, true, now)?;
        state.messages.get_mut(&mid).unwrap().outbound_link = candidate;
        (candidate, selected)
    };
    let response = async {
        if let Some(link) = link {
            let request = json!({"type":"send","to":session,"body":body,"reply_to":origin,"from_mode":mode,
                "message_id":mid,"created_at_ms":now,"expires_at_ms":expires});
            match link_rpc::device_attempt(rt,link,&root,generation,request).await {
                DirectAttempt::NoWrite => {},
                DirectAttempt::Failed {status,error} => return Ok(json!({"message_id":mid,"status":status,"error":error})),
                DirectAttempt::Reply(v) if v["type"] == "error" => return Ok(json!({"message_id":mid,"status":v["code"],"error":v["message"]})),
                DirectAttempt::Reply(v) if v["type"] == "send" && v["message_id"] == mid && v["status"] == "accepted" => {
                    return Ok(json!({"message_id":mid,"status":"accepted"}));
                }
                DirectAttempt::Reply(_) => return Ok(json!({"message_id":mid,"status":"unknown","error":"invalid direct send acknowledgement"})),
            }
        }
        if !h.active_config(rt) { return Err("relay configuration changed"); }
        let Some(target) = pinned else { return Ok(json!({"message_id":mid,"status":"unavailable","error":"no verified relay target"})); };
        if !target.belongs_to(&h.config.root) || target.device() != device || target.session() != session { return Err("relay route binding mismatch"); }
        {
            let mut state = rt.state.lock().unwrap();
            if state.incoming.replay.relay.as_ref().is_none_or(|live| live.generation != h.generation || live.scope != h.scope) { return Err("relay link unavailable"); }
            // Only after a certified no-write may receipts for this business
            // record become relay-eligible. No provisional direct settlement.
            state.messages.get_mut(&mid).ok_or("delivery route expired")?.outbound_link = None;
        }
        let (tx,rx) = oneshot::channel();
        h.commands.try_send(Command::Send {target,routing:Box::new(routing),body:body.to_owned(),result:tx}).map_err(|_| "relay queue unavailable")?;
        tokio::time::timeout(BUDGET,rx).await.ok().and_then(Result::ok).unwrap_or_else(|| Ok(json!({"message_id":mid,"status":"unknown","error":"relay send outcome unknown"})))
    }.await;
    if let Ok(value) = &response {
        let mut state = rt.state.lock().unwrap();
        if let Some(d) = state.messages.get_mut(&mid) {
            d.consider(str_field(value, "status"), true, rt.clock.now_ms());
        }
    }
    response.map_err(str::to_owned)
}

pub(super) fn merge(rt: &Runtime, rows: &mut Vec<Value>) {
    let (handle, mesh) = {
        let state = rt.state.lock().unwrap();
        let Some(h) = state.incoming.replay.relay.clone() else {
            return;
        };
        (
            h,
            state
                .links
                .routed_directory_rows()
                .into_iter()
                .filter_map(|(id, row)| {
                    let link = state.links.try_get(id)?;
                    Some((
                        link.connection.mesh_root.clone(),
                        link.mesh_fingerprint.clone(),
                        str_field(&row, "id").to_owned(),
                    ))
                })
                .collect::<std::collections::HashSet<_>>(),
        )
    };
    let root = identity::fingerprint(&handle.config.root);
    let own = identity::fingerprint(handle.config.device.spki());
    let local: std::collections::HashSet<_> = rows
        .iter()
        .filter(|r| !super::remote_target(r, &rt.machine))
        .map(|r| str_field(r, "id").to_owned())
        .collect();
    for (device, _label, r) in handle.directory.lock().unwrap().rows(rt.clock.now_ms()) {
        if device == own
            || local.contains(&r.id)
            || mesh.contains(&(root.clone(), device.clone(), r.id.clone()))
        {
            continue;
        }
        // Relay evidence alone cannot establish machine-name uniqueness.
        rows.push(
            json!({"id":r.id,"machine_id":device,"name":r.name,"harness":r.harness,"cwd":r.cwd}),
        );
    }
}

fn rpc_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn fixture_seal(key: &[u8; 32], body: &[u8]) -> Result<Vec<u8>, Invalid> {
    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::CHACHA20_POLY1305, key).map_err(|_| Invalid)?,
    );
    let mut nonce = [0; 12];
    SystemRandom::new().fill(&mut nonce).map_err(|_| Invalid)?;
    let mut data = body.to_vec();
    key.seal_in_place_append_tag(
        aead::Nonce::assume_unique_for_key(nonce),
        aead::Aad::empty(),
        &mut data,
    )
    .map_err(|_| Invalid)?;
    let mut out = nonce.to_vec();
    out.extend(data);
    Ok(out)
}

fn fixture_open(key: &[u8; 32], mut data: Vec<u8>) -> Result<String, Invalid> {
    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::CHACHA20_POLY1305, key).map_err(|_| Invalid)?,
    );
    let (nonce, body) = data.split_first_chunk_mut::<12>().ok_or(Invalid)?;
    let body = key
        .open_in_place(
            aead::Nonce::assume_unique_for_key(*nonce),
            aead::Aad::empty(),
            body,
        )
        .map_err(|_| Invalid)?;
    String::from_utf8(body.to_vec()).map_err(|_| Invalid)
}
