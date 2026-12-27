//! The per-connection intercom port: the ops one connection may issue
//! against the bridge runtime. Two kinds of connection have one.
//!
//! A pi session's famulus manager connection (`intercom` request, protocol
//! 7) registers that session, bound to the hello session identity, and is
//! where its frames are pushed. It is the only way a pi session registers.
//!
//! A connection to the bridge's own socket speaks for no session. It is what
//! the local CLI uses: it lists, sends, watches as a named watcher, and runs
//! the publication, status and herdr ops.

use super::{str_field, Push, Session, Shared};
use serde_json::{json, Value};
use std::collections::HashSet;
use tokio::sync::{mpsc, watch};

/// What a client of the bridge's socket is told when it sends an op that
/// only a session's own connection has. Only a client that registers on
/// this socket reads it. The agent-intercom pi plugin registers on
/// `agent-intercom/client.sock` unless it is pointed here; when it is, it
/// shows this to its user.
const NO_SESSIONS_HERE: &str = "this socket no longer registers sessions: the pi-famulus \
     extension registers pi sessions itself. Remove the agent-intercom pi plugin \
     (agent-intercom-pi) from pi";

/// Who owns the port.
pub enum PortOrigin {
    /// The bridge's own socket (the local CLI). It registers no session.
    Client,
    /// The famulus manager connection: `register` is bound to the hello
    /// session identity; `pi_pid` fills the (publicly stripped) pid; `tx`
    /// takes the session's frames (`deliver`, `receipt`, `idle_notice`, …),
    /// which the daemon relays as `intercom` events, resolving
    /// `Push::written` after the write.
    Manager {
        session_id: String,
        pi_pid: u32,
        tx: mpsc::Sender<Push>,
    },
}

/// One connection's ops and, on a manager connection, its session with the
/// end-of-life cleanup of a closed connection (remove the owned session,
/// settle its idle watchers, unpublish from native adapters).
pub struct Port {
    rt: Shared,
    /// The bridge-runtime connection id (`State::next_conn` space; session
    /// ownership and native alias generations key on it).
    pub conn: u64,
    /// Fired when the session is unpublished remotely (`session_unpublish`),
    /// telling the manager's worker to stop serving this port.
    disconnect: watch::Sender<bool>,
    /// The session id this connection registered, empty before register.
    bound: String,
    origin: PortOrigin,
}

impl Port {
    pub fn new(rt: Shared, origin: PortOrigin) -> Port {
        let conn = {
            let mut s = rt.state.lock().unwrap();
            s.next_conn += 1;
            s.next_conn
        };
        let (disconnect, _) = watch::channel(false);
        Port {
            rt,
            conn,
            disconnect,
            bound: String::new(),
            origin,
        }
    }

    /// A receiver fired when the port's session is unpublished remotely.
    pub fn disconnected(&self) -> watch::Receiver<bool> {
        self.disconnect.subscribe()
    }

