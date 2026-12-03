use super::{link::LinkId, Delivery, State};
use std::collections::{HashMap, HashSet, VecDeque};

pub(super) fn normalize_drop_reason(reason: &str) -> &str {
    match reason {
        "rate-limited" | "duplicate" | "hop-loop" | "hop-runaway" | "queue-full" => reason,
        _ => "",
    }
}

const DEDUP_LIMIT: usize = 4096;

#[derive(Clone)]
struct Injected {
    target: String,
    error: Option<String>,
}
#[derive(Default)]
pub struct InjectionDedup {
    seen: HashMap<String, Injected>,
    order: VecDeque<String>,
    inflight: HashMap<String, Inflight>,
    sources: HashMap<String, InjectionSource>,
    pub(super) replay: super::replay::Ingress,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InjectionSource {
    Unknown,
    Local,
    Link(LinkId),
}
struct Inflight {
    done: tokio::sync::watch::Sender<bool>,
    target: String,
    read: bool,
}
/// One dedup entry carried across an in-place upgrade.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct CarriedInjection {
    pub id: String,
    pub target: String,
    // Keep the carried field name for compatibility; webhook failures are
    // terminal too, so the value need not describe an unknown outcome.
    #[serde(default)]
    pub unknown: Option<String>,
}

impl InjectionDedup {
    pub(super) fn from_carried(entries: Vec<CarriedInjection>) -> Self {
        let mut dedup = Self::default();
        let skip = entries.len().saturating_sub(DEDUP_LIMIT);
        for entry in entries.into_iter().skip(skip) {
            if entry.id.is_empty() {
                continue;
            }
            let injected = Injected {
                target: entry.target,
                error: entry.unknown,
            };
            if dedup.seen.insert(entry.id.clone(), injected).is_some() {
                dedup.order.retain(|seen| *seen != entry.id);
            }
            dedup
                .sources
                .insert(entry.id.clone(), InjectionSource::Unknown);
            dedup.order.push_back(entry.id);
        }
        dedup
    }
    pub(super) fn injecting(&self) -> bool {
        !self.inflight.is_empty()
    }
    pub(super) fn carried(&self) -> Vec<CarriedInjection> {
        self.order
            .iter()
            .filter_map(|id| {
                let entry = self.seen.get(id)?;
                Some(CarriedInjection {
                    id: id.clone(),
                    target: entry.target.clone(),
                    unknown: entry.error.clone(),
                })
            })
            .collect()
    }
}
impl State {
    pub(super) fn remember_injection(&mut self, id: &str, target: &str, error: Option<String>) {
        if id.is_empty() {
            return;
        }
        let State {
            incoming, messages, ..
        } = self;
        let entry = Injected {
            target: target.into(),
            error,
        };
        if incoming.seen.insert(id.into(), entry).is_some() {
            incoming.order.retain(|seen| seen != id);
        }
        incoming.order.push_back(id.into());
        if incoming.order.len() > DEDUP_LIMIT {
            let settled = incoming
                .order
                .iter()
                .position(|id| messages.get(id).is_none_or(|d| rank(&d.status) >= 4))
                .unwrap_or(0);
            if let Some(evicted) = incoming.order.remove(settled) {
                incoming.seen.remove(&evicted);
                incoming.sources.remove(&evicted);
            }
        }
    }
}
impl InjectionDedup {
    fn check_identity(&self, mid: &str, target: &str, source: InjectionSource) -> Result<(), String> {
        if let Some(seen) = self.seen.get(mid).filter(|seen| seen.target != target) {
            return Err(format!(
                "injection identity conflict: message id {mid:?} is already settled for target {:?}",
                seen.target
            ));
        }
        if let Some(inflight) = self.inflight.get(mid).filter(|entry| entry.target != target) {
            return Err(format!(
                "injection identity conflict: message id {mid:?} is already in flight for target {:?}",
                inflight.target
            ));
        }
        if self.sources.get(mid).is_some_and(|existing| *existing != InjectionSource::Unknown && *existing != source) {
            return Err("injection source identity conflict".into());
        }
        Ok(())
    }

    pub(super) fn check_link_identity(&self, mid: &str, target: &str, link: LinkId) -> Result<(), String> {
        self.check_identity(mid, target, InjectionSource::Link(link))
    }
}

