//! Verified direct and encrypted relay traffic converge here after provenance checks.
use super::{
    delivery::{Lanes, MeshDelivery},
    ingress::{Attempt, Key, Ledger, Lifetime, PathTaken, Proven, Reservation, Semantics},
    link::LinkId,
    str_field, Runtime, Shared,
};
use serde_json::{json, Value};

pub(super) const LOCAL_PREFIX: &str = "remote-";

/// The longest id a message from another device may have. Its receipt
/// carries the id back, and may be held for the sender meanwhile.
pub(super) const MESSAGE_ID_MAX: usize = 128;

// How often the bridge looks for ledger records past their retention. The
// retention is days long, so an hour between passes adds under one percent
// to it, and a pass with nothing to remove reads the floor and probes three
// indexes.
const COLLECT_EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);

#[derive(Default)]
pub(super) struct Ingress {
    /// The mesh delivery queues, for `Runtime::drain`.
    pub(super) lanes: std::sync::Weak<Lanes<MeshDelivery>>,
    pub(super) unavailable: bool,
    pub(super) direct_only_fallback: bool,
    changed: std::sync::Arc<tokio::sync::Notify>,
    pub(super) relay_status: super::relay_link::LinkStatus,
    pub(super) relay:  Option<super::relay_link::Handle>,
    #[cfg(test)]
    pub(super) relay_admitting: bool,
    pub(super) relay_generation: u64,
}

pub(super) struct Persistence {
    pub(super) ledger: std::sync::Mutex<Option<Ledger>>,
    pub(super) epoch: uuid::Uuid,
    pub(super) receipts: tokio::sync::Notify,
}

impl Default for Persistence {
    fn default() -> Self {
        Self {
            ledger: Default::default(),
            epoch: uuid::Uuid::new_v4(),
            receipts: Default::default(),
        }
    }
}

#[derive(Clone)]
pub(super) struct Verified {
    pub key: Key,
    pub path: PathTaken,
    pub lifetime: Lifetime,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum InjectionOutcome {
    Written(Proven),
    ProvenNoWrite,
    RetryableNoWrite,
    Uncertain,
}

impl Runtime {
    pub(super) fn has_ingress_store(&self) -> bool {
        self.cfg.state_dir.join("mesh").join("device-ingress.sqlite3").exists()
    }

    #[cfg(feature = "test-clock")]
    pub(crate) async fn collect_ingress_for_test_clock(self: &Shared) -> Result<(), &'static str> {
        if self.has_ingress_store() {
            let rt = self.clone();
            let result = tokio::task::spawn_blocking(move || rt.with_ingress(|db| db.floor(rt.clock.now_ms())).and_then(|r| r)).await;
            if !matches!(result, Ok(Ok(_))) {
                return Err("cannot collect ingress on manual clock advance");
            }
            self.persistence.receipts.notify_one();
        }
        Ok(())
    }

    /// Removes ledger records that have outlived their retention: once when
    /// the bridge starts, then every `COLLECT_EVERY` of the daemon's clock.
    /// A relay link removes them only as a side effect of its own work, and
    /// without a link nothing else does: the ledger of a machine that takes
    /// webhook posts would grow for as long as they arrive.
    pub(super) async fn collect_ingress_periodically(self: &Shared) {
        let mut closing = self.closing.subscribe();
        while !*closing.borrow() {
            let rt = self.clone();
            // The ledger is blocking I/O behind a mutex: a pass runs on a
            // blocking thread, and the lock is never held across an await.
            let pass = tokio::task::spawn_blocking(move || {
                // Don't create a mesh/ledger directory for a local-only manager.
                if !rt.has_ingress_store() {
                    return Ok(false);
                }
                rt.with_ingress(|db| db.collect(rt.clock.now_ms()))
                    .and_then(|more| more)
            });
            let pass = tokio::select! {
                _ = closing.changed() => break,
                pass = pass => pass,
            };
            match pass {
                // A backlog goes one bounded pass at a time, with the ledger
                // free for messages in between.
                Ok(Ok(true)) => continue,
                Ok(Ok(false)) => {}
                _ => eprintln!(
                    "intercom: expired ingress ledger records not removed; trying again in an hour"
                ),
            }
            tokio::select! {
                _ = closing.changed() => break,
                _ = self.clock.sleep("intercom_ledger_collect", COLLECT_EVERY) => {}
            }
        }
    }

    pub(super) fn ingress_forward_jump(&self) -> Option<u64> {
        // Status (also available over the mesh) must not queue behind writes.
        self.persistence.ledger.try_lock().ok()?.as_ref()?.forward_jump().ok()
    }

