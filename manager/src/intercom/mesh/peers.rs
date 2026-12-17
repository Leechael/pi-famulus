use super::identity::{is_fingerprint, sibling_lock_path};
use crate::intercom::config::MeshPeer;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const PEERS_FILE: &str = "mesh-peers.json";
const MAX_ADDRS_PER_PEER: usize = 16;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PeerAddressRecord {
    pub addr: String,
    pub source: String,
    pub last_seen_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RecordedPeer {
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub addresses: Vec<PeerAddressRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_connected_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ip: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PeerBook {
    pub version: u8,
    #[serde(default)]
    pub peers: Vec<RecordedPeer>,
}

impl Default for PeerBook {
    fn default() -> Self {
        Self {
            version: 1,
            peers: Vec::new(),
        }
    }
}

fn mesh_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("mesh")
}

fn peers_path(state_dir: &Path) -> PathBuf {
    mesh_dir(state_dir).join(PEERS_FILE)
}

pub fn load_peers(state_dir: &Path) -> PeerBook {
    let path = peers_path(state_dir);
    let Ok(bytes) = std::fs::read(path) else {
        return PeerBook::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn write_book(state_dir: &Path, book: &PeerBook) -> Result<(), String> {
    let dir = mesh_dir(state_dir);
    crate::intercom::config::private_dir(&dir)?;
    let bytes = serde_json::to_vec_pretty(book).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!(".peers-{}.tmp", uuid::Uuid::new_v4()));
    crate::intercom::config::private_write(&tmp, &bytes)?;
    let dest = peers_path(state_dir);
    if let Err(err) = std::fs::rename(&tmp, &dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("write {}: {err}", dest.display()));
    }
    Ok(())
}

fn with_locked_book(
    state_dir: &Path,
    mutate: impl FnOnce(&mut PeerBook) -> bool,
) -> Result<(), String> {
    let dir = mesh_dir(state_dir);
    crate::intercom::config::private_dir(&dir)?;
    let lock_path = sibling_lock_path(&dir, "peers").map_err(|e| e.to_string())?;
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| e.to_string())?;
    let mut lock = fd_lock::RwLock::new(lock_file);
    let _guard = lock.write().map_err(|e| e.to_string())?;
    let mut book = load_peers(state_dir);
    if mutate(&mut book) {
        write_book(state_dir, &book)?;
    }
    Ok(())
}

fn insert_addr(addrs: &mut Vec<PeerAddressRecord>, addr: &str, source: &str, now_ms: u64) {
    if addr.is_empty() {
        return;
    }
    if let Some(existing) = addrs.iter_mut().find(|entry| entry.addr == addr) {
        existing.last_seen_ms = existing.last_seen_ms.max(now_ms);
        if source == "config" || source == "handshake" || existing.source == "gossip" {
            existing.source = source.to_string();
        }
    } else {
        addrs.push(PeerAddressRecord {
            addr: addr.to_string(),
            source: source.to_string(),
            last_seen_ms: now_ms,
        });
    }
    addrs.sort_by(|a, b| b.last_seen_ms.cmp(&a.last_seen_ms).then_with(|| a.addr.cmp(&b.addr)));
    addrs.truncate(MAX_ADDRS_PER_PEER);
}

fn find_peer_mut<'a>(
    book: &'a mut PeerBook,
    fp: &str,
    addr: &str,
) -> Option<&'a mut RecordedPeer> {
    if !fp.is_empty() {
        if let Some(idx) = book
            .peers
            .iter()
            .position(|p| p.fingerprint.eq_ignore_ascii_case(fp))
        {
            return Some(&mut book.peers[idx]);
        }
    }
    if !addr.is_empty() {
        if let Some(idx) = book
            .peers
            .iter()
            .position(|p| p.addresses.iter().any(|a| a.addr == addr))
        {
            return Some(&mut book.peers[idx]);
        }
    }
    None
}

pub fn upsert_runtime_peer_addr(
    state_dir: &Path,
    fp: &str,
    name: &str,
    addr: &str,
    source: &str,
    now_ms: u64,
) -> Result<(), String> {
    if !super::identity::has_mesh_identity(state_dir) {
        return Ok(());
    }
    upsert_peer_addr(state_dir, fp, name, addr, source, now_ms)
}

pub fn upsert_peer_addr(
    state_dir: &Path,
    fp: &str,
    name: &str,
    addr: &str,
    source: &str,
    now_ms: u64,
) -> Result<(), String> {
    let fp_norm = if is_fingerprint(fp) {
        fp.to_ascii_lowercase()
    } else {
        String::new()
    };
    with_locked_book(state_dir, |book| {
        if let Some(peer) = find_peer_mut(book, &fp_norm, addr) {
            if !fp_norm.is_empty() && peer.fingerprint.is_empty() {
                peer.fingerprint = fp_norm.clone();
            }
            if !name.is_empty() {
                peer.name = name.to_string();
            }
            insert_addr(&mut peer.addresses, addr, source, now_ms);
        } else {
            let mut addresses = Vec::new();
            insert_addr(&mut addresses, addr, source, now_ms);
            book.peers.push(RecordedPeer {
                fingerprint: fp_norm,
                name: name.to_string(),
                addresses,
                last_connected_ms: None,
                last_ip: None,
            });
        }
        true
    })
}