struct InjectionAttempt<'a> {
    runtime: &'a super::Runtime,
    id: String,
    target: String,
    outcome: Option<Result<(), String>>,
}
impl Drop for InjectionAttempt<'_> {
    fn drop(&mut self) {
        if self.id.is_empty() {
            return;
        }
        let mut state = self.runtime.state.lock().unwrap();
        let inflight = state.incoming.inflight.remove(&self.id);
        // The target's own read can beat the write ack; it settles the outcome.
        let read = inflight.as_ref().is_some_and(|inflight| inflight.read);
        let settled = match self.outcome.take() {
            _ if read => Some(None),
            Some(Ok(())) => Some(None),
            Some(Err(error)) if self.target.starts_with("webhook/") || error.contains("outcome unknown") => Some(Some(error)),
            Some(Err(_)) => None,
            None => Some(Some("injection outcome unknown: cancelled".into())),
        };
        if let Some(error) = settled {
            state.remember_injection(&self.id, &self.target, error);
        } else {
            state.incoming.sources.remove(&self.id);
        }
        if let Some(inflight) = inflight {
            inflight.done.send_replace(true);
        }
    }
}
impl super::Runtime {
    pub(super) async fn inject_from_link(
        &self,
        link_id: LinkId,
        target: &serde_json::Value,
        frame: serde_json::Value,
        mode: &str,
        pinned: bool,
        fence: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<String, String> {
        self.inject_with_source(
            InjectionSource::Link(link_id),
            target,
            frame,
            mode,
            pinned,
            fence,
        )
        .await
    }

    pub(super) async fn inject_local(
        &self,
        target: &serde_json::Value,
        frame: serde_json::Value,
        mode: &str,
        pinned: bool,
        fence: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<String, String> {
        self.inject_with_source(InjectionSource::Local, target, frame, mode, pinned, fence)
            .await
    }

    // Input already reserved in the durable device ledger. The local wire id
    // is reservation-specific; never consult the legacy business-id cache.
    pub(super) async fn inject_replay_local(&self, target: &serde_json::Value, frame: serde_json::Value, mode: &str) -> super::replay::InjectionOutcome {
        use super::{ingress::Proven, replay::InjectionOutcome::*, str_field};
        if *self.closing.borrow() || *self.stop.borrow() || self.cfg.remote_messages == "refuse" {
            return ProvenNoWrite;
        }
        match str_field(target, "harness") {
            "pi" => match self.push_with_outcome(str_field(target, "id"), frame).await {
                Ok(()) => Written(Proven::Delivered),
                Err((false, _)) => ProvenNoWrite,
                Err((true, _)) => Uncertain,
            },
            "claude" | "codex" => match self.native.send(target, str_field(&frame, "reply_to"), str_field(&frame, "body"), mode, str_field(&frame, "message_id"), None).await.as_deref() {
                Ok("read") => Written(Proven::Read),
                Ok("delivered") => Written(Proven::Delivered),
                _ => Uncertain,
            },
            _ => ProvenNoWrite,
        }
    }

    async fn inject_with_source(
        &self,
        source: InjectionSource,
        target: &serde_json::Value,
        frame: serde_json::Value,
        mode: &str,
        pinned: bool,
        fence: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<String, String> {
        let mid = super::str_field(&frame, "message_id");
        let id = super::str_field(target, "id");
        let mut stop = self.stop.subscribe();
        let mut closing = self.closing.subscribe();
        if *stop.borrow() || *closing.borrow() {
            return Err("intercom is shutting down".into());
        }
        let mut attempt = loop {
            let waiter = {
                let mut state = self.state.lock().unwrap();
                state.incoming.check_identity(mid, id, source)?;
                let waiter = state.incoming.inflight.get(mid).map(|entry| entry.done.subscribe());
                if !mid.is_empty() {
                    state.incoming.sources.insert(mid.to_string(), source);
                }
                if let Some(seen) = state.incoming.seen.get(mid).cloned() {
                    state.remember_injection(mid, &seen.target, seen.error.clone());
                    return seen.error.map_or(Ok("delivered".into()), Err);
                }
                if waiter.is_none() && !mid.is_empty() {
                    state.incoming.inflight.insert(
                        mid.to_string(),
                        Inflight {
                            done: tokio::sync::watch::channel(false).0,
                            target: id.to_string(),
                            read: false,
                        },
                    );
                }
                waiter
            };
            match waiter {
                Some(mut done) => {
                    tokio::select! {_ = stop.changed()=>return Err("intercom is shutting down".into()),_ = closing.changed()=>return Err("intercom is shutting down".into()),_ = done.changed()=>{}}
                }
                None => {
                    break InjectionAttempt {
                        runtime: self,
                        id: mid.to_string(),
                        target: id.to_string(),
                        outcome: None,
                    }
                }
            }
        };
        let origin = super::str_field(&frame, "reply_to");
        let marked_body = (frame["unverified_source"] == true).then(|| format!(
            "[Unverified endpoint source: {}]\n{}",
            super::str_field(&frame, "from"), super::str_field(&frame, "body")));
        let result = match super::str_field(target, "harness") {
            "pi" => if pinned {
                self.push_native_snapshot(target, frame.clone(), fence)
                    .await
            } else {
                self.push(id, frame.clone()).await
            }
            .map(|_| "delivered".to_string()),
            "claude" | "codex" => {
                self.native
                    .send(
                        target,
                        origin,
                        marked_body.as_deref().unwrap_or_else(|| super::str_field(&frame, "body")),
                        mode,
                        mid,
                        fence,
                    )
                    .await
            }
            "webhook" if matches!(source, InjectionSource::Link(LinkId::Mesh(_))) => {
                super::webhook::webhook(
                    &self.cfg,
                    id,
                    super::str_field(&frame, "from"),
                    super::str_field(&frame, "body"),
                    mid,
                )
                .await
            }
            _ => Err("unsupported session harness".into()),
        };
        attempt.outcome = Some(result.as_ref().map(|_| ()).map_err(Clone::clone));
        result
    }
    pub(super) async fn native_receipt(
        &self,
        source: &serde_json::Value,
        frame: &serde_json::Value,
    ) {
        let mid = super::str_field(frame, "orig_msg_id");
        let reporter = super::str_field(source, "id");
        if self.replay_receipt(mid, reporter, super::str_field(frame, "status")).await {
            return;
        }
        let status = if super::str_field(frame, "status") == "expired"
            && super::str_field(frame, "status_detail") == "refused"
        {
            "refused"
        } else {
            super::str_field(frame, "status")
        };
        let (route, reply_link, endpoint_ingress) = {
            let mut state = self.state.lock().unwrap();
            state.prune_deliveries(self.clock.now_ms());
            let delivery = state.messages.get(mid);
            let admitted = delivery.filter(|delivery| !delivery.origin.is_empty());
            if admitted.is_some_and(|delivery| delivery.target != reporter) {
                return;
            }
            let route = admitted.is_some() && state.active(mid);
            let endpoint_ingress = delivery.is_some_and(|delivery| {
                delivery.origin_endpoint.as_ref().is_some_and(|origin| origin["unverified_source"] == true)
            });
            if status == "read" {
                // A native target's read proves the injection as surely as a
                // local one; settle an unknown in-flight outcome exactly like
                // local_receipt does. `delivered` never settles here: native
                // delivery notifications do not prove the frame was injected.
                state.settle_injection_on_read(mid, reporter, true);
            }
            let reply_link = state
                .incoming
                .sources
                .get(mid)
                .and_then(|source| match source {
                    InjectionSource::Link(link_id) => Some(*link_id),
                    InjectionSource::Unknown | InjectionSource::Local => None,
                });
            (route, reply_link, endpoint_ingress)
        };
        if status == "read" && (endpoint_ingress || self.has_ingress_store()) {
            let _ = self.with_ingress(|db| db.read_endpoint_ingress(mid, reporter, self.clock.now_ms()));
        }
        if route {
            self.receipt_with_reason(
                mid,
                reporter,
                status,
                super::str_field(frame, "drop_reason"),
            )
            .await;
            return;
        }
        self.record_status(mid, status, false);
        let mut receipt = serde_json::json!({"type":"receipt","session_id":reporter,"from":reporter,"message_id":mid,"status":status,"reply_to":mid});
        let reason = super::str_field(frame, "drop_reason");
        if matches!(
            reason,
            "rate-limited" | "duplicate" | "hop-loop" | "hop-runaway" | "queue-full"
        ) {
            receipt["drop_reason"] = serde_json::json!(reason);
        }
        if let Some(reply_link) = reply_link {
            self.forward_link_receipt_on(reply_link, receipt).await;
        }
    }
    /// Settle every unread (non-terminal) delivery targeted at `target` as
    /// dropped: the recipient's session is gone for good (its connection
    /// died with no replacement). Senders waiting on read receipts get a
    /// terminal answer instead of a silent "delivered" forever.
    pub async fn settle_unread_target(&self, target: &str, reason: &str) {
        let mids: Vec<String> = {
            let state = self.state.lock().unwrap();
            state
                .messages
                .iter()
                .filter(|(_, delivery)| delivery.target == target && rank(&delivery.status) < 4)
                .map(|(mid, _)| mid.clone())
                .collect()
        };
        for mid in mids {
            self.receipt_with_reason(&mid, target, "dropped", reason).await;
        }
    }
    pub(super) async fn local_receipt(&self, mid: &str, reporter: &str, status: &str) {
        if self.replay_receipt(mid, reporter, status).await {
            return;
        }
        let (route, reply_link, endpoint_ingress) = {
            let mut state = self.state.lock().unwrap();
            state.prune_deliveries(self.clock.now_ms());
            let delivery = state.messages.get(mid);
            let admitted = delivery.filter(|delivery| !delivery.origin.is_empty());
            if admitted.is_some_and(|delivery| delivery.target != reporter) {
                return;
            }
            let route = admitted.is_some() && state.active(mid);
            let endpoint_ingress = delivery.is_some_and(|delivery| {
                delivery
                    .origin_endpoint
                    .as_ref()
                    .is_some_and(|origin| origin["unverified_source"] == true)
            });
            if status == "read" {
                state.settle_injection_on_read(mid, reporter, false);
            }
            let reply_link = state
                .incoming
                .sources
                .get(mid)
                .and_then(|source| match source {
                    InjectionSource::Link(link_id) => Some(*link_id),
                    InjectionSource::Unknown | InjectionSource::Local => None,
                });
            (route, reply_link, endpoint_ingress)
        };
        if status == "read" && (endpoint_ingress || self.has_ingress_store()) {
            let _ = self
                .with_ingress(|db| db.read_endpoint_ingress(mid, reporter, self.clock.now_ms()));
        }
        if route {
            self.receipt(mid, reporter, status).await;
            return;
        }
        self.record_status(mid, status, false);
        if let Some(reply_link) = reply_link {
            self.forward_link_receipt_on(
                reply_link,
                serde_json::json!({"type":"receipt","from":reporter,"message_id":mid,"status":status}),
            )
            .await;
        }
    }
    /// Forwards a receipt frame to its originating link, logging instead of
    /// silently dropping when the link disappeared and never waiting past shutdown.
    async fn forward_link_receipt_on(&self, link_id: LinkId, receipt: serde_json::Value) {
        let mid = super::str_field(&receipt, "message_id").to_string();
        let writer = self
            .state
            .lock()
            .unwrap()
            .links
            .try_get(link_id)
            .and_then(|link| link.connection.writer.clone());
        let Some(writer) = writer else {
            eprintln!("intercom: dropped receipt for {mid}: originating link is offline");
            return;
        };
        let mut stop = self.stop.subscribe();
        let mut closing = self.closing.subscribe();
        // A fresh watch subscription treats the current value as already
        // seen, so changed() alone misses a shutdown signaled before here.
        if *stop.borrow() || *closing.borrow() {
            eprintln!("intercom: dropped receipt for {mid}: intercom is shutting down");
            return;
        }
        let outcome = tokio::select! {
            biased;
            _ = stop.changed() => None,
            _ = closing.changed() => None,
            result = writer.send(receipt.into()) => Some(result),
        };
        match outcome {
            Some(Ok(())) => {}
            Some(Err(_)) => {
                eprintln!("intercom: dropped receipt for {mid}: link channel closed")
            }
            None => {
                eprintln!("intercom: dropped receipt for {mid}: intercom is shutting down")
            }
        }
    }
}

const HISTORY_LIMIT: usize = 4096;
const ROUTE_LIMIT: usize = 1024;
const TTL_MS: u64 = 10 * 60 * 1000;
const APPROVAL_TTL_MS: u64 = 24 * 3600 * 1000;
const RETRY_MIN_MS: u64 = 1000;
const RETRY_MAX_MS: u64 = 30 * 1000;

pub(super) fn rank(status: &str) -> u8 {
    match status {
        "accepted" | "queued" => 1,
        "held" | "unknown" => 2,
        "delivered" => 3,
        "read" | "refused" | "denied" | "expired" | "dropped" | "unavailable"
        | "unknown_session" | "ambiguous" => 4,
        _ => 0,
    }
}
impl Delivery {
    pub fn route_terminal(&self) -> bool {
        if self.origin.is_empty() {
            return false;
        }
        if matches!(self.status.as_str(), "unavailable" | "unknown_session" | "ambiguous") {
            return true;
        }
        if self.target.starts_with("codex/")
            || self.target.starts_with("pi/") && !self.remote_native
        {
            matches!(
                self.status.as_str(),
                "read" | "denied" | "expired" | "refused" | "dropped"
            )
        } else {
            matches!(
                self.status.as_str(),
                "delivered" | "read" | "denied" | "expired" | "refused" | "dropped"
            )
        }
    }
    pub(super) fn ignores(&self, status: &str, relay: bool) -> bool {
        if rank(&self.status) == 4 {
            return status != self.status;
        }
        let requeue = relay
            && status == "queued"
            && matches!(self.status.as_str(), "accepted" | "held" | "unknown");
        if requeue {
            return false;
        }
        if !relay && self.status == "queued" && status == "accepted" {
            return true;
        }
        rank(status) < rank(&self.status) || (self.status == "held" && status == "unknown")
    }
    pub fn consider(&mut self, status: &str, relay: bool, now: u64) -> bool {
        if rank(status) == 0 || self.ignores(status, relay) {
            return false;
        }
        let changed = self.status != status;
        self.status = status.into();
        self.updated_at = now;
        if status == "held" {
            if !self.approval_pin {
                self.approval_pin = true;
                self.lease_at = now;
            }
        } else if self.approval_pin {
            self.approval_pin = false;
            self.lease_at = now;
        }
        if status == "delivered" && !self.route_terminal() {
            self.lease_at = now;
        }
        changed
    }
    fn lease_live(&self, now: u64) -> bool {
        let ttl = if self.approval_pin {
            APPROVAL_TTL_MS
        } else {
            TTL_MS
        };
        now.saturating_sub(self.lease_at) <= ttl
    }
    pub(super) fn retry_due(&self, now: u64) -> bool {
        !self.forwarding && now >= self.retry_at
    }
    pub(super) fn retry_failed(&mut self, now: u64) {
        self.retry_delay = self
            .retry_delay
            .saturating_mul(2)
            .clamp(RETRY_MIN_MS, RETRY_MAX_MS);
        self.retry_at = now.saturating_add(self.retry_delay);
    }
}
impl State {
    /// Settles an injection whose outcome is still unknown when the target's
    /// `read` proves the message reached it: an in-flight write is marked
    /// read-settled (its `Drop` then records a known outcome) and an already
    /// carried unknown outcome is remembered as settled. Shared by
    /// `local_receipt` and `native_receipt`; the reporter kind is restricted
    /// to sessions whose read receipts prove an injection. The target match
    /// itself is the identity check: a read from any other session must never
    /// settle someone else's injection.
    pub(super) fn settle_injection_on_read(&mut self, mid: &str, reporter: &str, native: bool) {
        let proves_injection = if native {
            reporter.starts_with("claude/")
        } else {
            reporter.starts_with("pi/") || reporter.starts_with("codex/")
        };
        if !proves_injection {
            return;
        }
        if let Some(inflight) = self
            .incoming
            .inflight
            .get_mut(mid)
            .filter(|inflight| inflight.target == reporter)
        {
            inflight.read = true;
        } else if self
            .incoming
            .seen
            .get(mid)
            .is_some_and(|seen| seen.target == reporter)
        {
            self.remember_injection(mid, reporter, None);
        }
    }
    pub(super) fn record_status(
        &mut self,
        id: &str,
        status: &str,
        relay: bool,
        now: u64,
    ) -> Result<(), String> {
        if id.is_empty() || rank(status) == 0 {
            return Ok(());
        }
        self.prune_deliveries(now);
        if !self.messages.contains_key(id) {
            self.admit(id, "", "", false, now)?;
        }
        if let Some(delivery) = self.messages.get_mut(id) {
            delivery.consider(status, relay, now);
        }
        Ok(())
    }
    pub fn prune_deliveries(&mut self, now: u64) {
        self.history.retain(|id| {
            self.messages.get(id).is_some_and(|d| {
                d.approval_pin && d.lease_live(now) || now.saturating_sub(d.updated_at) <= TTL_MS
            })
        });
        for pending in [&mut self.pending_local, &mut self.pending_remote] {
            pending.retain(|id| self.messages.get(id).is_some_and(|d| d.lease_live(now)));
        }
        let retained: HashSet<String> = self
            .history
            .iter()
            .chain(self.pending_local.iter())
            .chain(self.pending_remote.iter())
            .cloned()
            .collect();
        self.messages.retain(|id, _| retained.contains(id));
    }
    pub fn admit(
        &mut self,
        id: &str,
        origin: &str,
        target: &str,
        remote: bool,
        now: u64,
    ) -> Result<(), String> {
        let reply_link = None;
        self.prune_deliveries(now);
        if let Some(existing) = self.messages.get(id) {
            if existing.origin != origin
                || existing.target != target
                || existing.reply_link != reply_link
            {
                return Err("delivery identity conflict".into());
            }
            return Ok(());
        }
        let tracked = reply_link.is_some()
            || !remote
                && (target.starts_with("pi/")
                    || target.starts_with("claude/")
                    || target.starts_with("codex/")
                    || origin.starts_with("claude/"))
            || remote && origin.starts_with("claude/");
        let pending = if remote {
            &self.pending_remote
        } else {
            &self.pending_local
        };
        if tracked && pending.len() >= ROUTE_LIMIT {
            return Err("receipt tracking capacity reached".into());
        }
        if self.history.len() >= HISTORY_LIMIT {
            let oldest = self
                .history
                .iter()
                .filter_map(|id| {
                    self.messages
                        .get(id)
                        .filter(|d| rank(&d.status) == 4)
                        .map(|d| (d.updated_at, id.clone()))
                })
                .min();
            if let Some((_, id)) = oldest {
                self.history.remove(&id);
            } else {
                return Err("receipt history capacity reached".into());
            }
        }
        self.messages.insert(
            id.into(),
            Delivery {
                token: std::sync::Arc::new(()),
                origin: origin.into(),
                target: target.into(),
                native_id: String::new(),
                status: "accepted".into(),
                updated_at: now,
                lease_at: now,
                approval_pin: false,
                retry_at: 0,
                retry_delay: 0,
                forwarding: false,
                drop_reason: String::new(),
                reply_link,
                outbound_link: None,
                remote_native: remote && origin.starts_with("claude/") && reply_link.is_none(),
                relay_authority: false,
                target_endpoint: None,
                origin_endpoint: None,
                reply_endpoint: None,
            },
        );
        self.history.insert(id.into());
        if tracked {
            if remote {
                self.pending_remote.insert(id.into());
            } else {
                self.pending_local.insert(id.into());
            }
        }
        Ok(())
    }
    pub fn renew_history(&mut self, id: &str, now: u64) {
        if self.history.contains(id) {
            return;
        }
        self.prune_deliveries(now);
        if self.history.len() < HISTORY_LIMIT {
            self.history.insert(id.into());
        } else if let Some(oldest) = self
            .history
            .iter()
            .filter_map(|id| {
                self.messages
                    .get(id)
                    .filter(|d| rank(&d.status) == 4)
                    .map(|d| (d.updated_at, id.clone()))
            })
            .min()
        {
            self.history.remove(&oldest.1);
            self.history.insert(id.into());
        }
    }
    pub(super) fn track_relay_origin(&mut self, id: &str, origin: &str) -> Result<(), &'static str> {
        if origin.starts_with("pi/") && !self.pending_remote.contains(id) {
            if self.pending_remote.len() >= ROUTE_LIMIT {
                return Err("receipt tracking capacity reached");
            }
            self.pending_remote.insert(id.into());
        }
        Ok(())
    }

    pub fn active(&self, id: &str) -> bool {
        self.pending_local.contains(id) || self.pending_remote.contains(id)
    }
    pub fn commit_delivery(&mut self, id: &str, token: &std::sync::Arc<()>) {
        if self.messages.get(id).is_some_and(|delivery| {
            std::sync::Arc::ptr_eq(&delivery.token, token) && delivery.route_terminal()
        }) {
            self.pending_local.remove(id);
            self.pending_remote.remove(id);
        }
    }
    pub fn forget_delivery(&mut self, id: &str) {
        self.messages.remove(id);
        self.history.remove(id);
        self.pending_local.remove(id);
        self.pending_remote.remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intercom::{
        config::{Config, Identity},
        native::Native,
        Push, Runtime, Session,
    };
    use serde_json::json;
    use std::{sync::Mutex, time::Duration};
    use tokio::sync::{mpsc, watch};

    const OTHER_LINK: LinkId = LinkId::Mesh([1u8; 32]);

    fn runtime() -> Runtime {
        let rt = Runtime {
            persistence: Default::default(),
            cfg: Config {
                local_only: true,
                mcp_listen: String::new(),
                ..Config::default()
            },
            clock: crate::clock::Clock::default(),
            identity: Identity::default(),
            machine: "receipt-retry-fixture".into(),
            stop: watch::channel(false).0,
            closing: watch::channel(false).0,
            rpc_tasks: Mutex::new(Vec::new()),
            native: Native::new(),
            tool_status: tokio::sync::OnceCell::new(),
            mcp_url: Mutex::new(String::new()),
            state: Mutex::new(State {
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
                port_conns: HashSet::new(),
                aliases: HashMap::new(),
                mcp_status: String::new(),
                native_status: String::new(),
                mesh: Default::default(),
            }),
        };
        rt.state.lock().unwrap().links.insert(OTHER_LINK);
        rt
    }
    fn session(tx: mpsc::Sender<Push>, owner: u64, epoch: u64) -> Session {
        Session {
            value: json!({"id":"pi/origin","harness":"pi"}),
            owner,
            epoch,
            tx,
            disconnect: None,
            caps: HashSet::new(),
            idle_since: None,
        }
    }
    #[tokio::test]
    async fn injection_source_is_bound_at_admission() {
        let rt = runtime();
        let target = json!({"id":"pi/target","machine_id":"local-host","harness":"pi"});
        let frame = json!({"type":"deliver","message_id":"same-injection"});
        let (tx, mut rx) = mpsc::channel(1);
        rt.state
            .lock()
            .unwrap()
            .sessions
            .insert("pi/target".into(), session(tx, 1, 1));
        let writer = tokio::spawn(async move {
            let push = rx.recv().await.unwrap();
            push.written.unwrap().send(Ok(())).unwrap();
        });
        assert_eq!(
            rt.inject_local(&target, frame.clone(), "", false, None)
                .await
                .unwrap(),
            "delivered"
        );
        writer.await.unwrap();
        assert_eq!(
            rt.inject_from_link(LinkId::Synthetic, &target, frame, "", false, None)
                .await
                .unwrap_err(),
            "injection source identity conflict"
        );
    }

    #[tokio::test]
    async fn definitive_injection_failure_releases_its_source_binding() {
        let rt = runtime();
        let target = json!({"id":"pi/missing","machine_id":"local-host","harness":"pi"});
        let frame = json!({"type":"deliver","message_id":"retryable-injection"});
        assert!(rt
            .inject_local(&target, frame.clone(), "", false, None)
            .await
            .is_err());
        let error = rt
            .inject_from_link(LinkId::Synthetic, &target, frame, "", false, None)
            .await
            .unwrap_err();
        assert_ne!(error, "injection source identity conflict");
        assert!(!rt
            .state
            .lock()
            .unwrap()
            .incoming
            .sources
            .contains_key("retryable-injection"));
    }

    #[tokio::test]
    async fn receipt_with_reason_replies_only_on_the_deliverys_link() {
        let rt = runtime();
        let (mesh_tx, mut mesh_rx) = mpsc::channel(1);
        let (synthetic_tx, mut synthetic_rx) = mpsc::channel(1);
        {
            let mut state = rt.state.lock().unwrap();
            state.links.insert_synthetic();
            state.links.get_mut(OTHER_LINK).connection.writer = Some(mesh_tx);
            state.links.get_mut(LinkId::Synthetic).connection.writer = Some(synthetic_tx);
            state
                .admit(
                    "linked-receipt",
                    "pi/origin",
                    "pi/target",
                    false,
                    rt.clock.now_ms(),
                )
                .unwrap();
            let delivery = state.messages.get_mut("linked-receipt").unwrap();
            delivery.reply_link = Some(LinkId::Synthetic);
        }
        rt.receipt_with_reason("linked-receipt", "pi/target", "read", "")
            .await;
        let receipt = tokio::time::timeout(Duration::from_secs(1), synthetic_rx.recv())
            .await
            .expect("receipt_with_reason did not use the delivery link")
            .expect("synthetic receipt writer closed");
        assert_eq!(receipt.value["message_id"], "linked-receipt");
        assert!(mesh_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn missing_receipt_provenance_is_not_guessed_when_multiple_links_exist() {
        let rt = runtime();
        let (mesh_tx, mut mesh_rx) = mpsc::channel(1);
        let (synthetic_tx, mut synthetic_rx) = mpsc::channel(1);
        {
            let mut state = rt.state.lock().unwrap();
            state.links.insert_synthetic();
            state.links.get_mut(OTHER_LINK).connection.writer = Some(mesh_tx);
            state.links.get_mut(LinkId::Synthetic).connection.writer = Some(synthetic_tx);
        }

        rt.local_receipt("evicted-source", "pi/target", "read")
            .await;
        assert!(mesh_rx.try_recv().is_err());
        assert!(synthetic_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn inbound_receipt_returns_on_its_originating_link() {
        let rt = runtime();
        let (mesh_tx, mut mesh_rx) = mpsc::channel(2);
        let (synthetic_tx, mut synthetic_rx) = mpsc::channel(2);
        let (target_tx, mut target_rx) = mpsc::channel(1);
        {
            let mut state = rt.state.lock().unwrap();
            state.links.insert_synthetic();
            state.links.get_mut(OTHER_LINK).connection.writer = Some(mesh_tx);
            state.links.get_mut(LinkId::Synthetic).connection.writer = Some(synthetic_tx);
            state
                .sessions
                .insert("pi/target".into(), session(target_tx, 1, 1));
        }
        let delivered = tokio::spawn(async move {
            let push = target_rx.recv().await.unwrap();
            push.written.unwrap().send(Ok(())).unwrap();
        });

        let target = json!({"id":"pi/target","machine_id":"local-host","harness":"pi"});
        assert_eq!(
            rt.inject_from_link(
                LinkId::Synthetic,
                &target,
                json!({"type":"deliver","message_id":"from-synthetic"}),
                "",
                false,
                None,
            )
            .await
            .unwrap(),
            "delivered"
        );
        delivered.await.unwrap();
        rt.local_receipt("from-synthetic", "pi/target", "read")
            .await;
        let receipt = tokio::time::timeout(Duration::from_secs(1), synthetic_rx.recv())
            .await
            .expect("receipt did not arrive on its originating synthetic link")
            .expect("synthetic link writer closed before the receipt arrived");
        assert_eq!(receipt.value["message_id"], "from-synthetic");
        assert!(mesh_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn codex_origin_terminal_receipts_consume_without_a_pi_connection_or_model_turn() {
        let rt = runtime();
        for (mid, target, status) in [
            ("codex-pi-read", "pi/target", "read"),
            ("codex-claude-delivered", "claude/target", "delivered"),
        ] {
            rt.state
                .lock()
                .unwrap()
                .admit(mid, "codex/thread", target, false, rt.clock.now_ms())
                .unwrap();
            rt.receipt(mid, target, "held").await;
            assert!(rt.state.lock().unwrap().active(mid));
            rt.receipt(mid, target, status).await;
            let state = rt.state.lock().unwrap();
            assert_eq!(state.messages[mid].status, status);
            assert!(
                !state.active(mid),
                "Codex receipt delivery is a successful no-op, not a missing Pi session"
            );
        }
    }

    #[tokio::test]
    async fn definitive_webhook_400_is_dropped_for_generic_sender_not_unknown() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut size = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some((_, value)) = line
                    .split_once(':')
                    .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                {
                    size = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut body = vec![0; size];
            reader.read_exact(&mut body).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()["message"]["body"],
                "actual rejected webhook body"
            );
            reader
                .get_mut()
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let mut rt = runtime();
        rt.cfg.endpoints.push(super::super::config::Endpoint {
            name: "reject".into(),
            url: format!("http://{address}"),
            secret: String::new(),
            auth: "hmac".into(),
            relay_plaintext: false,
        });
        let mid = "definitive-webhook-rejection";
        let result = rt
            .send_resolved(
                "pi/origin",
                json!({"id":"webhook/reject","harness":"webhook"}),
                None,
                "actual rejected webhook body",
                "",
                mid,
                None,
                None,
            )
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(result["status"], "dropped");
        assert_eq!(rt.state.lock().unwrap().messages[mid].status, "dropped");
    }

    #[tokio::test]
    async fn rearm_retries_the_original_terminal_delivered_instead_of_considering_a_later_read() {
        let rt = runtime();
        let mid = "terminal-delivered-rearm";
        let target = "claude/target";
        let (dead_tx, dead_rx) = mpsc::channel(4);
        drop(dead_rx);
        {
            let mut state = rt.state.lock().unwrap();
            state
                .sessions
                .insert("pi/origin".into(), session(dead_tx, 1, 1));
            state
                .admit(mid, "pi/origin", target, false, rt.clock.now_ms())
                .unwrap();
        }
        rt.receipt(mid, target, "delivered").await;
        {
            let state = rt.state.lock().unwrap();
            assert!(state.active(mid));
            assert_eq!(state.messages[mid].status, "delivered");
        }
        let (tx, mut rx) = mpsc::channel(4);
        rt.state
            .lock()
            .unwrap()
            .sessions
            .insert("pi/origin".into(), session(tx, 2, 2));
        let observe = async {
            let frame = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap();
            frame.written.unwrap().send(Ok(())).unwrap();
            frame.value
        };
        let (_, frame) = tokio::join!(rt.receipt(mid, target, "read"), observe);
        assert_eq!(
            frame["status"], "delivered",
            "rearm must physically render the first canonical terminal status"
        );
        let state = rt.state.lock().unwrap();
        assert_eq!(state.messages[mid].status, "delivered");
        assert!(!state.active(mid));
    }

    #[tokio::test]
    async fn old_held_written_ack_does_not_consume_a_new_failed_read_callback() {
        let rt = runtime();
        let mid = "held-is-not-terminal-consume";
        let target = "pi/target";
        let (tx, mut rx) = mpsc::channel(4);
        {
            let mut state = rt.state.lock().unwrap();
            state.sessions.insert("pi/origin".into(), session(tx, 1, 1));
            state
                .admit(mid, "pi/origin", target, false, rt.clock.now_ms())
                .unwrap();
        }
        let held = rt.receipt(mid, target, "held");
        tokio::pin!(held);
        let old = tokio::select! {frame=rx.recv()=>frame.unwrap(),_=&mut held=>panic!("held callback must wait for actual-written proof")};
        assert_eq!(old.value["status"], "held");
        let (dead_tx, dead_rx) = mpsc::channel(4);
        drop(dead_rx);
        rt.state
            .lock()
            .unwrap()
            .sessions
            .insert("pi/origin".into(), session(dead_tx, 2, 2));
        rt.receipt(mid, target, "read").await;
        assert!(rt.state.lock().unwrap().active(mid));
        old.written.unwrap().send(Ok(())).unwrap();
        held.await;
        assert!(
            rt.state.lock().unwrap().active(mid),
            "successful old held must not consume the unrendered canonical read"
        );
        let (tx, mut retry) = mpsc::channel(4);
        rt.state
            .lock()
            .unwrap()
            .sessions
            .insert("pi/origin".into(), session(tx, 3, 3));
        let observe = async {
            let frame = retry.recv().await.unwrap();
            assert_eq!(frame.value["status"], "read");
            frame.written.unwrap().send(Ok(())).unwrap();
        };
        tokio::join!(rt.receipt(mid, target, "read"), observe);
        assert!(!rt.state.lock().unwrap().active(mid));
    }

    #[cfg(feature = "test-clock")]
    #[tokio::test]
    async fn old_terminal_written_ack_cannot_consume_a_new_record_with_the_same_id_after_ttl() {
        let mut rt = runtime();
        rt.clock = crate::clock::Clock::manual_for_test();
        let mid = "terminal-record-identity";
        let (tx, mut old_rx) = mpsc::channel(4);
        {
            let mut state = rt.state.lock().unwrap();
            state.sessions.insert("pi/origin".into(), session(tx, 1, 1));
            state
                .admit(
                    mid,
                    "pi/origin",
                    "pi/old-target",
                    false,
                    rt.clock.now_ms(),
                )
                .unwrap();
        }
        let old = rt.receipt(mid, "pi/old-target", "read");
        tokio::pin!(old);
        let old_frame = tokio::select! {frame=old_rx.recv()=>frame.unwrap(),_=&mut old=>panic!("old terminal callback must still be pending")};
        rt.clock.manual().unwrap().advance(TTL_MS + 1);
        let (tx, mut new_rx) = mpsc::channel(4);
        {
            let mut state = rt.state.lock().unwrap();
            state.prune_deliveries(rt.clock.now_ms());
            assert!(!state.messages.contains_key(mid));
            state.sessions.insert("pi/origin".into(), session(tx, 2, 2));
            state
                .admit(
                    mid,
                    "pi/origin",
                    "pi/new-target",
                    false,
                    rt.clock.now_ms(),
                )
                .unwrap();
        }
        let new = rt.receipt(mid, "pi/new-target", "read");
        tokio::pin!(new);
        let new_frame = tokio::select! {frame=new_rx.recv()=>frame.unwrap(),_=&mut new=>panic!("new terminal callback must wait for its own proof")};
        old_frame.written.unwrap().send(Ok(())).unwrap();
        old.await;
        {
            let state = rt.state.lock().unwrap();
            assert_eq!(state.messages[mid].target, "pi/new-target");
            assert!(
                state.active(mid),
                "old terminal ACK must not consume a new pending record"
            );
        }
        new_frame.written.unwrap().send(Ok(())).unwrap();
        new.await;
        assert!(!rt.state.lock().unwrap().active(mid));
    }

    #[tokio::test]
    async fn nonterminal_delivered_updates_query_and_lease_without_rendering_a_duplicate_receipt() {
        let rt = runtime();
        let mid = "delivered-is-not-read";
        let target = "pi/target";
        let (tx, mut rx) = mpsc::channel(4);
        {
            let mut state = rt.state.lock().unwrap();
            state.sessions.insert("pi/origin".into(), session(tx, 1, 1));
            state
                .admit(mid, "pi/origin", target, false, rt.clock.now_ms())
                .unwrap();
        }
        let mut lease = rt.state.lock().unwrap().messages[mid].lease_at;
        for _ in 0..2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let observe = async {
                match tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
                    Ok(Some(frame)) => {
                        frame.written.unwrap().send(Ok(())).unwrap();
                        Some(frame.value)
                    }
                    _ => None,
                }
            };
            let (_, frame) = tokio::join!(rt.receipt(mid, target, "delivered"), observe);
            assert!(
                frame.is_none(),
                "Go suppresses canonical nonterminal delivered callbacks: {frame:?}"
            );
            let state = rt.state.lock().unwrap();
            assert_eq!(state.messages[mid].status, "delivered");
            assert!(state.active(mid));
            assert!(
                state.messages[mid].lease_at > lease,
                "nonterminal delivered must renew the receipt lease"
            );
            lease = state.messages[mid].lease_at;
        }
        let receive = async {
            let frame = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap();
            frame.written.unwrap().send(Ok(())).unwrap();
            frame.value
        };
        let (_, frame) = tokio::join!(rt.receipt(mid, target, "read"), receive);
        assert_eq!(frame["status"], "read");
        assert!(!rt.state.lock().unwrap().active(mid));
    }

    #[tokio::test]
    async fn failed_held_receipt_retries_after_origin_reconnect_and_terminal_commit_consumes_route()
    {
        let rt = runtime();
        let mid = "receipt-held-reconnect";
        let target = "pi/target";
        let (dead_tx, dead_rx) = mpsc::channel(4);
        drop(dead_rx);
        {
            let mut state = rt.state.lock().unwrap();
            state
                .sessions
                .insert("pi/origin".into(), session(dead_tx, 1, 1));
            state
                .admit(mid, "pi/origin", target, false, rt.clock.now_ms())
                .unwrap();
        }
        rt.receipt(mid, target, "held").await;
        {
            let state = rt.state.lock().unwrap();
            assert_eq!(state.messages[mid].status, "held");
            assert!(
                state.active(mid),
                "failed callback must retain its user route"
            );
        }
        let (tx, mut rx) = mpsc::channel(4);
        {
            let mut state = rt.state.lock().unwrap();
            state.sessions.remove("pi/origin");
            state.sessions.insert("pi/origin".into(), session(tx, 2, 2));
        }
        rt.receipt(mid, "pi/forged-reporter", "held").await;
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        for status in ["held", "held", "read"] {
            let receive = async {
                let frame = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                    .await
                    .expect("same legitimate status must retry a pending callback")
                    .unwrap();
                frame.written.unwrap().send(Ok(())).unwrap();
                frame.value
            };
            let (_, frame) = tokio::join!(rt.receipt(mid, target, status), receive);
            assert_eq!(
                frame,
                json!({"type":"receipt","from":target,"status":status,"message_id":mid})
            );
        }
        assert!(!rt.state.lock().unwrap().active(mid));
        rt.receipt(mid, target, "held").await;
        rt.receipt(mid, target, "dropped").await;
        assert_eq!(rt.state.lock().unwrap().messages[mid].status, "read");
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    fn deliver(mid: &str) -> serde_json::Value {
        json!({"type":"deliver","session_id":"pi/target","from":"pi/origin","body":"hello","reply_to":"pi/origin","message_id":mid})
    }
    fn pi_target() -> serde_json::Value {
        json!({"id":"pi/target","harness":"pi"})
    }

    #[test]
    fn held_approval_pin_is_bounded_and_released_once_the_approval_resolves() {
        let rt = runtime();
        let mut state = rt.state.lock().unwrap();
        for id in ["abandoned", "answered"] {
            state
                .admit(id, "pi/origin", "claude/target", false, 0)
                .unwrap();
            state
                .messages
                .get_mut(id)
                .unwrap()
                .consider("held", false, 0);
        }
        state.prune_deliveries(TTL_MS + 1);
        assert!(state.active("abandoned") && state.active("answered"));
        let answered = 2 * TTL_MS;
        state
            .messages
            .get_mut("answered")
            .unwrap()
            .consider("delivered", false, answered);
        state.prune_deliveries(answered + 1);
        assert!(
            state.active("answered"),
            "resolving a long approval restarts the receipt lease"
        );
        state.prune_deliveries(answered + TTL_MS + 1);
        assert!(
            !state.active("answered"),
            "a resolved approval must not stay pinned"
        );
        assert!(state.active("abandoned"));
        state.prune_deliveries(APPROVAL_TTL_MS + 1);
        assert!(
            !state.active("abandoned") && !state.messages.contains_key("abandoned"),
            "an abandoned approval must release its pending quota"
        );
    }

    #[tokio::test]
    async fn maintenance_forwards_stuck_terminal_receipts_concurrently_and_once_at_a_time() {
        let rt = std::sync::Arc::new(runtime());
        let (tx, mut rx) = mpsc::channel(16);
        {
            let mut state = rt.state.lock().unwrap();
            state.sessions.insert("pi/origin".into(), session(tx, 1, 1));
            for mid in ["stuck-a", "stuck-b"] {
                state
                    .admit(
                        mid,
                        "pi/origin",
                        "claude/target",
                        false,
                        rt.clock.now_ms(),
                    )
                    .unwrap();
                state.messages.get_mut(mid).unwrap().consider(
                    "delivered",
                    false,
                    rt.clock.now_ms(),
                );
            }
        }
        let maintenance = tokio::spawn({
            let rt = rt.clone();
            async move { rt.maintenance().await }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
        let mut frames = Vec::new();
        while let Ok(Some(frame)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            frames.push(frame);
        }
        let mut ids = frames
            .iter()
            .map(|frame| frame.value["message_id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        ids.sort();
        assert_eq!(
            ids,
            ["stuck-a", "stuck-b"],
            "one unacknowledged origin write must neither stall nor duplicate the others"
        );
        rt.closing.send_replace(true);
        maintenance.await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_terminal_forward_leaves_the_receipt_retryable() {
        let rt = std::sync::Arc::new(runtime());
        let (tx, mut rx) = mpsc::channel(16);
        {
            let mut state = rt.state.lock().unwrap();
            state.sessions.insert("pi/origin".into(), session(tx, 1, 1));
            state
                .admit(
                    "cut-off",
                    "pi/origin",
                    "claude/target",
                    false,
                    rt.clock.now_ms(),
                )
                .unwrap();
        }
        let forward = rt.receipt_with_reason("cut-off", "claude/target", "read", "");
        let (cancelled, held) = tokio::join!(
            tokio::time::timeout(Duration::from_millis(200), forward),
            rx.recv()
        );
        assert!(
            cancelled.is_err(),
            "the forward must still be awaiting its write"
        );
        drop(held);
        let state = rt.state.lock().unwrap();
        let delivery = &state.messages["cut-off"];
        assert!(
            !delivery.forwarding,
            "a cancelled forward must not block maintenance retries"
        );
        assert!(delivery.retry_due(delivery.retry_at));
    }

    /// The native target re-sends a terminal status after the origin
    /// reconnects (as Claude Code does). If that repeat lands after the first
    /// forward wrote its frame but before the write ack committed the route,
    /// it must not render the same terminal receipt to the origin again.
    /// Covers both in-flight sources: an explicit receipt and a maintenance
    /// retry.
    #[tokio::test]
    async fn repeated_terminal_receipt_during_an_in_flight_forward_reaches_the_origin_once() {
        for source in ["explicit", "maintenance"] {
            let rt = std::sync::Arc::new(runtime());
            let mid = "terminal-in-flight";
            let target = "claude/target";
            let (tx, mut rx) = mpsc::channel(16);
            {
                let mut state = rt.state.lock().unwrap();
                state.sessions.insert("pi/origin".into(), session(tx, 1, 1));
                state
                    .admit(mid, "pi/origin", target, false, rt.clock.now_ms())
                    .unwrap();
            }
            let first = tokio::spawn({
                let rt = rt.clone();
                async move {
                    if source == "explicit" {
                        rt.receipt(mid, target, "denied").await;
                    } else {
                        let delivery = {
                            let mut state = rt.state.lock().unwrap();
                            let delivery = state.messages.get_mut(mid).unwrap();
                            delivery.consider("denied", false, rt.clock.now_ms());
                            delivery.forwarding = true;
                            delivery.clone()
                        };
                        rt.retry_receipt(mid, delivery).await;
                    }
                }
            });
            let frame = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("first terminal forward must write its frame")
                .unwrap();
            assert_eq!(frame.value["status"], "denied");
            // The frame is written but not yet acknowledged: the route is
            // still pending when the target repeats its terminal status.
            let _ = tokio::time::timeout(
                Duration::from_millis(200),
                rt.receipt(mid, target, "denied"),
            )
            .await;
            assert!(
                matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
                "{source}: an in-flight terminal forward was rendered twice"
            );
            frame.written.unwrap().send(Ok(())).unwrap();
            first.await.unwrap();
            assert!(!rt.state.lock().unwrap().active(mid));
            rt.receipt(mid, target, "denied").await;
            assert!(matches!(
                rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
    }

    #[tokio::test]
    async fn maintenance_backs_off_receipt_retries_to_a_failing_origin() {
        let rt = std::sync::Arc::new(runtime());
        let (tx, mut rx) = mpsc::channel(16);
        {
            let mut state = rt.state.lock().unwrap();
            state.sessions.insert("pi/origin".into(), session(tx, 1, 1));
            state
                .admit(
                    "refused-origin",
                    "pi/origin",
                    "claude/target",
                    false,
                    rt.clock.now_ms(),
                )
                .unwrap();
            state.messages.get_mut("refused-origin").unwrap().consider(
                "delivered",
                false,
                rt.clock.now_ms(),
            );
        }
        let maintenance = tokio::spawn({
            let rt = rt.clone();
            async move { rt.maintenance().await }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut attempts = 0;
        while let Ok(Some(frame)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            attempts += 1;
            let _ = frame.written.unwrap().send(Err("origin refused".into()));
        }
        rt.closing.send_replace(true);
        maintenance.await.unwrap();
        assert!(
            (1..=4).contains(&attempts),
            "a failing origin must not be retried every tick: {attempts} attempts in 3s"
        );
        assert!(rt.state.lock().unwrap().active("refused-origin"));
    }

    #[tokio::test]
    async fn unknown_injection_outcome_is_not_reinjected_until_the_target_confirms_it() {
        let rt = runtime();
        let target = pi_target();
        let (tx, mut rx) = mpsc::channel(4);
        rt.state
            .lock()
            .unwrap()
            .sessions
            .insert("pi/target".into(), session(tx, 1, 1));
        let observe = async {
            let frame = rx.recv().await.unwrap();
            drop(frame.written);
        };
        let (first, _) = tokio::join!(
            rt.inject_local(&target, deliver("unknown-outcome"), "", false, None),
            observe
        );
        assert!(first.unwrap_err().contains("outcome unknown"));
        let retry = tokio::time::timeout(
            Duration::from_secs(1),
            rt.inject_local(&target, deliver("unknown-outcome"), "", false, None),
        )
        .await
        .expect("a retry of an unknown outcome must not wait on a second write");
        assert!(retry.unwrap_err().contains("outcome unknown"));
        assert!(
            rx.try_recv().is_err(),
            "an injection with an unknown outcome must not be duplicated"
        );
        rt.local_receipt("unknown-outcome", "pi/target", "read")
            .await;
        assert_eq!(
            rt.inject_local(&target, deliver("unknown-outcome"), "", false, None)
                .await
                .unwrap(),
            "delivered"
        );
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn target_read_during_the_write_settles_an_unknown_outcome() {
        let rt = runtime();
        let target = pi_target();
        let (tx, mut rx) = mpsc::channel(4);
        rt.state
            .lock()
            .unwrap()
            .sessions
            .insert("pi/target".into(), session(tx, 1, 1));
        let observe = async {
            let frame = rx.recv().await.unwrap();
            rt.local_receipt("read-first", "pi/other", "read").await;
            rt.local_receipt("read-first", "pi/target", "read").await;
            drop(frame.written);
        };
        let (first, _) = tokio::join!(
            rt.inject_local(&target, deliver("read-first"), "", false, None),
            observe
        );
        assert!(first.unwrap_err().contains("outcome unknown"));
        assert_eq!(
            rt.inject_local(&target, deliver("read-first"), "", false, None)
                .await
                .unwrap(),
            "delivered",
            "the target's read already proved the injection"
        );
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn handover_dedup_includes_injections_cancelled_by_shutdown() {
        let rt = std::sync::Arc::new(runtime());
        let (tx, mut rx) = mpsc::channel(4);
        rt.state
            .lock()
            .unwrap()
            .sessions
            .insert("pi/target".into(), session(tx, 1, 1));
        let injecting = rt.clone();
        let task = tokio::spawn(async move {
            let _ = injecting
                .inject_local(&pi_target(), deliver("spans-upgrade"), "", false, None)
                .await;
        });
        let held = rx.recv().await.unwrap();
        let running = crate::intercom::Running {
            runtime: rt.clone(),
            tasks: vec![task],
            #[cfg(unix)]
            socket_identity: (0, 0),
            supervision: None,
            config: crate::intercom::config::Config::default(),
        };
        let carried = running.shutdown_for_handover().await;
        drop(held);
        let entry = carried
            .iter()
            .find(|entry| entry.id == "spans-upgrade")
            .expect("an injection still writing at upgrade must be carried");
        assert_eq!(entry.target, "pi/target");
        assert!(entry.unknown.is_some());
    }

    #[tokio::test]
    async fn cancelled_injection_is_not_reinjected() {
        let rt = runtime();
        let target = pi_target();
        let (tx, mut rx) = mpsc::channel(4);
        rt.state
            .lock()
            .unwrap()
            .sessions
            .insert("pi/target".into(), session(tx, 1, 1));
        let first = rt.inject_local(&target, deliver("cancelled"), "", false, None);
        let _written = {
            tokio::pin!(first);
            tokio::select! {
                frame = rx.recv() => frame.unwrap().written,
                _ = &mut first => panic!("injection must wait for the write acknowledgement"),
            }
        };
        let retry = tokio::time::timeout(
            Duration::from_secs(1),
            rt.inject_local(&target, deliver("cancelled"), "", false, None),
        )
        .await
        .expect("a retry of a cancelled injection must not wait on a second write");
        assert!(retry.unwrap_err().contains("outcome unknown"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn injection_dedup_evicts_settled_ids_before_live_ones() {
        let rt = runtime();
        let mut state = rt.state.lock().unwrap();
        state
            .record_status("live-inbound", "accepted", false, 0)
            .unwrap();
        state.remember_injection("live-inbound", "pi/target", None);
        for i in 0..4096 {
            state.remember_injection(&format!("settled-{i}"), "pi/target", None);
        }
        assert!(state.incoming.seen.contains_key("live-inbound"));
        assert!(!state.incoming.seen.contains_key("settled-0"));
        assert_eq!(state.incoming.seen.len(), 4096);
    }

    #[test]
    fn carried_dedup_keeps_targets_and_unknown_outcomes_across_upgrade() {
        let rt = runtime();
        let carried = {
            let mut state = rt.state.lock().unwrap();
            state.remember_injection("delivered", "pi/target", None);
            state.remember_injection("unknown", "pi/other", Some("outcome unknown".into()));
            state.incoming.carried()
        };
        let encoded = serde_json::to_value(&carried).unwrap();
        assert!(encoded.as_array().unwrap().iter().all(|entry| {
            entry
                .as_object()
                .unwrap()
                .keys()
                .all(|key| ["id", "target", "unknown"].contains(&key.as_str()))
        }));
        let carried = serde_json::from_value(encoded).unwrap();
        let restored = InjectionDedup::from_carried(carried);
        assert_eq!(restored.order, ["delivered", "unknown"]);
        assert_eq!(restored.seen["delivered"].target, "pi/target");
        assert_eq!(restored.seen["delivered"].error, None);
        assert_eq!(restored.seen["unknown"].target, "pi/other");
        assert_eq!(
            restored.seen["unknown"].error.as_deref(),
            Some("outcome unknown")
        );
    }

    #[tokio::test]
    async fn carried_dedup_binds_unknown_provenance_on_first_valid_replay() {
        let carried = vec![CarriedInjection {
            id: "carried".into(),
            target: "pi/target".into(),
            unknown: None,
        }];
        let target = json!({"id":"pi/target","harness":"pi"});
        let frame = json!({"type":"deliver","message_id":"carried"});

        let local = runtime();
        local.state.lock().unwrap().incoming = InjectionDedup::from_carried(carried.clone());
        assert_eq!(
            local
                .inject_local(&target, frame.clone(), "", false, None)
                .await
                .unwrap(),
            "delivered"
        );
        assert_eq!(
            local.state.lock().unwrap().incoming.sources["carried"],
            InjectionSource::Local
        );

        let linked = runtime();
        linked.state.lock().unwrap().incoming = InjectionDedup::from_carried(carried);
        assert!(linked
            .inject_from_link(
                LinkId::Synthetic,
                &json!({"id":"pi/other","harness":"pi"}),
                frame.clone(),
                "",
                false,
                None,
            )
            .await
            .is_err());
        assert_eq!(
            linked
                .inject_from_link(LinkId::Synthetic, &target, frame, "", false, None)
                .await
                .unwrap(),
            "delivered"
        );
        assert_eq!(
            linked.state.lock().unwrap().incoming.sources["carried"],
            InjectionSource::Link(LinkId::Synthetic)
        );
    }

    #[tokio::test]
    async fn foreign_read_receipt_cannot_preempt_a_later_real_injection() {
        let rt = runtime();
        let target = pi_target();
        let (tx, mut rx) = mpsc::channel(4);
        rt.state
            .lock()
            .unwrap()
            .sessions
            .insert("pi/target".into(), session(tx, 1, 1));
        rt.local_receipt("preempted", "pi/other", "read").await;
        let observe = async {
            let frame = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("the real delivery must be injected")
                .unwrap();
            frame.written.unwrap().send(Ok(())).unwrap();
        };
        let (result, _) = tokio::join!(
            rt.inject_local(&target, deliver("preempted"), "", false, None),
            observe
        );
        assert_eq!(result.unwrap(), "delivered");
    }

    #[tokio::test]
    async fn settled_injection_reused_for_another_target_is_an_identity_conflict() {
        let rt = runtime();
        let target = pi_target();
        let (tx, mut rx) = mpsc::channel(4);
        rt.state
            .lock()
            .unwrap()
            .sessions
            .insert("pi/target".into(), session(tx, 1, 1));
        let observe = async {
            let frame = rx.recv().await.unwrap();
            frame.written.unwrap().send(Ok(())).unwrap();
        };
        let (first, _) = tokio::join!(
            rt.inject_local(&target, deliver("reused-mid"), "", false, None),
            observe
        );
        assert_eq!(first.unwrap(), "delivered");
        // Reusing the settled message id for a different target must not
        // return the first target's outcome (or skip the injection).
        let other = json!({"id": "pi/other", "harness": "pi"});
        let conflict = rt
            .inject_local(&other, deliver("reused-mid"), "", false, None)
            .await;
        let error = conflict.as_ref().unwrap_err();
        assert!(
            error.contains("injection identity conflict"),
            "wrong outcome: {conflict:?}"
        );
        assert!(
            rx.try_recv().is_err(),
            "an identity conflict must not inject into the second target"
        );
        // The original target keeps its settled outcome.
        assert_eq!(
            rt.inject_local(&target, deliver("reused-mid"), "", false, None)
                .await
                .unwrap(),
            "delivered"
        );
    }

    #[tokio::test]
    async fn in_flight_injection_reused_for_another_target_is_an_identity_conflict() {
        let rt = runtime();
        let target = pi_target();
        let (tx, mut rx) = mpsc::channel(4);
        rt.state
            .lock()
            .unwrap()
            .sessions
            .insert("pi/target".into(), session(tx, 1, 1));
        let first = rt.inject_local(&target, deliver("inflight-mid"), "", false, None);
        tokio::pin!(first);
        let _written = tokio::select! {
            frame = rx.recv() => frame.unwrap().written,
            _ = &mut first => panic!("injection must wait for the write acknowledgement"),
        };
        // A concurrent injection of the same message id for a different
        // target must fail instead of waiting for (and inheriting) the first
        // target's outcome.
        let other = json!({"id": "pi/other", "harness": "pi"});
        let conflict = tokio::time::timeout(
            Duration::from_secs(1),
            rt.inject_local(&other, deliver("inflight-mid"), "", false, None),
        )
        .await
        .expect("an identity conflict must not wait on the in-flight write")
        .unwrap_err();
        assert!(
            conflict.contains("injection identity conflict"),
            "wrong outcome: {conflict}"
        );
        let state = rt.state.lock().unwrap();
        assert!(
            state
                .incoming
                .inflight
                .get("inflight-mid")
                .is_some_and(|inflight| inflight.target == "pi/target" && !inflight.read),
            "the conflicting retry must not disturb the first target's in-flight injection"
        );
        drop(state);
        drop(_written);
    }

    #[tokio::test]
    async fn native_target_read_settles_an_unknown_injection_outcome() {
        let rt = runtime();
        let mid = "native-read-settles";
        {
            let mut state = rt.state.lock().unwrap();
            state.incoming.inflight.insert(
                mid.into(),
                Inflight {
                    done: watch::channel(false).0,
                    target: "claude/target".into(),
                    read: false,
                },
            );
        }
        // A native `read` from the target proves the injection exactly like a
        // local read: the in-flight entry is marked read-settled.
        rt.native_receipt(
            &json!({"id": "claude/target"}),
            &json!({"orig_msg_id": mid, "status": "read"}),
        )
        .await;
        assert!(
            rt.state
                .lock()
                .unwrap()
                .incoming
                .inflight
                .get(mid)
                .is_some_and(|inflight| inflight.read),
            "a native target read must settle the in-flight injection"
        );
        // A native `delivered` never settles: delivery notification does not
        // prove the frame was injected into the target's conversation.
        let other = "native-delivered-settles-nothing";
        {
            let mut state = rt.state.lock().unwrap();
            state.incoming.inflight.insert(
                other.into(),
                Inflight {
                    done: watch::channel(false).0,
                    target: "claude/target".into(),
                    read: false,
                },
            );
        }
        rt.native_receipt(
            &json!({"id": "claude/target"}),
            &json!({"orig_msg_id": other, "status": "delivered"}),
        )
        .await;
        assert!(
            !rt.state
                .lock()
                .unwrap()
                .incoming
                .inflight
                .get(other)
                .unwrap()
                .read,
            "a native delivered must not settle the injection"
        );
        // A native read from a different session must not settle either.
        rt.native_receipt(
            &json!({"id": "claude/stranger"}),
            &json!({"orig_msg_id": other, "status": "read"}),
        )
        .await;
        assert!(
            !rt.state
                .lock()
                .unwrap()
                .incoming
                .inflight
                .get(other)
                .unwrap()
                .read,
            "a read from a non-target native session must not settle the injection"
        );
    }

    #[tokio::test]
    async fn native_read_advances_durable_endpoint_ingress() {
        let dir = crate::relay::tests::TempDir::new();
        let mut rt = runtime();
        rt.cfg.state_dir = dir.0.clone();
        std::fs::create_dir_all(rt.cfg.state_dir.join("mesh")).unwrap();
        let now = rt.clock.now_ms();
        rt.with_ingress(|db| {
            assert!(db.reserve_endpoint_ingress(
                "native-endpoint-ingress", "webhook/source", "claude/target",
                now + 10_000, now,
            ).unwrap());
            db.settle_endpoint_ingress("native-endpoint-ingress", "delivered", now).unwrap();
        }).unwrap();

        rt.native_receipt(
            &json!({"id":"claude/target"}),
            &json!({"orig_msg_id":"native-endpoint-ingress","status":"read"}),
        ).await;

        assert_eq!(rt.endpoint_message_status("native-endpoint-ingress").unwrap().0, "read");
    }

    #[tokio::test]
    async fn receipt_forwarding_does_not_wait_when_shutdown_was_already_signaled() {
        let rt = runtime();
        let (tx, _rx) = mpsc::channel(1);
        tx.send(json!({"type":"fill"}).into()).await.unwrap();
        rt.state
            .lock()
            .unwrap()
            .links
            .get_mut(OTHER_LINK)
            .connection
            .writer = Some(tx);
        rt.stop.send_replace(true);
        tokio::time::timeout(
            Duration::from_millis(100),
            rt.forward_link_receipt_on(
                OTHER_LINK,
                json!({"message_id":"already-stopped"}),
            ),
        )
        .await
        .expect("a pre-existing stop signal left receipt forwarding blocked");
    }
}
