use super::{str_field, Push};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(super) enum LinkId {
    Mesh([u8; 32]),
    #[cfg(test)]
    Synthetic,
}

impl std::fmt::Display for LinkId {
    /// The fingerprint of the device the link leads to.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Mesh(device) => f.write_str(&super::mesh::identity::hex_encode(device)),
            #[cfg(test)]
            Self::Synthetic => f.write_str("synthetic"),
        }
    }
}

/// How many receipts wait for one device at most. A connection takes as
/// many in at once from its peer: see the receipt lane in `mesh::transport`.
pub(super) const RECEIPTS_HELD: usize = 256;

/// What became of the messages a device sent, kept until a connection of
/// its link has written it and the peer has answered a ping sent after it.
/// One receipt is kept per message and reporting session:
/// its latest status, or the first one that is final. They wait apart from
/// the links: a device that is owed a receipt and has no link is not a
/// machine anyone can name or send to.
#[derive(Debug, Default)]
pub(super) struct Receipts(HashMap<LinkId, VecDeque<Receipt>>);

#[derive(Debug)]
struct Receipt {
    frame: Value,
    /// The mesh the device was in when its message came, by the fingerprint
    /// of its root. The receipt is written to no connection under another.
    root: String,
    made_ms: u64,
    /// The connection the receipt was handed to, by its generation, and
    /// once that connection has written it, the ping its peer answers only
    /// after reading the receipt off the socket. Until that answer comes
    /// the receipt is kept, and a later connection of the device is handed
    /// it again.
    sent: Option<(u64, Option<u64>)>,
}

impl Receipt {
    fn status(&self) -> &str {
        str_field(&self.frame, "status")
    }

    fn rank(&self) -> u8 {
        super::deliveries::rank(self.status())
    }

    /// Whether no other status follows this one.
    fn is_final(&self) -> bool {
        self.rank() == 4
    }

    /// Whether a connection wrote the receipt. It is then kept only to be
    /// written again, and is not lost when it goes.
    fn written(&self) -> bool {
        matches!(self.sent, Some((_, Some(_))))
    }

    /// Whether the connection `generation`, in the mesh `root`, is to
    /// write the receipt.
    fn due(&self, root: &str, generation: u64) -> bool {
        self.root == root && self.sent.is_none_or(|(on, _)| on != generation)
    }

    /// Whether `other` is about the same message and from the same session.
    /// The sender takes a receipt only from the target of its message, so
    /// one from another session must not take the target's place.
    fn of_same(&self, other: &Self) -> bool {
        let same = |field| str_field(&self.frame, field) == str_field(&other.frame, field);
        same("message_id") && same("from")
    }
}

impl Receipts {
    /// Holds a receipt for the device `id`, whose link uses the connection
    /// `in_use`, if it has one. Returns the one that a full store gave up,
    /// when that one is lost: one it held, or the new one.
    pub(super) fn hold(
        &mut self,
        id: LinkId,
        frame: Value,
        root: String,
        now: u64,
        in_use: Option<u64>,
    ) -> Option<Value> {
        let held = self.0.entry(id).or_default();
        let made = Receipt {
            frame,
            root,
            made_ms: now,
            sent: None,
        };
        if let Some(index) = held.iter().position(|kept| kept.of_same(&made)) {
            let kept = &held[index];
            // The sender takes no status that is behind the one it has, and
            // keeps the first final status it is shown.
            let another_final = kept.is_final() && kept.status() != made.status();
            if made.rank() >= kept.rank() && !another_final {
                // Replay in the order statuses were made, even if a ping
                // already confirmed some of the earlier deliveries.
                held.remove(index);
                held.push_back(made);
            }
            return None;
        }
        // One that the connection in use was handed goes first: it is on
        // its way, and only its repeat is given up. Then one that is not
        // final, which is followed by another for its message: the new one,
        // when all that are held are final.
        let on_its_way = |r: &Receipt| in_use.is_some() && r.sent.map(|(on, _)| on) == in_use;
        let mut lost = None;
        if held.len() >= RECEIPTS_HELD {
            let handed = held.iter().position(&on_its_way);
            let gives_way = handed.or_else(|| held.iter().position(|r| !r.is_final()));
            if gives_way.is_none() && !made.is_final() {
                return Some(made.frame);
            }
            lost = held.remove(gives_way.unwrap_or(0));
        }
        held.push_back(made);
        lost.filter(|receipt| !on_its_way(receipt))
            .map(|receipt| receipt.frame)
    }

