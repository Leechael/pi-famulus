use super::{
    manifest::{self, Invalid, Verified},
    wire::Listed,
};
use crate::intercom::mesh::identity;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::PathBuf,
};

const MAX_PINS: usize = 32768;

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct SequencePin {
    sequence: u64,
    expires: u64,
    document: [u8; 32],
    credential: [u8; 32],
    not_after: u64,
}

impl SequencePin {
    fn from_verified(doc: &Verified) -> Self {
        let e = &doc.evidence;
        Self {
            sequence: e.sequence,
            expires: e.signed_expires_at_ms,
            document: manifest::digest(&e.signed_bytes),
            credential: manifest::digest(&e.signer_credential.signed_bytes),
            not_after: e.signer_credential.not_after_ms,
        }
    }
}

#[derive(Clone)]
struct Entry {
    name: String,
    // Signed memberships remain visible for conflict detection; online is
    // only a filter. A false online assertion cannot invent a membership.
    signed: HashSet<String>,
    online: HashSet<String>,
    rows: Vec<manifest::Row>,
    spki: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    root: String,
    device: String,
    session: String,
    credential: [u8; 32],
    expires: u64,
    spki: Vec<u8>,
}

impl Target {
    pub(crate) fn device(&self) -> &str {
        &self.device
    }
    pub(crate) fn session(&self) -> &str {
        &self.session
    }
    pub(crate) fn spki(&self) -> &[u8] { &self.spki }

    pub(crate) fn belongs_to(&self, root: &[u8]) -> bool {
        self.root == identity::fingerprint(root)
    }
}

pub(crate) struct Directory {
    root: Vec<u8>,
    pin_path: PathBuf,
    sequences: BTreeMap<String, SequencePin>,
    visible: HashMap<String, Entry>,
    bare: HashMap<String, Target>,
    seen_time: u64,
    // Independently pinned local Member evidence, not a list supplied by the
    // relay. A single relay listing cannot establish initial name uniqueness.
    trusted_labels: Vec<Vec<u8>>,
}

impl Directory {
    /// One local writer per root/state directory; reconnects reuse this object
    /// and discard only the advisory online contribution.
    pub(crate) fn open(
        root: &[u8],
        state: &std::path::Path,
        trusted_labels: Vec<Vec<u8>>,
    ) -> Result<Self, Invalid> {
        let pin_path = state.join(format!(
            "relay-directory-{}.json",
            identity::fingerprint(root)
        ));
        let sequences: BTreeMap<String, SequencePin> = match fs::read(&pin_path) {
            Ok(data) => serde_json::from_slice(&data).map_err(|_| Invalid)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(_) => return Err(Invalid),
        };
        if sequences.len() > MAX_PINS || !sequences.keys().all(|id| manifest::fingerprint(id)) {
            return Err(Invalid);
        }
        Ok(Self {
            root: root.to_vec(),
            pin_path,
            sequences,
            visible: HashMap::new(),
            bare: HashMap::new(),
            seen_time: 0,
            trusted_labels,
        })
    }

    pub(crate) fn refresh(&mut self, list: Vec<Listed>, now: u64) -> Result<(), Invalid> {
        // Refuse the whole response and invalidate its routing contribution.
        // Do not let an invalid refresh preserve stale online authority.
        self.visible.clear();
        let now = self.observe(now);
        let mut sequences = self.sequences.clone();
        let mut visible = HashMap::new();
        let mut dependencies_changed = HashSet::new();
        // Expired sequence/route pins are retired using only trusted local time.
        sequences.retain(|device, pin| {
            if now < pin.expires {
                return true;
            }
            dependencies_changed.insert(device.clone());
            false
        });
        for entry in list {
            let doc = manifest::verify(
                &self.root,
                manifest::strict_base64(&entry.manifest)?,
                manifest::strict_base64(&entry.member)?,
                now,
            )?;
            let device = doc.evidence.owner_device_id.clone();
            let next = SequencePin::from_verified(&doc);
            if let Some(prior) = sequences.get(&device) {
                if next.credential != prior.credential {
                    if next.not_after <= prior.not_after {
                        return Err(Invalid);
                    }
                    dependencies_changed.insert(device.clone());
                } else if next.sequence < prior.sequence
                    || (next.sequence == prior.sequence && next.document != prior.document)
                {
                    return Err(Invalid);
                }
            }
            let signed: HashSet<_> = doc.rows().iter().map(|row| row.id.clone()).collect();
            let mut online = HashSet::new();
            for id in entry.online {
                if !signed.contains(&id) || !online.insert(id) {
                    return Err(Invalid);
                }
            }
            if visible
                .insert(
                    device.clone(),
                    Entry {
                        rows: doc.rows().to_vec(),
                        spki: doc.spki,
                        name: doc.machine,
                        signed,
                        online,
                    },
                )
                .is_some()
            {
                return Err(Invalid);
            }
            sequences.insert(device, next);
            if sequences.len() > MAX_PINS {
                return Err(Invalid);
            }
        }
        if sequences != self.sequences {
            let bytes = serde_json::to_vec(&sequences).map_err(|_| Invalid)?;
            identity::private_write(&self.pin_path, &bytes).map_err(|_| Invalid)?;
        }
        self.sequences = sequences;
        self.visible = visible;
        self.bare
            .retain(|_, handle| !dependencies_changed.contains(handle.device()));
        Ok(())
    }