    pub(super) fn with_ingress<T>(
        &self,
        f: impl FnOnce(&mut Ledger) -> T,
    ) -> Result<T, super::ingress::Unavailable> {
        let mut ledger = self.persistence.ledger.lock().unwrap();
        if ledger.is_none() {
            match Ledger::open(&self.cfg.state_dir.join("mesh")) {
                Ok(opened) => {
                    *ledger = Some(opened);
                    self.state.lock().unwrap().incoming.replay.unavailable = false;
                }
                Err(error) => {
                    drop(ledger);
                    self.state.lock().unwrap().incoming.replay.unavailable = true;
                    return Err(error);
                }
            }
        }
        let ledger = ledger.as_mut().unwrap();
        let result = f(ledger);
        if std::mem::take(&mut ledger.receipt_dirty) {
            self.persistence.receipts.notify_one();
        }
        Ok(result)
    }

    pub(super) async fn replay_receipt(
        &self,
        local_id: &str,
        reporter: &str,
        status: &str,
    ) -> bool {
        if local_id
            .strip_prefix(LOCAL_PREFIX)
            .is_none_or(|x| uuid::Uuid::parse_str(x).is_err())
        {
            return false;
        }
        let proof = match status {
            "delivered" => Proven::Delivered,
            "read" => Proven::Read,
            _ => return true,
        };
        let result = self.with_ingress(|ledger| match proof {
            Proven::Delivered => ledger.delivered(local_id, reporter, self.clock.now_ms()),
            Proven::Read => ledger.read(local_id, reporter, self.clock.now_ms()),
        });
        if let Ok(Ok(Some(attempt))) = result {
            self.emit_replay_receipt(
                &attempt.key,
                &attempt.target,
                &attempt.path,
                attempt.boundary,
                proof.as_str(),
            )
            .await;
        }
        true
    }

    async fn emit_replay_receipt(
        &self,
        key: &Key,
        target: &str,
        path: &PathTaken,
        _boundary: u64,
        status: &str,
    ) {
        match path {
            PathTaken::Direct { epoch, .. } => {
                // The receipt is owed to the device that sent the message, on
                // the connection its link uses now or on its next one. The
                // connection the message came on may have ended since.
                let Some(link) = super::mesh::transport::device_link(&key.origin) else {
                    return;
                };
                if self.persistence.epoch.to_string() != *epoch {
                    return;
                }
                let receipt = json!({"type":"receipt","from":target,"message_id":key.id,"status":status});
                super::link_rpc::owe_receipt(self, link, Some(&key.root), receipt);
            }
            PathTaken::Relay { .. } => {
                super::relay_link::queue_receipt(self, key, target, path, _boundary, status)
            }
        }
    }

    pub(super) async fn settle_replay_rejection(
        &self,
        verified: &Verified,
        target: &str,
        status: &str,
    ) {
        if let Some(boundary) = verified.lifetime.boundary() {
            self.emit_replay_receipt(&verified.key, target, &verified.path, boundary, status)
                .await;
        }
        if status != "refused" && matches!(verified.path, PathTaken::Relay { .. }) {
            let _ = self.with_ingress(|ledger| ledger.release_open(&verified.key));
        }
    }

    async fn reject_replay(
        &self,
        verified: &Verified,
        target: &str,
        status: &str,
    ) -> InjectionOutcome {
        self.settle_replay_rejection(verified, target, status).await;
        InjectionOutcome::ProvenNoWrite
    }

    async fn reject_retryable_relay(
        &self,
        verified: &Verified,
        target: &str,
    ) -> InjectionOutcome {
        self.settle_replay_rejection(verified, target, "dropped").await;
        if matches!(verified.path, PathTaken::Relay { .. }) {
            InjectionOutcome::RetryableNoWrite
        } else {
            InjectionOutcome::ProvenNoWrite
        }
    }