    /// Whether a receipt waits for the device that its connection
    /// `generation`, in the mesh `root`, is to write.
    pub(super) fn waits(&self, id: LinkId, root: &str, generation: u64) -> bool {
        self.0
            .get(&id)
            .is_some_and(|held| held.iter().any(|r| r.due(root, generation)))
    }

    /// Hands the next of them to that connection. `ping` is the one that
    /// follows the receipt on the socket, when the connection writes it now.
    pub(super) fn take(
        &mut self,
        id: LinkId,
        root: &str,
        generation: u64,
        ping: Option<u64>,
    ) -> Option<Value> {
        let next = self
            .0
            .get_mut(&id)?
            .iter_mut()
            .find(|r| r.due(root, generation))?;
        next.sent = Some((generation, ping));
        Some(next.frame.clone())
    }

    /// The connection `generation` wrote a receipt from its inbox. Its
    /// peer has read the receipt off the socket once it answers `ping`.
    pub(super) fn wrote(&mut self, id: LinkId, generation: u64, frame: &Value, ping: u64) {
        let held = self.0.get_mut(&id).into_iter().flatten();
        for receipt in held.filter(|r| r.sent == Some((generation, None)) && r.frame == *frame) {
            receipt.sent = Some((generation, Some(ping)));
        }
    }

    /// The peer of the connection `generation` answered `ping`: it has
    /// read the receipts written before that ping, and they are done with.
    pub(super) fn confirmed(&mut self, id: LinkId, generation: u64, ping: u64) {
        let Some(held) = self.0.get_mut(&id) else {
            return;
        };
        held.retain(
            |r| !matches!(r.sent, Some((on, Some(before))) if on == generation && before <= ping),
        );
        if held.is_empty() {
            self.0.remove(&id);
        }
    }

    /// Drops the receipts made 10 minutes ago or longer, and returns those
    /// that no connection wrote. The sender of a message forgets it 10
    /// minutes after its last status.
    pub(super) fn expire(&mut self, now: u64) -> Vec<(LinkId, Value)> {
        let mut expired = Vec::new();
        self.0.retain(|id, held| {
            held.retain(|r| {
                let kept = now.saturating_sub(r.made_ms) < super::deliveries::TTL_MS;
                if !kept && !r.written() {
                    expired.push((*id, r.frame.clone()));
                }
                kept
            });
            !held.is_empty()
        });
        expired
    }

    /// Drops the receipts of every mesh but `root`, all of them without
    /// one, and returns how many of them no connection wrote.
    pub(super) fn keep_mesh(&mut self, root: Option<&str>) -> usize {
        let mut lost = 0;
        self.0.retain(|_, held| {
            held.retain(|r| {
                let kept = Some(r.root.as_str()) == root;
                lost += usize::from(!kept && !r.written());
                kept
            });
            !held.is_empty()
        });
        lost
    }
}

/// One line for a receipt that is lost, naming its message and the device
/// it was owed to. Call it without the state lock.
pub(super) fn log_lost_receipt(id: LinkId, receipt: &Value, why: &str) {
    eprintln!(
        "intercom: dropped receipt {:?} for message {:?} of device {id}: {why}",
        str_field(receipt, "status"),
        str_field(receipt, "message_id"),
    );
}

#[derive(Default)]
pub(super) struct Links(BTreeMap<LinkId, LinkState>);

impl Links {
    pub(super) fn try_get(&self, id: LinkId) -> Option<&LinkState> {
        self.0.get(&id)
    }

    pub(super) fn try_get_mut(&mut self, id: LinkId) -> Option<&mut LinkState> {
        self.0.get_mut(&id)
    }