    /// Handle one op. The caller answers `Ok` with the value, and `Err` with
    /// the error.
    pub async fn handle(&mut self, req: &Value) -> Result<Value, String> {
        let conn = self.conn;
        let op = str_field(req, "op");
        if op == "send" && req.get("as").is_some() {
            return Err("send as= is no longer supported".into());
        }
        match self.origin {
            // A session's connection has the session ops and nothing else.
            // Before register, only registration and read-only lookups;
            // spoofed origins (reply_to, session ops) are not available at
            // all.
            PortOrigin::Manager { .. } => {
                // `as` would name an arbitrary watcher; a manager connection
                // only ever watches as its own bound session.
                if !str_field(req, "as").is_empty() {
                    return Err(
                        "op as= is not available to a pi session over the manager connection"
                            .into(),
                    );
                }
                let allowed: &[&str] = if self.bound.is_empty() {
                    &["register", "list"]
                } else {
                    &[
                        "register",
                        "unregister",
                        "list",
                        "send",
                        "receipt",
                        "subscribe_idle",
                    ]
                };
                if !allowed.contains(&op) {
                    return Err(if self.bound.is_empty() {
                        "session not registered".to_string()
                    } else {
                        format!(
                            "op {op:?} is not available to a pi session over the manager connection"
                        )
                    });
                }
            }
            // The socket has no session to register, to leave or to
            // acknowledge a message for.
            PortOrigin::Client => {
                if ["register", "unregister", "receipt"].contains(&op) {
                    return Err(NO_SESSIONS_HERE.into());
                }
            }
        }
        if !self.bound.is_empty()
            && ["send", "receipt", "subscribe_idle"].contains(&op)
            && self
                .rt
                .state
                .lock()
                .unwrap()
                .sessions
                .get(&self.bound)
                .is_none_or(|v| v.owner != conn)
        {
            return Err("session ownership ended".into());
        }
        match op {
            "register" => {
                let PortOrigin::Manager {
                    session_id,
                    pi_pid,
                    tx,
                } = &self.origin
                else {
                    return Err(NO_SESSIONS_HERE.into());
                };
                let tx = tx.clone();
                let mut v = req["session"].clone();
                let id = str_field(&v, "id");
                if id.is_empty() {
                    return Err("session.id required".into());
                }
                let id = if id.starts_with("pi/") {
                    id.to_string()
                } else {
                    format!("pi/{id}")
                };
                // The manager connection speaks for exactly one pi session:
                // register is bound to the hello session id, so one
                // connection cannot pose as another.
                if id != format!("pi/{session_id}") {
                    return Err(format!(
                        "session id mismatch: this connection is bound to pi/{session_id}"
                    ));
                }
                v["pid"] = json!(pi_pid);
                v["id"] = json!(id);
                v["harness"] = json!("pi");
                if str_field(&v, "status").is_empty() {
                    v["status"] = json!("idle");
                }
                let caps: HashSet<String> = v["caps"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                // deferred: taking `idle_state_v1` as given for every pi session | impact: none
                // for a session the extension registers, which has always declared it; a
                // registration without it still makes a `notify_idle: false` row, the only local
                // row two native-alias contracts can revoke the idle capability of | trigger:
                // when those contracts revoke it on a remote row instead
                v["notify_idle"] = json!(caps.contains("idle_state_v1"));
                if v.get("name").is_none() {
                    v["name"] = json!("");
                }
                if v.get("cwd").is_none() {
                    v["cwd"] = json!("");
                }
                v.as_object_mut().unwrap().remove("caps");
                let mut cancelled = Vec::new();
                let mut absences = Vec::new();
                {
                    let mut s = self.rt.state.lock().unwrap();
                    if s.unpublished.get(&id).is_some_and(|(_, blocked)| *blocked) {
                        return Err("session is unpublished; restore it with the local CLI".into());
                    }
                    if !self.bound.is_empty()
                        && *self.bound != id
                        && s.sessions
                            .get(&self.bound)
                            .is_some_and(|session| session.owner == conn)
                    {
                        if let Some(old) = s.sessions.remove(&self.bound) {
                            cancelled.push((self.bound.clone(), old.epoch));
                            absences.push((self.bound.clone(), old.owner, old.epoch));
                        }
                        s.exited.insert(self.bound.clone(), self.rt.clock.now_ms());
                        if s.exited.len() > super::EXITED_LIMIT * 2 {
                            let now = self.rt.clock.now_ms();
                            s.exited
                                .retain(|_, at| now.saturating_sub(*at) < super::EXITED_TTL_MS);
                        }
                    }
                    let previous = s
                        .sessions
                        .get(&id)
                        .filter(|session| session.owner == conn)
                        .map(|session| (session.epoch, session.idle_since));
                    let (epoch, idle_since) = if let Some((epoch, idle)) = previous {
                        (
                            epoch,
                            if str_field(&v, "status") == "idle" {
                                idle.or(Some(self.rt.clock.now_ms()))
                            } else {
                                None
                            },
                        )
                    } else {
                        if let Some(old) = s.sessions.get(&id) {
                            cancelled.push((id.clone(), old.epoch));
                        }
                        s.next_epoch += 1;
                        (
                            s.next_epoch,
                            if str_field(&v, "status") == "idle" {
                                Some(self.rt.clock.now_ms())
                            } else {
                                None
                            },
                        )
                    };
                    s.unpublished.remove(&id);
                    s.exited.remove(&id);
                    s.sessions.insert(
                        id.clone(),
                        Session {
                            value: v,
                            owner: conn,
                            epoch,
                            tx,
                            disconnect: Some(self.disconnect.clone()),
                            caps,
                            idle_since,
                        },
                    );
                }
                super::mesh::transport::note_local_sessions_changed(&self.rt);
                self.bound = id.clone();
                for (watcher, epoch) in cancelled {
                    self.rt.cancel_idle_watcher(&watcher, epoch).await;
                }
                for (id, owner, epoch) in absences {
                    self.rt.native.source_unpublished(&id, owner, epoch).await;
                }
                Ok(json!({"session_id":id}))
            }
            "unregister" => {
                let removed = {
                    let mut state = self.rt.state.lock().unwrap();
                    if state
                        .sessions
                        .get(&self.bound)
                        .is_some_and(|session| session.owner == conn)
                    {
                        let removed = state.sessions.remove(&self.bound);
                        let now = self.rt.clock.now_ms();
                        state.exited.insert(self.bound.clone(), now);
                        if state.exited.len() > super::EXITED_LIMIT * 2 {
                            state
                                .exited
                                .retain(|_, at| now.saturating_sub(*at) < super::EXITED_TTL_MS);
                        }
                        removed.map(|session| (self.bound.clone(), session.epoch))
                    } else {
                        None
                    }
                };
                self.bound.clear();
                if let Some((watcher, epoch)) = removed {
                    super::mesh::transport::note_local_sessions_changed(&self.rt);
                    self.rt.cancel_idle_watcher(&watcher, epoch).await;
                    self.rt
                        .native
                        .source_unpublished(&watcher, conn, epoch)
                        .await;
                }
                Ok(json!({}))
            }
            "list" => {
                let (mut rows, partial) = self.rt.directory_listing().await;
                if req["all"] != true {
                    rows.retain(|r| r["all"] != true);
                }
                // Keep the response safely inside client.sock (1 MiB) or manager.sock (4 MiB).
                let byte_budget = match self.origin {
                    PortOrigin::Client => 768 * 1024,
                    PortOrigin::Manager { .. } => 3 * 1024 * 1024,
                };
                // The caller's own row is counted first, so it always fits: a
                // pi session takes a list without itself for a lost port.
                let size = |row: &Value| serde_json::to_vec(row).map_or(0, |v| v.len() + 1);
                let own = |row: &Value| str_field(row, "id") == self.bound;
                let mut used: usize = rows.iter().filter(|row| own(row)).map(size).sum();
                let total = rows.len();
                let mut full = false;
                rows.retain(|row| {
                    if own(row) {
                        return true;
                    }
                    // Sizing a row serializes it: not for one already out.
                    if full {
                        return false;
                    }
                    let n = size(row);
                    full = used > 0 && used + n > byte_budget;
                    if !full {
                        used += n;
                    }
                    !full
                });
                let truncated = rows.len() < total || partial;
                let mut reply = json!({"sessions":rows});
                if truncated {
                    reply["truncated"] = json!(true);
                }
                // The CLI resolves `--machine` against this. A pi session
                // does not ask for it.
                if req["machines"] == true && matches!(self.origin, PortOrigin::Client) {
                    reply["machines"] = self.rt.machines();
                }
                Ok(reply)
            }
            "send" => {
                let reply = str_field(req, "reply_to").to_string();
                let result = self
                    .rt
                    .send(
                        &self.bound,
                        str_field(req, "to"),
                        str_field(req, "body"),
                        &reply,
                        str_field(req, "from_mode"),
                    )
                    .await?;
                Ok(result)
            }
            "receipt" => {
                let status = str_field(req, "status");
                if !["read", "dropped"].contains(&status) || str_field(req, "message_id").is_empty()
                {
                    return Err("message_id required; status must be read or dropped".into());
                }
                self.rt
                    .local_receipt(str_field(req, "message_id"), &self.bound, status)
                    .await;
                Ok(json!({}))
            }
            "subscribe_idle" => {
                self.rt
                    .subscribe(
                        if self.bound.is_empty() {
                            str_field(req, "as")
                        } else {
                            &self.bound
                        },
                        str_field(req, "to"),
                    )
                    .await
            }
            // Test-clock only: an ordered barrier through Desktop's command
            // queue, so tests can check "nothing was sent" without waiting.
            #[cfg(feature = "test-clock")]
            "debug_desktop_flush" => {
                self.rt.native.desktop_flush().await;
                Ok(json!({}))
            }
            // Test-clock only: native base-socket connections accepted and
            // still being handled (an exact "frame processed" barrier).
            #[cfg(all(unix, feature = "test-clock"))]
            "debug_native_base" => Ok(json!({
                "accepted": self.rt.native.base_accepted.load(std::sync::atomic::Ordering::SeqCst),
                "busy": self.rt.native.base_busy.load(std::sync::atomic::Ordering::SeqCst),
            })),
            "idle_status" => {
                let mut s = self.rt.state.lock().unwrap();
                s.subscriptions.retain(|_, w| {
                    w.status == "subscribed"
                        || self.rt.clock.now_ms().saturating_sub(w.updated_at) <= 12 * 3600 * 1000
                });
                let w = s
                    .subscriptions
                    .get(str_field(req, "subscription_id"))
                    .ok_or("unknown subscription id")?;
                Ok(
                    json!({"subscription_id":req["subscription_id"],"status":w.status,"from":w.target,"delivery_mode":w.mode}),
                )
            }
            "session_registrations" | "session_unpublish" | "session_restore" => {
                if !str_field(req, "machine").is_empty() {
                    return Err("session publication operations are local-only".into());
                }
                let absences = {
                    let mut absences = Vec::new();
                    let mut s = self.rt.state.lock().unwrap();
                    if op == "session_registrations" {
                        let mut rows: Vec<_> =
                            s.sessions.values().map(|v| v.value.clone()).collect();
                        if req["all"] == true {
                            for (v, blocked) in s.unpublished.values() {
                                let mut v = v.clone();
                                v["status"] =
                                    json!(if *blocked { "unpublished" } else { "restoring" });
                                rows.push(v);
                            }
                        }
                        rows.sort_by(|a, b| str_field(a, "id").cmp(str_field(b, "id")));
                        return Ok(json!({"sessions":rows}));
                    }
                    let ids = req["args"]
                        .as_array()
                        .ok_or("args must contain 1..128 exact pi/ session IDs")?;
                    if ids.is_empty() || ids.len() > 128 {
                        return Err("args must contain 1..128 exact pi/ session IDs".into());
                    }
                    let mut unique = HashSet::new();
                    for id in ids {
                        let id = id
                            .as_str()
                            .ok_or("invalid local Pi session ID; use an exact full pi/ ID")?;
                        if !id.starts_with("pi/")
                            || id.len() <= 3
                            || id.chars().any(|c| c.is_whitespace() || c.is_control())
                        {
                            return Err(
                                "invalid local Pi session ID; use an exact full pi/ ID".into()
                            );
                        }
                        if !s.sessions.contains_key(id) && !s.unpublished.contains_key(id) {
                            return Err(format!("unknown local Pi registration {id:?}"));
                        }
                        unique.insert(id.to_string());
                    }
                    let additional = unique
                        .iter()
                        .filter(|id| !s.unpublished.contains_key(*id))
                        .count();
                    if op == "session_unpublish" && s.unpublished.len() + additional > 1024 {
                        return Err("unpublished registration capacity reached".into());
                    }
                    for id in unique {
                        if op == "session_restore" {
                            if let Some((_, blocked)) = s.unpublished.get_mut(&id) {
                                *blocked = false;
                            }
                            s.exited.remove(&id);
                        } else {
                            if let Some(v) = s.sessions.remove(&id) {
                                absences.push((id.clone(), v.owner, v.epoch, v.disconnect));
                                s.unpublished.insert(id.clone(), (v.value, true));
                            } else if let Some((_, blocked)) = s.unpublished.get_mut(&id) {
                                *blocked = true;
                            }
                            s.exited.remove(&id);
                        }
                    }
                    absences
                };
                for (id, owner, epoch, disconnect) in absences {
                    self.rt.cancel_idle_watcher(&id, epoch).await;
                    self.rt.native.source_unpublished(&id, owner, epoch).await;
                    if let Some(disconnect) = disconnect {
                        let _ = disconnect.send(true);
                    }
                }
                Ok(json!({}))
            }
            "message_status" => {
                if let Some((status, updated, inbound)) = self
                    .rt
                    .endpoint_message_status(str_field(req, "message_id"))
                {
                    let mut output = json!({"message_id":req["message_id"],"status":status,"updated_at":updated,
                        "last_hop":crate::relay::endpoint::LAST_HOP});
                    if inbound {
                        output["unverified_source"] = json!(true);
                    } else {
                        output["authority"] = json!("relay");
                    }
                    return Ok(output);
                }
                let mut s = self.rt.state.lock().unwrap();
                s.prune_deliveries(self.rt.clock.now_ms());
                if !s.history.contains(str_field(req, "message_id")) {
                    return Ok(json!({"message_id":req["message_id"],"status":"unknown"}));
                }
                let d = s
                    .messages
                    .get(str_field(req, "message_id"))
                    .ok_or("unknown message id")?;
                let mut output = json!({"message_id":req["message_id"],"status":d.status,"updated_at":d.updated_at});
                super::Runtime::add_message_provenance(d, &mut output);
                Ok(output)
            }
            "status" => {
                let machine = str_field(req, "machine");
                if !machine.is_empty() && machine != self.rt.machine {
                    super::engine::call_machine(
                        &self.rt,
                        machine,
                        json!({"type":"status","machine_id":machine}),
                    )
                    .await
                } else {
                    Ok(json!({"report":self.rt.status_report().await}))
                }
            }
            "workspace_list" | "workspace_create" | "workspace_close" | "session_create"
            | "session_close" | "agent_prompt" | "agent_keys" | "agent_read" | "agent_wait" => {
                super::native::herdr(&self.rt, req).await
            }
            _ => Err(format!("unknown op {op:?}")),
        }
    }

    /// End-of-life cleanup when the connection closes: remove the owned
    /// session, settle its idle watchers, unpublish from native adapters.
    /// Idempotent. Returns the session id when this close removed it (the
    /// caller may settle that session's unread deliveries).
    pub async fn close(&mut self) -> Option<String> {
        let removed = {
            let mut state = self.rt.state.lock().unwrap();
            if !self.bound.is_empty()
                && state
                    .sessions
                    .get(&self.bound)
                    .is_some_and(|session| session.owner == self.conn)
            {
                state
                    .sessions
                    .remove(&self.bound)
                    .map(|session| (self.bound.clone(), session.epoch))
            } else {
                None
            }
        };
        let _ = self.disconnect.send(true);
        if let Some((id, epoch)) = removed {
            self.rt.cancel_idle_watcher(&id, epoch).await;
            self.rt
                .native
                .source_unpublished(&id, self.conn, epoch)
                .await;
            self.bound.clear();
            return Some(id);
        }
        self.bound.clear();
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intercom::{engine, Config};

    /// A pi session's port, and the frames pushed to it. A task stands in
    /// for its connection's writer and reports every frame as written.
    fn session_port(rt: &Shared, session: &str) -> (Port, mpsc::UnboundedReceiver<Value>) {
        let (tx, mut pushes) = mpsc::channel::<Push>(8);
        let (seen, pushed) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(push) = pushes.recv().await {
                let _ = seen.send(push.value);
                if let Some(written) = push.written {
                    let _ = written.send(Ok(()));
                }
            }
        });
        let origin = PortOrigin::Manager {
            session_id: session.into(),
            pi_pid: std::process::id(),
            tx,
        };
        (Port::new(rt.clone(), origin), pushed)
    }

