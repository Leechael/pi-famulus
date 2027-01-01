use super::*;
use crate::{
    intercom::{
        endpoints,
        ingress::Post,
        webhook::{self, WebhookMessage},
    },
    relay::endpoint::{self, Claim, Receipt, Status, LAST_HOP},
};

pub(in crate::intercom) fn authorize_ingress(
    rt: &Runtime,
    recipient_device: String,
    target: String,
    endpoint_id: &str,
    body: String,
) -> Result<endpoint::ingress::Signed, Invalid> {
    let h = ingress_handle(rt)?;
    let now = e2ee::local_now(rt)?;
    let p = &h.config;
    if !manifest::fingerprint(&recipient_device) {
        return Err(Invalid);
    }
    let endpoint = endpoints::relay_addresses(rt, p.device.spki())?
        .into_iter()
        .find(|ep| ep.id == endpoint_id)
        .ok_or(Invalid)?;
    let end = manifest::member(&p.root, p.credential.clone(), now)?
        .evidence
        .not_after_ms;
    endpoint::ingress::Signed::sign(
        &p.root,
        &p.device,
        &p.credential,
        endpoint::ingress::Route {
            endpoint,
            recipient_device,
            target,
            message_id: rpc_id(),
            expiry: end.min(now.saturating_add(endpoint::ingress::LIFETIME_MS)),
        },
        body,
    )
}

pub(in crate::intercom) fn verify_ingress(
    rt: &Runtime,
    request: &endpoint::ingress::Signed,
) -> Result<(endpoint::ingress::Route, String), Invalid> {
    let h = ingress_handle(rt)?;
    let now = e2ee::local_now(rt)?;
    let p = &h.config;
    let (route, member) = request.verify(&p.root, p.device.spki(), now)?;
    if !h.permits_peer(rt, &member.spki) {
        return Err(Invalid);
    }
    let mut directory = h.directory.lock().unwrap();
    let ep = &route.endpoint;
    if !directory.accepts_sender(&ep.owner, &member.evidence.signed_bytes, now) {
        return Err(Invalid);
    }
    let target = directory.resolve(&format!("{}@{}", ep.id, ep.owner), now)?;
    if !target
        .endpoint()
        .is_some_and(|ad| ad.address == *ep && ad.machine == member.machine)
    {
        return Err(Invalid);
    }
    Ok((route, member.machine))
}

fn ingress_handle(rt: &Runtime) -> Result<Handle, Invalid> {
    let h = rt
        .state
        .lock()
        .unwrap()
        .incoming
        .replay
        .relay
        .clone()
        .ok_or(Invalid)?;
    if !h.active_config(rt)
        || rt.cfg.remote_messages == "refuse"
        || !matches!(h.crypto, Crypto::Hpke(_))
    {
        return Err(Invalid);
    }
    Ok(h)
}