    #[cfg(test)]
    pub(super) fn get(&self, id: LinkId) -> &LinkState {
        self.try_get(id).expect("link must be registered")
    }

    #[cfg(test)]
    pub(super) fn get_mut(&mut self, id: LinkId) -> &mut LinkState {
        self.try_get_mut(id).expect("link must be registered")
    }

    pub(super) fn insert(&mut self, id: LinkId) -> &mut LinkState {
        self.0.entry(id).or_default()
    }

    pub(super) fn remove(&mut self, id: LinkId) {
        self.0.remove(&id);
    }

    pub(super) fn try_send_all_mesh(&self, value: Value) {
        for (id, link) in &self.0 {
            if matches!(id, LinkId::Mesh(_)) {
                if let Some(writer) = &link.connection.writer {
                    let _ = writer.try_send(Push {
                        value: value.clone(),
                        written: None,
                        fence: None,
                    });
                }
            }
        }
    }

    pub(super) fn mesh_count(&self) -> usize {
        self.0
            .iter()
            .filter(|(id, link)| matches!(id, LinkId::Mesh(_)) && link.connection.writer.is_some())
            .count()
    }

    /// Move the configured address off any older authenticated identity.
    /// Return links that lost their last configured address.
    pub(super) fn claim_mesh_address(&mut self, id: LinkId, address: String) -> Vec<LinkId> {
        let mut displaced = Vec::new();
        for (&other, link) in &mut self.0 {
            if other != id
                && link.mesh_configured.remove(&address)
                && link.mesh_configured.is_empty()
            {
                displaced.push(other);
            }
        }
        self.insert(id).mesh_configured.insert(address);
        displaced
    }

    pub(super) fn mesh_identity_rows(&self) -> Vec<(LinkId, String, String)> {
        self.0
            .iter()
            .filter(|(id, link)| matches!(id, LinkId::Mesh(_)) && !link.mesh_raw_name.is_empty())
            .map(|(id, link)| {
                (
                    *id,
                    link.mesh_raw_name.clone(),
                    link.mesh_fingerprint.clone(),
                )
            })
            .collect()
    }

    pub(super) fn mesh_for_label(&self, label: &str) -> Result<Option<LinkId>, Vec<String>> {
        let hits: Vec<(LinkId, String)> = self
            .0
            .iter()
            .filter(|(id, link)| {
                matches!(id, LinkId::Mesh(_))
                    && !link.mesh_label.is_empty()
                    && (link.mesh_label == label
                        || (!label.contains('#') && link.mesh_raw_name == label))
            })
            .map(|(id, link)| (*id, link.mesh_label.clone()))
            .collect();
        if hits.len() > 1 {
            return Err(hits.into_iter().map(|(_, label)| label).collect());
        }
        Ok(hits.into_iter().next().map(|(id, _)| id))
    }

    #[cfg(test)]
    pub(super) fn insert_synthetic(&mut self) {
        self.0.insert(LinkId::Synthetic, LinkState::default());
    }

    pub(super) fn clear_connection(&mut self, id: LinkId) {
        if let Some(link) = self.try_get_mut(id) {
            link.connection.clear();
        }
    }

    pub(super) fn routed_directory_rows(&self) -> Vec<(LinkId, Value)> {
        // Keep link provenance on every row so route selection never guesses.
        self.0
            .iter()
            .flat_map(|(id, link)| {
                link.connection
                    .directory
                    .iter()
                    .cloned()
                    .map(|row| (*id, row))
            })
            .collect()
    }

    pub(super) fn directory_rows(&self) -> Vec<Value> {
        self.routed_directory_rows()
            .into_iter()
            .map(|(_, row)| row)
            .collect()
    }
}

/// State that survives a normal disconnect and belongs to one logical link.
#[derive(Default)]
pub(super) struct LinkState {
    pub(super) control_outbox: VecDeque<Value>,
    pub(super) connection: ConnectionState,
    pub(super) mesh_label: String,
    pub(super) mesh_raw_name: String,
    pub(super) mesh_fingerprint: String,
    pub(super) mesh_peer_spki: Vec<u8>,
    pub(super) mesh_configured: HashSet<String>,
}