    /// For a fingerprint use `session@<64 lowercase hex digits>`.
    pub(crate) fn resolve(&mut self, query: &str, now: u64) -> Result<Target, Invalid> {
        let now = self.observe(now);
        let live = |device: &str, session: &str| {
            self.sequences
                .get(device)
                .is_some_and(|pin| now < pin.expires)
                && self
                    .visible
                    .get(device)
                    .is_some_and(|entry| entry.online.contains(session))
        };
        let Some((session, selector)) = query.rsplit_once('@') else {
            return self
                .bare
                .get(query)
                .filter(|h| live(h.device(), query))
                .cloned()
                .ok_or(Invalid);
        };
        if !manifest::session_id(session) {
            return Err(Invalid);
        }
        let device =
            if manifest::fingerprint(selector) {
                selector.to_owned()
            } else {
                let mut labels = HashSet::new();
                for member in self.trusted_labels.iter().filter_map(|credential| {
                    manifest::member(&self.root, credential.clone(), now).ok()
                }) {
                    if member.machine == selector {
                        labels.insert(identity::fingerprint(&member.spki));
                    }
                }
                if labels.len() != 1 {
                    return Err(Invalid);
                }
                let expected = labels.into_iter().next().ok_or(Invalid)?;
                if self
                    .visible
                    .get(&expected)
                    .is_none_or(|e| e.name != selector)
                    || self.visible.iter().any(|(id, e)| {
                        id != &expected
                            && e.name == selector
                            && e.signed.contains(session)
                            && self.sequences.get(id).is_some_and(|pin| now < pin.expires)
                    })
                {
                    return Err(Invalid);
                }
                expected
            };
        if !live(&device, session) {
            return Err(Invalid);
        }
        let pin = self.sequences.get(&device).ok_or(Invalid)?;
        Ok(Target {
            root: identity::fingerprint(&self.root),
            device: device.clone(),
            session: session.into(),
            credential: pin.credential,
            expires: pin.expires,
            spki: self.visible.get(&device).ok_or(Invalid)?.spki.clone(),
        })
    }

    pub(crate) fn pin_bare(&mut self, verified_handle: Target, now: u64) -> Result<(), Invalid> {
        let now = self.observe(now);
        if !verified_handle.belongs_to(&self.root)
            || now >= verified_handle.expires
            || self
                .sequences
                .get(verified_handle.device())
                .is_none_or(|pin| pin.credential != verified_handle.credential)
            || self
                .visible
                .get(verified_handle.device())
                .is_none_or(|entry| !entry.online.contains(verified_handle.session()))
            || self
                .bare
                .get(verified_handle.session())
                .is_some_and(|old| old.device() != verified_handle.device())
        {
            return Err(Invalid);
        }
        self.bare
            .insert(verified_handle.session.clone(), verified_handle);
        Ok(())
    }

    pub(crate) fn rows(&mut self, now: u64) -> Vec<(String, String, manifest::Row)> {
        let now = self.observe(now);
        self.visible.iter().filter(|(device, _)| self.sequences.get(*device).is_some_and(|pin| now < pin.expires))
            .flat_map(|(device, e)| e.rows.iter().filter(|row| e.online.contains(&row.id))
                .map(|row| (device.clone(), e.name.clone(), row.clone())))
            .collect()
    }

    pub(crate) fn still_pinned(&mut self, target: &Target, now: u64) -> bool {
        let now = self.observe(now);
        target.belongs_to(&self.root) && now < target.expires && self.sequences.get(&target.device)
            .is_some_and(|pin| now < pin.expires && pin.credential == target.credential)
            && self.visible.get(&target.device).is_some_and(|entry| entry.signed.contains(&target.session))
    }

    fn observe(&mut self, now: u64) -> u64 {
        self.seen_time = self.seen_time.max(now);
        let now = self.seen_time;
        self.bare.retain(|_, handle| {
            now < handle.expires
                && self
                    .sequences
                    .get(handle.device())
                    .is_some_and(|pin| now < pin.expires)
        });
        now
    }
}