    pub(super) async fn inject_replay(&self, verified: Verified, label: &str, frame: &Value) -> InjectionOutcome {
        use InjectionOutcome::*;

        let target = str_field(frame, "session_id");
        if *self.closing.borrow() || *self.stop.borrow() {
            return self.reject_replay(&verified, target, "dropped").await;
        }
        if self.cfg.remote_messages == "refuse" {
            return self.reject_replay(&verified, target, "refused").await;
        }
        // Address the exact local session, not a matching display name or
        // a remote row. Do not await unrelated directory or overlay RPCs in
        // the gap between HPKE open and the durable injection reservation.
        let plugin = self.state.lock().unwrap().sessions.get(target).map(|s| s.value.clone());
        let row = match plugin {
            Some(row) => Some(row),
            None => self.native.list().await.into_iter().find(|row| str_field(row, "id") == target),
        };
        let Some(row) = row.filter(|row| self.local_agent(row)) else {
            return self.reject_retryable_relay(&verified, target).await;
        };
        let semantics = Semantics {
            target,
            from: str_field(frame, "from"),
            reply_to: str_field(frame, "reply_to"),
            mode: str_field(frame, "from_mode"),
            body: str_field(frame, "body"),
            lifetime: verified.lifetime,
        };
        let changed = self.state.lock().unwrap().incoming.replay.changed.clone();
        let reserve = async {
            loop {
                let next = changed.notified();
                tokio::pin!(next);
                next.as_mut().enable();
                let result = self.with_ingress(|ledger| {
                    ledger.reserve(
                        verified.key.clone(),
                        &semantics,
                        verified.path.clone(),
                        self.clock.now_ms(),
                    )
                });
                if !matches!(result, Ok(Ok(Reservation::InFlight))) {
                    return result;
                }
                next.await;
            }
        };
        let reservation = tokio::time::timeout(std::time::Duration::from_secs(5), reserve).await;
        let (outcome, status) = match reservation.unwrap_or(Ok(Ok(Reservation::InFlight))) {
            Ok(Ok(Reservation::New(attempt))) => {
                let mut guard = Guard {
                    rt: self,
                    attempt: Some(attempt),
                };
                let attempt = guard.attempt.as_ref().unwrap();
                // Keep the signed bare ids in the dedup digest shared by both
                // paths. Expose a device-bound route only at injection.
                let bare = !matches!(verified.path, PathTaken::Relay { .. }) && !takes_qualified_ids(&row);
                let qualify = |id: &str| match bare {
                    true => id.to_owned(),
                    false => qualify(id, &verified.key.origin),
                };
                let from = if semantics.from.is_empty() { label.to_owned() } else { qualify(semantics.from) };
                let local_frame = json!({"type":"deliver","session_id":target,
                    "from":from, "machine_id": label,
                    "body":semantics.body,"reply_to":qualify(semantics.reply_to),"message_id":attempt.local_id});
                let result = self
                    .inject_replay_local(&row, local_frame, semantics.mode)
                    .await;
                let settlement = match result {
                    Written(proof) => Ok(proof),
                    ProvenNoWrite | RetryableNoWrite => Err(false),
                    Uncertain => Err(true),
                };
                let attempt = guard.attempt.take().unwrap();
                match self.with_ingress(|ledger| ledger.finish(&attempt, settlement)) {
                    Ok(Ok(proof)) => {
                        match (proof, result) {
                            (Some(proof), _) => (Written(proof), proof.as_str()),
                            (None, ProvenNoWrite) if matches!(verified.path, PathTaken::Relay { .. }) => {
                                // No terminal relay receipt: reconnect so the relay releases
                                // this claim and may retry the exact queued delivery.
                                return RetryableNoWrite;
                            }
                            (None, ProvenNoWrite) => (ProvenNoWrite, "dropped"),
                            _ => (Uncertain, "unknown"),
                        }
                    }
                    _ => (Uncertain, "unknown"),
                }
            }
            Ok(Ok(Reservation::Existing(Some(proof)))) => (Written(proof), proof.as_str()),
            Ok(Ok(Reservation::Existing(None) | Reservation::InFlight)) => (Uncertain, "unknown"),
            Ok(Ok(Reservation::Conflict)) => (ProvenNoWrite, "refused"),
            Ok(Ok(Reservation::Expired)) => {
                return self.reject_replay(&verified, target, "dropped").await
            }
            Ok(Ok(Reservation::Capacity)) => {
                return self.reject_retryable_relay(&verified, target).await
            }
            // The reservation itself failed, so nothing was written. A receipt
            // would end a relay message: leave it to be delivered again.
            // deferred: no pending-release set for when release_open fails too, or finish fails after ProvenNoWrite | impact: the redelivery is refused as already opened, so the message never reaches its session and later ones pass it | trigger: a report of a message lost after a local storage error
            _ if matches!(verified.path, PathTaken::Relay { .. }) => {
                let _ = self.with_ingress(|ledger| ledger.release_open(&verified.key));
                return RetryableNoWrite;
            }
            // Direct delivers once. `dropped` needs proof that no earlier
            // attempt reserved it either.
            _ if matches!(
                self.with_ingress(|ledger| ledger.holds(&verified.key)),
                Ok(Ok(false))
            ) =>
            {
                (ProvenNoWrite, "dropped")
            }
            _ => (Uncertain, "unknown"),
        };
        if let Some(boundary) = verified.lifetime.boundary() {
            self.emit_replay_receipt(&verified.key, target, &verified.path, boundary, status)
                .await;
        }
        outcome
    }
}

/// A pi extension older than protocol 8 refuses `id@fingerprint` as an
/// address. `_protocol` is the level the session's hello announced.
pub(super) fn takes_qualified_ids(row: &Value) -> bool {
    super::str_field(row, "harness") != "pi" || row["_protocol"].as_u64().is_some_and(|level| level >= 8)
}