#[derive(Default)]
pub(super) struct ConnectionState {
    pub(super) writer: Option<mpsc::Sender<Push>>,
    /// Of the socket `writer` leads to.
    pub(super) traffic: std::sync::Arc<super::mesh::transport::Traffic>,
    pub(super) generation: u64,
    pub(super) pending: HashMap<(u64, String), oneshot::Sender<Value>>,
    pub(super) written: HashSet<(u64, String)>,
    pub(super) prewrite_loss: HashMap<(u64, String), oneshot::Sender<()>>,
    pub(super) peer_not_after: u64,
    pub(super) mesh_root: String,
    pub(super) endpoint_snapshot: Option<(u64, [u8; 32])>,
    pub(super) directory: Vec<Value>,
    /// The sessions sent in each snapshot, waiting for an in-order reply.
    pub(super) sent: VecDeque<Vec<Value>>,
    /// A connection of this device that a newer one replaced. Nothing more is
    /// written to it, and it is read until it closes.
    pub(super) draining: Option<u64>,
    /// The connection in use has published its sessions. Until then the
    /// snapshot of the replaced connection stands.
    pub(super) published: bool,
}

impl ConnectionState {
    pub(super) fn clear(&mut self) {
        self.writer = None;
        self.pending.clear();
        self.written.clear();
        self.prewrite_loss.clear();
        self.directory.clear();
        self.mesh_root.clear();
        self.endpoint_snapshot = None;
        self.sent.clear();
        self.draining = None;
        self.published = false;
    }

    /// Whether frames read from `generation` are handled: it is the
    /// connection in use, or the replaced one that is still being read.
    pub(super) fn serves(&self, generation: u64) -> bool {
        (self.generation == generation && self.writer.is_some())
            || self.draining == Some(generation)
    }

    /// Read `generation` until it closes. One replaced connection is read at
    /// a time: an earlier one ends here and its open requests are settled.
    pub(super) fn drain(&mut self, generation: u64) {
        if let Some(earlier) = self.draining.take() {
            self.settle_generation(earlier);
        }
        self.draining = Some(generation);
    }

    /// Replace the connection in use with a newer one of the same device.
    /// Requests it had not written fail now. Those it had written wait for
    /// their replies on it, and the peer's sessions stay listed.
    pub(super) fn supersede(&mut self) {
        let generation = self.generation;
        self.drain(generation);
        self.settle(generation, false);
        self.endpoint_snapshot = None;
        self.sent.clear();
        self.published = false;
    }

    pub(super) fn take_pending(
        &mut self,
        generation: u64,
        id: &str,
    ) -> Option<oneshot::Sender<Value>> {
        let key = (generation, id.to_string());
        self.written.remove(&key);
        self.prewrite_loss.remove(&key);
        self.pending.remove(&key)
    }

    /// Complete waiters for `generation`. Unwritten → unavailable; written → unknown.
    pub(super) fn settle_generation(&mut self, generation: u64) {
        if self.draining == Some(generation) {
            self.draining = None;
        }
        self.settle(generation, true);
    }