    fn register(session: &str) -> Value {
        json!({"op":"register","session":{"id":session,"caps":["read_receipts","idle_state_v1"]}})
    }

    /// A port can outlive its session for a moment: a newer connection
    /// registered it, or the CLI unpublished it, and the manager has not
    /// closed the port yet. Until it does, the port may not send, acknowledge
    /// or watch as the session it no longer has.
    #[tokio::test]
    async fn a_port_that_lost_its_session_is_refused_the_session_ops() {
        let rt = engine::transport_runtime_on(Config::default(), crate::clock::Clock::default());
        let (mut target, mut delivered) = session_port(&rt, "target");
        target.handle(&register("target")).await.unwrap();
        let send = json!({"op":"send","to":"pi/target","body":"as the owner"});
        let session_ops = [
            send.clone(),
            json!({"op":"receipt","message_id":"any","status":"read"}),
            json!({"op":"subscribe_idle","to":"pi/target"}),
        ];

        let (mut first, _first_frames) = session_port(&rt, "owner");
        first.handle(&register("owner")).await.unwrap();
        // While the port has its session, each of the three is served.
        for op in &session_ops {
            let served = first.handle(op).await;
            assert!(served.is_ok(), "{op}: {served:?}");
        }
        assert_eq!(delivered.recv().await.unwrap()["body"], "as the owner");

        // A newer connection registers the session.
        let (mut second, _second_frames) = session_port(&rt, "owner");
        second.handle(&register("owner")).await.unwrap();
        for op in &session_ops {
            assert_eq!(
                first.handle(op).await.unwrap_err(),
                "session ownership ended",
                "{op}"
            );
        }
        second.handle(&send).await.unwrap();
        assert_eq!(delivered.recv().await.unwrap()["from"], "pi/owner");

        // The CLI unpublishes the session.
        let mut cli = Port::new(rt.clone(), PortOrigin::Client);
        cli.handle(&json!({"op":"session_unpublish","args":["pi/owner"]}))
            .await
            .unwrap();
        for op in &session_ops {
            assert_eq!(
                second.handle(op).await.unwrap_err(),
                "session ownership ended",
                "{op}"
            );
        }
        // Nothing a refused port sent reached the target.
        assert!(delivered.try_recv().is_err());
    }