/// `id` as the route back to the device it came from. A bare id could be
/// taken by a session of this machine that has the same one.
pub(super) fn qualify(id: &str, device: &str) -> String {
    if id.is_empty() || id.contains('@') {
        id.to_owned()
    } else {
        format!("{id}@{device}")
    }
}

// Cancelling after durable reservation never implicitly releases it.
struct Guard<'a> {
    rt: &'a Runtime,
    attempt: Option<Box<Attempt>>,
}
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if let Some(attempt) = &self.attempt {
            let _ = self
                .rt
                .with_ingress(|ledger| ledger.finish(attempt, Err(true)));
        }
        self.rt
            .state
            .lock()
            .unwrap()
            .incoming
            .replay
            .changed
            .notify_waiters();
    }
}

pub(super) async fn direct(
    rt: &Shared,
    id: LinkId,
    generation: u64,
    frame: &Value,
    lanes: &Lanes<MeshDelivery>,
) -> Value {
    let req_id = &frame["id"];
    let error = |code, message| json!({"type":"error","id":req_id,"rpc_reply":true,"code":code,"message":message});
    let Ok(lifetime) = serde_json::from_value::<Lifetime>(
        json!({"created_at_ms":frame["created_at_ms"],"expires_at_ms":frame["expires_at_ms"]}),
    ) else {
        return error("protocol", "invalid device message lifetime");
    };
    let mid = str_field(frame, "message_id");
    let target = str_field(frame, "to");
    if lifetime.boundary().is_none()
        || !valid_device_session(target)
        || !frame["body"].is_string()
        || mid.is_empty()
        || mid.len() > MESSAGE_ID_MAX
        || !mid.bytes().all(|b| b.is_ascii_graphic())
    {
        return error("protocol", "invalid device message");
    }
    if rt.cfg.remote_messages == "refuse" {
        return error("refused", super::delivery::REMOTE_REFUSED);
    }
    let plugin = rt.state.lock().unwrap().sessions.get(target).map(|session| session.value.clone());
    let row = match plugin {
        Some(row) => Some(row),
        None => rt.native.list().await.into_iter().find(|row| str_field(row, "id") == target),
    };
    if row.as_ref().is_none_or(|row| !rt.local_agent(row)) {
        return error("unknown_session", "unknown exact local device session");
    }
    // Once a direct-only manager falls back, stay on the M1 dedup path for
    // this daemon incarnation. Switching during recovery could inject a copy.
    let direct_only = |state: &super::State| rt.cfg.relay.is_none() && state.incoming.replay.relay.is_none();
    let degraded = {
        let state = rt.state.lock().unwrap();
        direct_only(&state) && state.incoming.replay.direct_only_fallback
    };
    let use_durable = if degraded {
        false
    } else if rt.with_ingress(|_| ()).is_ok() {
        true
    } else {
        let mut state = rt.state.lock().unwrap();
        if !direct_only(&state) {
            return error("unavailable", "ingress ledger unavailable");
        }
        state.incoming.replay.direct_only_fallback = true;
        false
    };
    // Receipts for a message that a replaced connection still delivered go
    // to the connection in use.
    let (key, epoch, label, generation) = {
        let state = rt.state.lock().unwrap();
        let Some(link) = state.links.try_get(id).filter(|link| {
            link.connection.serves(generation)
                && !link.mesh_fingerprint.is_empty()
                && !link.connection.mesh_root.is_empty()
        }) else {
            return error("unavailable", "originating link changed");
        };
        (
            Key {
                root: link.connection.mesh_root.clone(),
                origin: link.mesh_fingerprint.clone(),
                id: mid.into(),
            },
            rt.persistence.epoch.to_string(),
            link.mesh_label.clone(),
            link.connection.generation,
        )
    };
    let origin = str_field(frame, "reply_to");
    let replay = Verified {
        key,
        lifetime,
        path: PathTaken::Direct { generation, epoch },
    };
    let work = MeshDelivery {
        from_link: id,
        peer_label: label,
        replay: use_durable.then_some(replay),
        frame: json!({
            "session_id":target,"body":frame["body"],"from":origin,"reply_to":origin,"from_mode":frame["from_mode"],"message_id":mid,
        }),
        webhook_ack: None,
    };
    if lanes.push(target, work).is_err() {
        return error("unavailable", "delivery queue full");
    }
    json!({"type":"send","id":req_id,"rpc_reply":true,"message_id":mid,"status":"accepted"})
}

pub(crate) fn valid_device_session(id: &str) -> bool {
    super::valid_intercom_id(id)
        && ["pi/", "claude/", "codex/"]
            .iter()
            .any(|prefix| id.starts_with(prefix))
}