    /// Complete the unwritten waiters of `generation`, and with `written_too`
    /// the written ones as well.
    fn settle(&mut self, generation: u64, written_too: bool) {
        if self.generation == generation {
            self.writer = None;
        }
        let pending = std::mem::take(&mut self.pending);
        let written = std::mem::take(&mut self.written);
        for ((gen, pid), tx) in pending {
            if gen != generation || (!written_too && written.contains(&(gen, pid.clone()))) {
                self.pending.insert((gen, pid), tx);
                continue;
            }
            let code = if written.contains(&(gen, pid.clone())) {
                "unknown"
            } else {
                "unavailable"
            };
            if let Some(proof) = self.prewrite_loss.remove(&(gen, pid.clone())) {
                if code == "unavailable" {
                    let _ = proof.send(());
                }
            }
            let _ = tx.send(json!({
                "type": "error",
                "id": pid,
                "rpc_reply": true,
                "code": code,
                "message": "link closed"
            }));
        }
        self.written.extend(
            written
                .into_iter()
                .filter(|(gen, _)| *gen != generation || !written_too),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn settle_generation_unwritten_is_unavailable_written_is_unknown() {
        let mut connection = ConnectionState::default();
        let (writer, _inlet) = mpsc::channel(1);
        connection.writer = Some(writer);
        connection.generation = 1;
        let (tx_u, mut rx_u) = oneshot::channel();
        let (tx_w, mut rx_w) = oneshot::channel();
        let (tx_keep, mut rx_keep) = oneshot::channel();
        connection.pending.insert((1, "u".into()), tx_u);
        connection.pending.insert((1, "w".into()), tx_w);
        connection.pending.insert((2, "keep".into()), tx_keep);
        connection.written.insert((1, "w".into()));
        connection.settle_generation(1);
        assert!(
            connection.writer.is_none(),
            "retired generation kept its closed writer"
        );
        let u = rx_u.try_recv().unwrap();
        let w = rx_w.try_recv().unwrap();
        assert_eq!(u["code"], "unavailable");
        assert_eq!(w["code"], "unknown");
        assert!(rx_keep.try_recv().is_err());
        assert!(connection.pending.contains_key(&(2, "keep".into())));
    }

    #[test]
    fn take_pending_forgets_the_written_bit() {
        let mut connection = ConnectionState::default();
        let (tx, _rx) = oneshot::channel();
        connection.pending.insert((1, "a".into()), tx);
        connection.written.insert((1, "a".into()));
        connection.written.insert((1, "b".into()));
        connection.take_pending(1, "a");
        assert!(!connection.written.contains(&(1, "a".into())));
        assert!(connection.written.contains(&(1, "b".into())));
        assert!(connection.pending.is_empty());
    }

    #[test]
    fn disconnect_removes_only_its_directory_and_order_is_stable() {
        let mut links = Links::default();
        let mesh = LinkId::Mesh([1u8; 32]);
        links.insert(mesh);
        links.insert_synthetic();
        links.get_mut(mesh).connection.directory =
            vec![json!({"id":"pi/mesh","machine_id":"mesh-host"})];
        links.get_mut(LinkId::Synthetic).connection.directory =
            vec![json!({"id":"pi/synthetic","machine_id":"synthetic-host"})];

        assert_eq!(
            links
                .directory_rows()
                .iter()
                .map(|row| row["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["pi/mesh", "pi/synthetic"]
        );
        links.clear_connection(LinkId::Synthetic);
        let mut rows = vec![json!({"id":"pi/local","machine_id":"local-host"})];
        super::super::merge_remote(&mut rows, links.directory_rows(), "local-host");
        rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        assert_eq!(
            rows.iter()
                .map(|row| row["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["pi/local", "pi/mesh"]
        );
    }

    #[test]
    fn replacing_a_mesh_link_clears_the_superseded_connection_state() {
        let mut links = Links::default();
        let id = LinkId::Mesh([7; 32]);
        links.insert(id);
        let (tx, mut rx) = oneshot::channel();
        links
            .get_mut(id)
            .connection
            .pending
            .insert((1, "waiter".into()), tx);
        links.get_mut(id).connection.generation = 1;
        links.clear_connection(id);
        assert_eq!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed),
            "superseded generation left its waiter open"
        );
        assert!(links.get_mut(id).connection.pending.is_empty());
        assert!(links.get_mut(id).connection.writer.is_none());
        links.remove(id);
        assert!(links.try_get(id).is_none());
    }

    #[test]
    fn superseding_a_connection_keeps_its_written_requests_and_its_directory() {
        let mut connection = ConnectionState {
            generation: 1,
            ..ConnectionState::default()
        };
        connection.writer = Some(mpsc::channel(1).0);
        connection.directory = vec![json!({"id":"pi/peer"})];
        let (written_tx, mut written) = oneshot::channel();
        let (unwritten_tx, mut unwritten) = oneshot::channel();
        connection.pending.insert((1, "written".into()), written_tx);
        connection
            .pending
            .insert((1, "unwritten".into()), unwritten_tx);
        connection.written.insert((1, "written".into()));

        connection.supersede();
        connection.generation = 2;

        assert!(
            connection.writer.is_none(),
            "the replaced connection still takes writes"
        );
        assert_eq!(
            connection.directory.len(),
            1,
            "the peer's sessions were dropped"
        );
        assert_eq!(unwritten.try_recv().unwrap()["code"], "unavailable");
        assert!(
            written.try_recv().is_err(),
            "a written request was settled before its reply"
        );
        assert!(
            connection.serves(1),
            "the replaced connection is no longer read"
        );
        connection
            .take_pending(1, "written")
            .unwrap()
            .send(json!({"status":"accepted"}))
            .unwrap();
        assert_eq!(written.try_recv().unwrap()["status"], "accepted");

        // Only one replaced connection is read: the next replacement ends it.
        let (late_tx, mut late) = oneshot::channel();
        connection.pending.insert((1, "late".into()), late_tx);
        connection.written.insert((1, "late".into()));
        connection.supersede();
        assert_eq!(late.try_recv().unwrap()["code"], "unknown");
        assert!(!connection.serves(1) && connection.serves(2));

        connection.settle_generation(2);
        assert!(!connection.serves(2), "a closed connection is still read");
    }

    #[test]
    fn generation_change_does_not_strand_an_old_waiter_or_match_a_new_one() {
        let mut connection = ConnectionState {
            generation: 7,
            ..ConnectionState::default()
        };
        let (old_tx, mut old_rx) = oneshot::channel();
        let (new_tx, mut new_rx) = oneshot::channel();
        connection
            .pending
            .insert((7, "same-wire-id".into()), old_tx);
        connection
            .pending
            .insert((8, "same-wire-id".into()), new_tx);
        connection.generation = 8;

        connection
            .take_pending(7, "same-wire-id")
            .unwrap()
            .send(json!({"generation":7}))
            .unwrap();
        assert_eq!(
            old_rx
                .try_recv()
                .expect("generation-scoped old waiter did not receive its reply")["generation"],
            7
        );
        assert!(new_rx.try_recv().is_err());
        assert!(connection.take_pending(7, "same-wire-id").is_none());
        assert!(connection.take_pending(8, "same-wire-id").is_some());
    }

    #[test]
    fn disconnect_cancels_only_its_waiters_and_late_reply_stays_scoped() {
        let mut links = Links::default();
        let mesh = LinkId::Mesh([1u8; 32]);
        links.insert(mesh);
        links.insert_synthetic();
        for id in [mesh, LinkId::Synthetic] {
            links.get_mut(id).connection.generation = 7;
        }
        let (mesh_tx, mut mesh_rx) = oneshot::channel();
        let (synthetic_tx, mut synthetic_rx) = oneshot::channel();
        links
            .get_mut(mesh)
            .connection
            .pending
            .insert((7, "same-wire-id".into()), mesh_tx);
        links
            .get_mut(LinkId::Synthetic)
            .connection
            .pending
            .insert((7, "same-wire-id".into()), synthetic_tx);

        links.clear_connection(mesh);
        assert_eq!(
            mesh_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed),
            "disconnect left its waiter open"
        );
        assert!(links
            .get_mut(mesh)
            .connection
            .take_pending(7, "same-wire-id")
            .is_none());
        assert!(
            links
                .get_mut(LinkId::Synthetic)
                .connection
                .take_pending(8, "same-wire-id")
                .is_none(),
            "a late reply from another generation consumed the synthetic waiter"
        );
        let reply = links
            .get_mut(LinkId::Synthetic)
            .connection
            .take_pending(7, "same-wire-id")
            .unwrap();
        reply
            .send(json!({"id":"same-wire-id","link":"synthetic"}))
            .unwrap();
        assert_eq!(
            synthetic_rx
                .try_recv()
                .expect("synthetic waiter did not receive its scoped reply")["link"],
            "synthetic"
        );
    }
}
