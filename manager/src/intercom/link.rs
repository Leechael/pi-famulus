use super::Push;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Mutex, Notify};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum LinkId {
    LegacyRelay,
}

pub(super) struct Links(HashMap<LinkId, LinkState>);

impl Default for Links {
    fn default() -> Self {
        Self(HashMap::from([(LinkId::LegacyRelay, LinkState::default())]))
    }
}

impl Links {
    pub(super) fn get(&self, id: LinkId) -> &LinkState {
        &self.0[&id]
    }

    pub(super) fn get_mut(&mut self, id: LinkId) -> &mut LinkState {
        self.0.get_mut(&id).expect("link must be registered")
    }

    pub(super) fn legacy(&self) -> &LinkState {
        self.get(LinkId::LegacyRelay)
    }

    pub(super) fn directory_rows(&self) -> Vec<Value> {
        // A directory row reachable through multiple links would need a route
        // policy. Production registers only the legacy link, so that case
        // cannot arise across links (within-link row ordering is unchanged).
        self.0
            .values()
            .flat_map(|link| link.connection.directory.iter().cloned())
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
    pub(super) pending: HashMap<String, oneshot::Sender<Value>>,
    pub(super) directory: Vec<Value>,
    /// The sessions sent in each snapshot, waiting for an in-order reply.
    pub(super) sent: VecDeque<Vec<Value>>,
    /// Sent sessions the relay does not list under this device.
    pub(super) conflicts: Vec<Value>,
}

impl ConnectionState {
    pub(super) fn take_pending(
        &mut self,
        generation: u64,
        id: &str,
    ) -> Option<oneshot::Sender<Value>> {
        if self.generation != generation {
            return None;
        }
        self.pending.remove(id)
    }
}