pub fn record_connected(
    state_dir: &Path,
    fp: &str,
    name: &str,
    remote_ip: Option<&str>,
    addrs: &[String],
    source: &str,
    now_ms: u64,
) -> Result<(), String> {
    if !super::identity::has_mesh_identity(state_dir) {
        return Ok(());
    }
    let fp_norm = fp.to_ascii_lowercase();
    with_locked_book(state_dir, |book| {
        let idx = if let Some(idx) = book
            .peers
            .iter()
            .position(|p| p.fingerprint.eq_ignore_ascii_case(&fp_norm))
        {
            idx
        } else if let Some(idx) = book
            .peers
            .iter()
            .position(|p| p.addresses.iter().any(|a| addrs.contains(&a.addr)))
        {
            idx
        } else {
            book.peers.push(RecordedPeer {
                fingerprint: fp_norm.clone(),
                name: name.to_string(),
                addresses: Vec::new(),
                last_connected_ms: None,
                last_ip: None,
            });
            book.peers.len() - 1
        };
        let peer = &mut book.peers[idx];
        if !fp_norm.is_empty() {
            peer.fingerprint = fp_norm;
        }
        if !name.is_empty() {
            peer.name = name.to_string();
        }
        peer.last_connected_ms = Some(now_ms);
        if let Some(ip) = remote_ip {
            peer.last_ip = Some(ip.to_string());
        }
        for addr in addrs {
            insert_addr(&mut peer.addresses, addr, source, now_ms);
        }
        true
    })
}

pub fn remove_peer(state_dir: &Path, target: &str) -> Result<bool, String> {
    let mut removed = false;
    with_locked_book(state_dir, |book| {
        let before = book.peers.len();
        book.peers.retain(|peer| {
            !peer.fingerprint.eq_ignore_ascii_case(target)
                && !peer.name.eq_ignore_ascii_case(target)
                && !peer.addresses.iter().any(|a| a.addr == target)
        });
        for peer in &mut book.peers {
            let len_before = peer.addresses.len();
            peer.addresses.retain(|a| a.addr != target);
            if peer.addresses.len() != len_before {
                removed = true;
            }
        }
        if book.peers.len() != before {
            removed = true;
        }
        removed
    })?;
    Ok(removed)
}

#[derive(Clone, Debug)]
pub struct DialTarget {
    pub peer: MeshPeer,
    pub configured: bool,
    pub source: String,
    pub name: String,
    pub last_seen_ms: Option<u64>,
}

pub fn merged_dial_targets(
    static_peers: &[MeshPeer],
    book: &PeerBook,
    own_fp: &str,
) -> Vec<DialTarget> {
    let mut out = Vec::new();
    let mut seen_addrs = HashSet::new();

    for peer in static_peers {
        if !own_fp.is_empty() && peer.key.eq_ignore_ascii_case(own_fp) {
            continue;
        }
        if seen_addrs.insert(peer.address.clone()) {
            let recorded = book.peers.iter().find(|r| {
                (!peer.key.is_empty() && r.fingerprint.eq_ignore_ascii_case(&peer.key))
                    || r.addresses.iter().any(|a| a.addr == peer.address)
            });
            out.push(DialTarget {
                peer: peer.clone(),
                configured: true,
                source: "config".into(),
                name: recorded.map(|r| r.name.clone()).unwrap_or_default(),
                last_seen_ms: recorded.and_then(|r| r.last_connected_ms),
            });
        }
    }

    for recorded in &book.peers {
        if !own_fp.is_empty() && recorded.fingerprint.eq_ignore_ascii_case(own_fp) {
            continue;
        }
        for addr in &recorded.addresses {
            if seen_addrs.insert(addr.addr.clone()) {
                out.push(DialTarget {
                    peer: MeshPeer {
                        address: addr.addr.clone(),
                        key: recorded.fingerprint.clone(),
                    },
                    configured: false,
                    source: addr.source.clone(),
                    name: recorded.name.clone(),
                    last_seen_ms: Some(addr.last_seen_ms),
                });
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_book_persists_records_merges_and_skips_self() {
        let dir = crate::relay::tests::TempDir::new();
        std::fs::create_dir_all(dir.0.join("mesh")).unwrap();
        std::fs::write(dir.0.join("mesh/mesh-membership.bin"), b"stub").unwrap();
        let fp_a = "a".repeat(64);
        let fp_b = "b".repeat(64);

        upsert_peer_addr(&dir.0, &fp_a, "alpha", "192.168.1.10:7447", "invite", 1000).unwrap();
        record_connected(
            &dir.0,
            &fp_a,
            "alpha",
            Some("192.168.1.10"),
            &["192.168.1.10:7447".into(), "10.0.0.5:7447".into()],
            "handshake",
            2000,
        )
        .unwrap();
        upsert_peer_addr(&dir.0, &fp_b, "self", "192.168.1.20:7447", "lan", 3000).unwrap();

        let book = load_peers(&dir.0);
        let targets = merged_dial_targets(
            &[MeshPeer {
                address: "192.168.1.10:7447".into(),
                key: fp_a.clone(),
            }],
            &book,
            &fp_b,
        );
        assert_eq!(targets.len(), 2);
        assert!(targets[0].configured);
        assert_eq!(targets[0].peer.address, "192.168.1.10:7447");
        assert!(!targets[1].configured);
        assert_eq!(targets[1].peer.address, "10.0.0.5:7447");
        assert_eq!(targets[1].source, "handshake");

        assert!(remove_peer(&dir.0, "10.0.0.5:7447").unwrap());
        let book2 = load_peers(&dir.0);
        assert_eq!(book2.peers[0].addresses.len(), 1);
    }
}
