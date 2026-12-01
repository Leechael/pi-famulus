use super::Push;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Mutex, Notify};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(super) enum LinkId {
    LegacyRelay,
    Mesh([u8; 32]),
    #[cfg(test)]
    Synthetic,
}

pub(super) struct Links(BTreeMap<LinkId, LinkState>);

impl Default for Links {
    fn default() -> Self {
        Self(BTreeMap::from([(
            LinkId::LegacyRelay,
            LinkState::default(),
        )]))
    }
}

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

    pub(super) fn contains(&self, id: LinkId) -> bool {
        self.0.contains_key(&id)
    }

    pub(super) fn remove(&mut self, id: LinkId) {
        if !matches!(id, LinkId::LegacyRelay) {
            self.0.remove(&id);
        }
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
            .filter(|(id, link)| {
                matches!(id, LinkId::Mesh(_)) && link.connection.writer.is_some()
            })
            .count()
    }

    pub(super) fn mesh_identity_rows(&self) -> Vec<(LinkId, String, String)> {
        self.0
            .iter()
            .filter(|(id, link)| matches!(id, LinkId::Mesh(_)) && !link.mesh_raw_name.is_empty())
            .map(|(id, link)| (*id, link.mesh_raw_name.clone(), link.mesh_fingerprint.clone()))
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

    pub(super) fn legacy(&self) -> &LinkState {
        &self.0[&LinkId::LegacyRelay] // Permanent compatibility slot.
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

    pub(super) fn sole_link(&self) -> Option<LinkId> {
        if self.0.len() == 1 {
            self.0.keys().next().copied()
        } else {
            None
        }
    }

    pub(super) fn link_for_machine(&self, machine: &str) -> Option<LinkId> {
        let mut matches = self.0.iter().filter_map(|(id, link)| {
            link.connection
                .directory
                .iter()
                .any(|row| row["machine_id"] == machine)
                .then_some(*id)
        });
        let link_id = matches.next()?;
        matches.next().is_none().then_some(link_id)
    }

    pub(super) fn routed_directory_rows(&self) -> Vec<(LinkId, Value)> {
        // A directory row reachable through multiple links would need a route
        // policy. Production registers only the legacy link, so that case
        // cannot arise across links (within-link row ordering is unchanged).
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
    pub(super) error: String,
    /// Epoch ms of the next scheduled attempt while waiting out a backoff.
    pub(super) retry_at_ms: Option<u64>,
    /// Wakes the backoff wait so the next attempt happens at once.
    pub(super) wake: Arc<Notify>,
    pub(super) control_outbox: VecDeque<Value>,
    pub(super) legacy_gate: Arc<Mutex<()>>,
    pub(super) legacy_active: Option<LegacyActive>,
    pub(super) connection: ConnectionState,
    pub(super) mesh_label: String,
    pub(super) mesh_raw_name: String,
    pub(super) mesh_fingerprint: String,
    pub(super) mesh_peer_spki: Vec<u8>,
    pub(super) mesh_configured: bool,
}

pub(super) struct LegacyActive {
    pub(super) private_id: String,
    pub(super) current_id: String,
    pub(super) origin: String,
    pub(super) target: String,
}

#[derive(Default)]
pub(super) struct ConnectionState {
    pub(super) writer: Option<mpsc::Sender<Push>>,
    pub(super) generation: u64,
    pub(super) message_ids: bool,
    pub(super) pending: HashMap<(u64, String), oneshot::Sender<Value>>,
    pub(super) written: HashSet<(u64, String)>,
    pub(super) peer_not_after: u64,
    pub(super) directory: Vec<Value>,
    /// The sessions sent in each snapshot, waiting for an in-order reply.
    pub(super) sent: VecDeque<Vec<Value>>,
    /// Sent sessions the relay does not list under this device.
    pub(super) conflicts: Vec<Value>,
}

impl ConnectionState {
    pub(super) fn clear(&mut self) {
        self.writer = None;
        self.message_ids = false;
        self.pending.clear();
        self.written.clear();
        self.directory.clear();
        self.sent.clear();
        self.conflicts.clear();
    }

    pub(super) fn take_pending(
        &mut self,
        generation: u64,
        id: &str,
    ) -> Option<oneshot::Sender<Value>> {
        let key = (generation, id.to_string());
        self.written.remove(&key);
        self.pending.remove(&key)
    }

    /// Complete waiters for `generation`. Unwritten → unavailable; written → unknown.
    pub(super) fn settle_generation(&mut self, generation: u64) {
        let pending = std::mem::take(&mut self.pending);
        let written = std::mem::take(&mut self.written);
        for ((gen, pid), tx) in pending {
            if gen != generation {
                self.pending.insert((gen, pid), tx);
                continue;
            }
            let code = if written.contains(&(gen, pid.clone())) {
                "unknown"
            } else {
                "unavailable"
            };
            let _ = tx.send(json!({
                "type": "error",
                "id": pid,
                "rpc_reply": true,
                "code": code,
                "message": "link closed"
            }));
        }
        self.written
            .extend(written.into_iter().filter(|(gen, _)| *gen != generation));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn settle_generation_unwritten_is_unavailable_written_is_unknown() {
        let mut connection = ConnectionState::default();
        let (tx_u, mut rx_u) = oneshot::channel();
        let (tx_w, mut rx_w) = oneshot::channel();
        let (tx_keep, mut rx_keep) = oneshot::channel();
        connection.pending.insert((1, "u".into()), tx_u);
        connection.pending.insert((1, "w".into()), tx_w);
        connection.pending.insert((2, "keep".into()), tx_keep);
        connection.written.insert((1, "w".into()));
        connection.settle_generation(1);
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
        links.insert_synthetic();
        links.get_mut(LinkId::LegacyRelay).connection.directory =
            vec![json!({"id":"pi/legacy","machine_id":"legacy-host"})];
        links.get_mut(LinkId::Synthetic).connection.directory =
            vec![json!({"id":"pi/synthetic","machine_id":"synthetic-host"})];

        assert_eq!(
            links
                .directory_rows()
                .iter()
                .map(|row| row["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["pi/legacy", "pi/synthetic"]
        );
        links.clear_connection(LinkId::Synthetic);
        let mut rows = vec![json!({"id":"pi/local","machine_id":"local-host"})];
        super::super::merge_remote(&mut rows, links.directory_rows(), "local-host");
        rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        assert_eq!(
            rows.iter()
                .map(|row| row["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["pi/legacy", "pi/local"]
        );
    }

    #[test]
    fn machine_routes_require_a_unique_matching_link() {
        let mut links = Links::default();
        links.insert_synthetic();
        links.get_mut(LinkId::LegacyRelay).connection.directory =
            vec![json!({"id":"pi/legacy","machine_id":"shared-host"})];
        links.get_mut(LinkId::Synthetic).connection.directory =
            vec![json!({"id":"pi/synthetic","machine_id":"shared-host"})];
        assert_eq!(links.link_for_machine("shared-host"), None);
        assert_eq!(links.sole_link(), None);

        links.get_mut(LinkId::Synthetic).connection.directory[0]["machine_id"] =
            json!("synthetic-host");
        assert_eq!(
            links.link_for_machine("shared-host"),
            Some(LinkId::LegacyRelay)
        );
        assert_eq!(
            links.link_for_machine("synthetic-host"),
            Some(LinkId::Synthetic)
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
        assert!(!links.contains(id));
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
        links.insert_synthetic();
        for id in [LinkId::LegacyRelay, LinkId::Synthetic] {
            links.get_mut(id).connection.generation = 7;
        }
        let (legacy_tx, mut legacy_rx) = oneshot::channel();
        let (synthetic_tx, mut synthetic_rx) = oneshot::channel();
        links
            .get_mut(LinkId::LegacyRelay)
            .connection
            .pending
            .insert((7, "same-wire-id".into()), legacy_tx);
        links
            .get_mut(LinkId::Synthetic)
            .connection
            .pending
            .insert((7, "same-wire-id".into()), synthetic_tx);

        links.clear_connection(LinkId::LegacyRelay);
        assert_eq!(
            legacy_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed),
            "disconnect left its waiter open"
        );
        assert!(links
            .get_mut(LinkId::LegacyRelay)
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