pub(super) async fn send(
    rt: &Runtime,
    h: &Handle,
    target: Target,
    origin: &str,
    body: &str,
    mode: &str,
) -> Result<Value, String> {
    super::super::check_from_mode(mode)?;
    if rt.cfg.remote_messages == "refuse" || !h.active_config(rt) {
        return Err("remote endpoint unavailable".into());
    }
    if body.len() > endpoint::MAX_BODY {
        return Err("plaintext endpoint body exceeds 64 KiB".into());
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
    let mid = rpc_id();
    let (tx, rx) = oneshot::channel();
    let turn = Turn::new();
    h.commands
        .try_send(Command::Endpoint {
            target: Box::new(target),
            origin: origin.into(),
            mid: mid.clone(),
            body: body.into(),
            turn: turn.clone(),
            result: tx,
        })
        .map_err(|_| "relay queue unavailable")?;
    match queued(turn, rx).await {
        Queued::Answered(response) => response,
        Queued::NotStarted => Ok(
            json!({"message_id":mid,"status":"unavailable","authority":"relay","last_hop":LAST_HOP,"error":"relay send not started"}),
        ),
        Queued::Unknown => Ok(
            json!({"message_id":mid,"status":"unknown","authority":"relay","last_hop":LAST_HOP,"error":"relay send outcome unknown"}),
        ),
    }
        .map_err(str::to_owned)
}

#[allow(clippy::too_many_arguments)] // The link's own state, and the queued command.
pub(super) async fn submit(
    rt: &Runtime,
    h: &Handle,
    client: &mut Client,
    target: Target,
    origin: &str,
    mid: String,
    body: String,
) -> Result<Response, Invalid> {
    let p = &h.config;
    let now = e2ee::local_now(rt)?;
    if !h.active_config(rt) || !h.permits_peer(rt, target.spki()) || !h.directory.lock().unwrap().still_pinned(&target, now) {
        return Ok(Err("verified plaintext endpoint route expired or changed"));
    }
    let ep = target.endpoint().ok_or(Invalid)?;
    let member = manifest::member(&p.root, p.credential.clone(), now)?;
    let expiry = ep
        .expires_at_ms
        .min(member.evidence.not_after_ms)
        .min(now.saturating_add(crate::intercom::prekey::QUEUE_TTL_MS));
    let route = endpoint::Route {
        endpoint: ep.address.clone(),
        message_id: mid.clone(),
        from: (!origin.is_empty()).then(|| origin.into()),
        created_at_ms: now,
        expires_at_ms: expiry,
    };
    let submission = endpoint::Submission::sign(&p.root, &p.device, &p.credential, route, body)?;
    let binding = submission.clone().verify(&p.root, now)?.binding();
    rt.with_ingress(|db| db.track_endpoint(&h.scope, &binding, origin, expiry, now))
        .map_err(|_| Invalid)?
        .map_err(|_| Invalid)?;
    let status = match call_send(
        client,
        Request::PlaintextEndpointSubmit {
            v: VERSION,
            id: rpc_id(),
            submission,
        },
    )
    .await?
    {
        Outcome::EndpointQueued { message_id, .. } if message_id == mid => "queued",
        Outcome::Error { code, .. } => match code.as_str() {
            "not_found" => "not_found",
            "invalid_argument" => "invalid_argument",
            _ => "unavailable",
        },
        _ => return Err(Invalid),
    };
    rt.with_ingress(|db| db.update_endpoint(&h.scope, &mid, Some(status), now))
        .map_err(|_| Invalid)?
        .map_err(|_| Invalid)?;
    Ok(Ok(
        json!({"message_id":mid,"status":status,"last_hop":LAST_HOP,"authority":"relay"}),
    ))
}

pub(super) fn verified_receipt_status(
    rt: &Runtime,
    h: &Handle,
    binding: &endpoint::Binding,
    receipt: &Receipt,
    now: u64,
) -> Option<Status> {
    receipt.verify(binding, &h.config.root, now).ok()
        .filter(|(_, owner)| {
            h.permits_peer(rt, &owner.spki)
                && h.directory.lock().unwrap().accepts_sender(
                    &binding.endpoint.owner, &owner.evidence.signed_bytes, now,
                )
        })
        .map(|(status, _)| status)
}

pub(super) async fn poll_receipt(
    rt: &Shared,
    h: &Handle,
    client: &mut Client,
) -> Result<(), Invalid> {
    let scope = h.scope.clone();
    let Some(pending) = persistence_io(rt, move |db, _| db.pending_endpoint(&scope)).await? else {
        return Ok(());
    };
    let mid = &pending.binding.message_id;
    let result = call(
        client,
        Request::EndpointStatus {
            v: VERSION,
            id: rpc_id(),
            message_id: mid.clone(),
        },
    )
    .await?;
    let now = persistence_io(rt, |db, now| db.floor(now)).await?;
    let unsigned_unknown = matches!(&result, Outcome::EndpointState { unknown: true, receipt: None, .. });
    let status = match result {
        Outcome::EndpointState { receipt: Some(receipt), .. } => {
            verified_receipt_status(rt, h, &pending.binding, &receipt, now)
        }
        _ => None,
    };
    let projected = status.map(Status::as_str).or_else(|| {
        if unsigned_unknown {
            Some("settled_unknown")
        } else {
            (now >= pending.expiry).then_some("expired")
        }
    });
    let (scope, mid_owned) = (h.scope.clone(), mid.clone());
    persistence_io(rt, move |db, _| db.update_endpoint(&scope, &mid_owned, projected, now)).await?;
    if let Some(status) = status {
        let id = &pending.binding.endpoint.id;
        let tx = rt
            .state
            .lock()
            .unwrap()
            .sessions
            .get(&pending.origin)
            .map(|s| s.tx.clone());
        if let Some(tx) = tx {
            let owner = &pending.binding.endpoint.owner;
            let _ = tx.try_send(
                json!({"type":"receipt","message_id":mid,"from":format!("{id}@{owner}"),
                "owner_device":owner,"status":status,"last_hop":LAST_HOP})
                .into(),
            );
        }
    }
    Ok(())
}

pub(super) async fn claim(
    rt: &Shared,
    h: &Handle,
    client: &mut Client,
    posts: &mut tokio::task::JoinSet<(Claim, Finish)>,
) -> Result<(), Invalid> {
    let Outcome::EndpointClaimed { item } = call(
        client,
        Request::EndpointClaim {
            v: VERSION,
            id: rpc_id(),
        },
    )
    .await?
    else {
        return Err(Invalid);
    };
    if let Some(item) = item {
        let (rt, h) = (rt.clone(), h.clone());
        posts.spawn(async move {
            let item = *item;
            let receipt = deliver(
                &rt,
                &h,
                &item.claim,
                item.submission,
                item.dispatch_deadline_ms,
            )
            .await
            .unwrap_or(Finish::Release);
            (item.claim, receipt)
        });
    }
    Ok(())
}

pub(super) enum Finish {
    Release,
    Unknown,
    Proven(Box<Receipt>),
}

impl Finish {
    pub(super) fn parts(self) -> (Option<Receipt>, bool) {
        match self {
            Self::Release => (None, false),
            Self::Unknown => (None, true),
            Self::Proven(receipt) => (Some(*receipt), false),
        }
    }
}

pub(super) async fn deliver(
    rt: &Runtime,
    h: &Handle,
    claim: &Claim,
    submission: endpoint::Submission,
    deadline: u64,
) -> Result<Finish, Invalid> {
    let p = &h.config;
    let now = e2ee::local_now(rt)?;
    // Store admitted this signed body while the claim was live. If its
    // dispatch deadline elapsed in flight, verify at the final live instant
    // so the owner can attest the permanent drop instead of releasing FIFO.
    let verify_at = if now >= deadline {
        deadline.saturating_sub(1)
    } else {
        now
    };
    let verified = submission.verify(&p.root, verify_at)?;
    let b = verified.binding();
    let r = verified.route();
    if b.origin != claim.origin
        || b.message_id != claim.message_id
        || b.endpoint.owner != identity::fingerprint(p.device.spki())
    {
        return Err(Invalid);
    }
    if !h.active_config(rt) {
        return Ok(Finish::Release);
    }
    let prior = rt
        .with_ingress(|db| db.endpoint_post(&b, now))
        .map_err(|_| Invalid)?
        .map_err(|_| Invalid)?;
    match prior {
        Some(Post::Recorded(status)) => {
            return Ok(Finish::Proven(Box::new(Receipt::sign(
                b,
                status,
                &p.device,
                &p.credential,
            )?)));
        }
        Some(Post::Uncertain) => return Ok(Finish::Unknown),
        Some(Post::Conflict) | None => {}
        Some(Post::New | Post::Capacity) => return Err(Invalid),
    }
    let permitted = match h.peer_permission(rt, &verified.member().spki) {
        Ok(permitted) => permitted,
        Err(_) => return Ok(Finish::Release),
    };
    let permanent_rejection = rt.cfg.remote_messages == "refuse"
        || now >= deadline
        || !permitted
        || !h.directory.lock().unwrap().accepts_sender(
            &b.origin,
            &verified.member().evidence.signed_bytes,
            now,
        )
        || !endpoints::relay_addresses(rt, p.device.spki())?.contains(&b.endpoint);
    if permanent_rejection {
        return Ok(Finish::Proven(Box::new(Receipt::sign(
            b,
            Status::Dropped,
            &p.device,
            &p.credential,
        )?)));
    }
    let Some(endpoint_cfg) = endpoints::local(&rt.cfg, &b.endpoint.id) else {
        return Ok(Finish::Proven(Box::new(Receipt::sign(
            b,
            Status::Dropped,
            &p.device,
            &p.credential,
        )?)));
    };
    let post = rt
        .with_ingress(|db| db.reserve_endpoint_post(&b, r.expires_at_ms, now))
        .map_err(|_| Invalid)?
        .map_err(|_| Invalid)?;
    let outcome = match post {
        Post::Recorded(status) => status,
        // Neither case can safely POST: conflict violates the durable binding,
        // while capacity cannot reserve the idempotency record. Settle both so
        // the relay FIFO advances instead of re-claiming its head forever.
        Post::Conflict | Post::Capacity => Status::Dropped,
        // A previous process may have made the HTTP request. The result is
        // not known. Never replay it or attest a terminal HTTP result.
        Post::Uncertain => return Ok(Finish::Unknown),
        Post::New => {
            // An origin-scoped ID on the HTTP wire too, stable across a lost ack.
            let id = format!("{}:{}", b.origin, b.message_id);
            let from = r.from.as_deref().unwrap_or_default();
            let reply = r
                .from
                .as_ref()
                .map(|id| format!("{id}@{}", b.origin))
                .unwrap_or_default();
            let message = WebhookMessage {
                id: &id,
                from,
                reply_to: &reply,
                body: &verified.submission().body,
            };
            let status = match webhook::post_claimed_webhook(endpoint_cfg, &message, &rt.clock).await {
                webhook::ClaimedOutcome::Delivered => Status::Delivered,
                webhook::ClaimedOutcome::Dropped => Status::Dropped,
                webhook::ClaimedOutcome::Unknown => return Ok(Finish::Unknown),
            };
            rt.with_ingress(|db| db.complete_endpoint_post(&b, status))
                .map_err(|_| Invalid)?
                .map_err(|_| Invalid)?;
            status
        }
    };
    Ok(Finish::Proven(Box::new(Receipt::sign(b, outcome, &p.device, &p.credential)?)))
}