    /// A session id names one session. Another whose name merely contains
    /// it must not receive what was sent there.
    #[tokio::test]
    async fn a_session_id_resolves_exactly_or_not_at_all() {
        let rt = engine::transport_runtime_on(Config::default(), crate::clock::Clock::default());
        let (mut port, _pushes) = session_port(&rt, "other");
        let mut req = register("other");
        req["session"]["name"] = json!("reply to pi/gone and webhook/a:b+c");
        port.handle(&req).await.unwrap();
        for id in ["pi/gone", "webhook/a:b+c"] {
            let got = rt.resolve_with_link(id).await.map(|(row, _)| row);
            assert_eq!(got.unwrap_err(), format!("unknown session {id:?}"));
        }
        let (row, _) = rt.resolve_with_link("reply to").await.unwrap();
        assert_eq!(row["id"], "pi/other");
    }

    /// Only the harnesses' own prefixes make an id: a session named after a
    /// branch is still reached by its name, and a real id wins over a name.
    #[tokio::test]
    async fn a_name_shaped_like_a_path_is_still_a_name() {
        let rt = engine::transport_runtime_on(Config::default(), crate::clock::Clock::default());
        let mut ports = Vec::new();
        for (id, name) in [
            ("branch", "fix/login"),
            ("feature", "feature/x"),
            ("real", "real"),
            ("impostor", "pi/real"),
        ] {
            let (mut port, pushes) = session_port(&rt, id);
            let mut req = register(id);
            req["session"]["name"] = json!(name);
            port.handle(&req).await.unwrap();
            ports.push((port, pushes));
        }
        for (target, id) in [
            ("fix/login", "pi/branch"),
            ("feature/x", "pi/feature"),
            ("pi/real", "pi/real"),
        ] {
            let (row, _) = rt.resolve_with_link(target).await.unwrap();
            assert_eq!(row["id"], id, "{target}");
        }
        for harness in ["pi", "claude", "codex"] {
            let id = format!("{harness}/login");
            let got = rt.resolve_with_link(&id).await.map(|(row, _)| row);
            assert_eq!(got.unwrap_err(), format!("unknown session {id:?}"));
        }
    }

    /// The extension reads a list without its own row as a lost port, so the
    /// caller's row is always inside the byte budget, wherever its id sorts.
    #[tokio::test]
    async fn a_truncated_list_keeps_the_callers_own_row() {
        let rt = engine::transport_runtime_on(Config::default(), crate::clock::Clock::default());
        let cwd = "d".repeat(64 * 1024);
        let mut ports = Vec::new();
        for n in 0..56 {
            let name = if n == 0 {
                "zzz".to_string()
            } else {
                format!("a{n:02}")
            };
            let (mut port, pushes) = session_port(&rt, &name);
            let mut req = register(&name);
            req["session"]["cwd"] = json!(cwd);
            port.handle(&req).await.unwrap();
            ports.push((port, pushes));
        }
        let listed = ports[0].0.handle(&json!({"op":"list"})).await.unwrap();
        assert_eq!(listed["truncated"], true);
        let ids: Vec<&str> = listed["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| str_field(row, "id"))
            .collect();
        assert!(ids.contains(&"pi/zzz"), "{ids:?}");
        assert!(serde_json::to_vec(&listed).unwrap().len() <= 3 * 1024 * 1024 + 64);
    }
}
