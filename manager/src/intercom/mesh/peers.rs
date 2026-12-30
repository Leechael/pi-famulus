use super::identity::{fingerprint, hex_decode, is_fingerprint, raw_from_spki, sibling_lock_path};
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
    /// Set by `mesh peers pause`: this machine does not dial the device. An
    /// earlier version ignores it, and drops it when it writes the book.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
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

impl PeerBook {
    /// The record of the device `fingerprint`. Without a fingerprint, or
    /// for a device not on record, the first record that lists `address`.
    pub fn record_for(&self, fingerprint: &str, address: &str) -> Option<&RecordedPeer> {
        let of_device =
            |r: &&RecordedPeer| !fingerprint.is_empty() && device_fingerprint(&r.fingerprint).eq_ignore_ascii_case(fingerprint);
        let lists = |r: &&RecordedPeer| r.addresses.iter().any(|a| a.addr == address);
        self.peers.iter().find(of_device).or_else(|| self.peers.iter().find(lists))
    }

    /// The record of the device `fingerprint`. For an address of no known
    /// device, the record it was last seen in.
    fn owner_of(&self, fingerprint: &str, address: &str) -> Option<&RecordedPeer> {
        if !fingerprint.is_empty() {
            return self.peers.iter().find(|r| device_fingerprint(&r.fingerprint).eq_ignore_ascii_case(fingerprint));
        }
        let seen = |r: &RecordedPeer| r.addresses.iter().find(|a| a.addr == address).map(|a| a.last_seen_ms);
        self.peers.iter().filter(|r| seen(r).is_some()).max_by_key(|r| seen(r))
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
            .position(|p| device_fingerprint(&p.fingerprint).eq_ignore_ascii_case(fp))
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

/// Whether `addr` is one the dialer can use. The dialer takes a socket
/// address (`192.168.1.5:7447`, `[fd7a::1]:7447`, `[fe80::1%3]:7447`).
/// Any other text it splits at the last colon into a host and a port and
/// hands the host to the resolver of the system, which takes a host name
/// (`castle.local:7447`) or an IPv6 address without brackets, with the
/// interface of a link-local one after a `%` (`fd7a::1:7447`,
/// `fe80::1%en0:7447`). In brackets it takes a zone only as a number.
///
/// An address reaches the peer book from an invite or from another machine
/// and is printed by `mesh status` and `top`, so nothing else is recorded:
/// no text with spaces, with characters that are not shown or that reverse
/// a line, or with the columns of a status row.
pub fn dialable(addr: &str) -> bool {
    if let Ok(socket) = addr.parse::<std::net::SocketAddr>() {
        return socket.port() != 0;
    }
    let Some((host, port)) = addr.rsplit_once(':') else {
        return false;
    };
    if !port.bytes().all(|b| b.is_ascii_digit()) || !port.parse::<u16>().is_ok_and(|port| port != 0) {
        return false;
    }
    let plain = |text: &str, others: &[u8]| text.bytes().all(|b| b.is_ascii_alphanumeric() || others.contains(&b));
    let (ip, zone) = host.split_once('%').map_or((host, None), |(ip, zone)| (ip, Some(zone)));
    if ip.parse::<std::net::Ipv6Addr>().is_ok() {
        return zone.is_none_or(|zone| (1..=32).contains(&zone.len()) && plain(zone, b"._-"));
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    let label = |label: &str| {
        (1..=63).contains(&label.len()) && plain(label, b"-_") && !label.starts_with('-') && !label.ends_with('-')
    };
    host.len() <= 253 && host.split('.').all(label)
}

/// Record `addr` for the device `fp`, or for no device. An address that the
/// dialer cannot use is refused and nothing is recorded; the name is
/// recorded as a machine shows it.
pub fn upsert_peer_addr(
    state_dir: &Path,
    fp: &str,
    name: &str,
    addr: &str,
    source: &str,
    now_ms: u64,
) -> Result<(), String> {
    if !dialable(addr) {
        return Err(format!("{addr:?} is not an address a machine can dial"));
    }
    let name = &super::transport::sanitise_peer_name(name);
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
                paused: false,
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
    let name = &super::transport::sanitise_peer_name(name);
    with_locked_book(state_dir, |book| {
        let idx = if let Some(idx) = book
            .peers
            .iter()
            .position(|p| device_fingerprint(&p.fingerprint).eq_ignore_ascii_case(&fp_norm))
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
                paused: false,
            });
            book.peers.len() - 1
        };
        let peer = &mut book.peers[idx];
        // Another device has the address now: it was not the one paused.
        if !peer.fingerprint.is_empty() && !device_fingerprint(&peer.fingerprint).eq_ignore_ascii_case(&fp_norm) {
            peer.paused = false;
        }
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

/// Forget the record that lists the address `target`, with all its
/// addresses, and the device whose last link came from the IP `target`.
/// Nothing else names a record to forget. A device chooses its own name,
/// which can be the address of another device, and a record without a
/// fingerprint or without a name is not the only one of its kind.
pub fn remove_peer(state_dir: &Path, target: &str) -> Result<bool, String> {
    let mut removed = false;
    with_locked_book(state_dir, |book| {
        let before = book.peers.len();
        book.peers
            .retain(|peer| !peer.addresses.iter().any(|a| a.addr == target) && peer.last_ip.as_deref() != Some(target));
        removed = book.peers.len() != before;
        removed
    })?;
    Ok(removed)
}

/// Stop or resume dialling the device `fp`, or the address `addr` when no
/// device is known there (`fp` is empty).
pub fn set_paused(state_dir: &Path, fp: &str, addr: &str, paused: bool, now_ms: u64) -> Result<(), String> {
    let of_device = |r: &RecordedPeer| !fp.is_empty() && device_fingerprint(&r.fingerprint).eq_ignore_ascii_case(fp);
    with_locked_book(state_dir, |book| {
        if !paused {
            // An address that was paused before its device was known has a
            // record of its own.
            let mut addrs: Vec<String> = book.peers.iter().filter(|r| of_device(r)).flat_map(|r| &r.addresses).map(|a| a.addr.clone()).collect();
            addrs.push(addr.to_string());
            for r in &mut book.peers {
                if of_device(r) || (r.fingerprint.is_empty() && r.addresses.iter().any(|a| addrs.contains(&a.addr))) {
                    r.paused = false;
                }
            }
            return true;
        }
        let bare = |r: &RecordedPeer| fp.is_empty() && r.fingerprint.is_empty() && r.addresses.iter().any(|a| a.addr == addr);
        if let Some(r) = book.peers.iter_mut().find(|r| of_device(r) || bare(r)) {
            r.paused = true;
            return true;
        }
        // Known from the configuration alone.
        let mut addresses = Vec::new();
        if fp.is_empty() {
            insert_addr(&mut addresses, addr, "config", now_ms);
        }
        book.peers.push(RecordedPeer {
            fingerprint: fp.to_ascii_lowercase(),
            name: String::new(),
            addresses,
            last_connected_ms: None,
            last_ip: None,
            paused: true,
        });
        true
    })
}

/// Forget the device `fp`: its record, with all its addresses.
pub fn forget_device(state_dir: &Path, fp: &str) -> Result<(), String> {
    with_locked_book(state_dir, |book| {
        let before = book.peers.len();
        book.peers.retain(|peer| !device_fingerprint(&peer.fingerprint).eq_ignore_ascii_case(fp));
        book.peers.len() != before
    })
}

#[derive(Clone, Debug)]
pub struct DialTarget {
    pub peer: MeshPeer,
    pub configured: bool,
    pub source: String,
    pub name: String,
    /// The device the address is known to belong to: the one its dial is
    /// pinned to, or else the one whose record lists it.
    pub fingerprint: String,
    pub last_seen_ms: Option<u64>,
    /// The device the peer book has at the address, also where `fingerprint`
    /// is empty because the configuration gives no key.
    pub owner: String,
    /// The device, or the address of no known device, is not to be dialled.
    pub paused: bool,
}

/// The fingerprint of the device that `key` names. `mesh.peers` takes the
/// key of a device as its fingerprint, in small or in capital letters, or as
/// its whole public key in hex, and a peer book that was edited by hand may
/// hold either. A link and the rows of its device carry the fingerprint in
/// small letters, and what a dial target carries is compared with them as it
/// stands. Text that is no key of a device is left as it is.
pub(super) fn device_fingerprint(key: &str) -> String {
    if is_fingerprint(key) {
        return key.to_ascii_lowercase();
    }
    match hex_decode(key).filter(|spki| raw_from_spki(spki).is_some()) {
        Some(spki) => fingerprint(&spki),
        None => key.to_string(),
    }
}

pub fn merged_dial_targets(
    static_peers: &[MeshPeer],
    book: &PeerBook,
    own_fp: &str,
) -> Vec<DialTarget> {
    let mut out = Vec::new();
    let mut seen_addrs = HashSet::new();
    // Addresses of entries whose key is this machine's own.
    let mut own_addrs = HashSet::new();

    for peer in static_peers {
        // The configuration keeps the key as it was written. The address is
        // dialled, pinned and listed under the device that the key names.
        let key = device_fingerprint(&peer.key);
        if !own_fp.is_empty() && key.eq_ignore_ascii_case(own_fp) {
            // The entry is left out: no other device passes that pin. The
            // peer book may still have a device at the address.
            own_addrs.insert(peer.address.as_str());
            continue;
        }
        if seen_addrs.insert(peer.address.clone()) {
            // An address with a key has the name of the device that the key
            // names, and not that of another device recorded at the address.
            let recorded = book
                .record_for(&key, &peer.address)
                .filter(|r| key.is_empty() || device_fingerprint(&r.fingerprint) == key);
            out.push(DialTarget {
                peer: MeshPeer { address: peer.address.clone(), key: key.clone() },
                configured: true,
                source: "config".into(),
                name: recorded.map(|r| r.name.clone()).unwrap_or_default(),
                fingerprint: key,
                last_seen_ms: recorded.and_then(|r| r.last_connected_ms),
                owner: String::new(),
                paused: false,
            });
        }
    }

    for recorded in &book.peers {
        if !own_fp.is_empty() && device_fingerprint(&recorded.fingerprint).eq_ignore_ascii_case(own_fp) {
            continue;
        }
        for addr in &recorded.addresses {
            // An address that the configuration gave this machine's own key
            // is dialled for a device recorded there, with that device's
            // pin, and not for a record that names none: that dial would
            // have no pin where the configuration asked for one.
            if recorded.fingerprint.is_empty() && own_addrs.contains(addr.addr.as_str()) {
                continue;
            }
            if seen_addrs.insert(addr.addr.clone()) {
                // A record without a fingerprint only says that the address
                // exists. When the record of another device lists it too, the
                // address is that device's: the one seen there last, whichever
                // record comes first. Its dial stays as it was, without a pin.
                let listed = |p: &&RecordedPeer| {
                    !p.fingerprint.is_empty() && !device_fingerprint(&p.fingerprint).eq_ignore_ascii_case(own_fp)
                };
                let owner = if recorded.fingerprint.is_empty() {
                    book.peers
                        .iter()
                        .filter(listed)
                        .filter_map(|p| p.addresses.iter().find(|a| a.addr == addr.addr).map(|a| (a.last_seen_ms, p)))
                        .min_by_key(|(seen, _)| std::cmp::Reverse(*seen))
                        .map_or(recorded, |(_, p)| p)
                } else {
                    recorded
                };
                out.push(DialTarget {
                    peer: MeshPeer {
                        address: addr.addr.clone(),
                        key: device_fingerprint(&recorded.fingerprint),
                    },
                    configured: false,
                    source: addr.source.clone(),
                    name: owner.name.clone(),
                    fingerprint: device_fingerprint(&owner.fingerprint),
                    last_seen_ms: Some(addr.last_seen_ms),
                    owner: String::new(),
                    paused: false,
                });
            }
        }
    }

    for target in &mut out {
        let owner = book.owner_of(&target.fingerprint, &target.peer.address);
        target.paused = owner.is_some_and(|r| r.paused);
        target.owner = owner.map_or(target.fingerprint.clone(), |r| device_fingerprint(&r.fingerprint));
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

    #[test]
    fn a_pause_covers_every_address_of_its_device_and_only_resuming_ends_it() {
        let dir = crate::relay::tests::TempDir::new();
        std::fs::create_dir_all(dir.0.join("mesh")).unwrap();
        std::fs::write(dir.0.join("mesh/mesh-membership.bin"), b"stub").unwrap();
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        for (fp, addr) in [(&a, "10.0.0.1:1"), (&a, "10.0.0.2:1"), (&b, "10.0.0.3:1")] {
            upsert_peer_addr(&dir.0, fp, "twin", addr, "handshake", 1).unwrap();
        }
        // One of them is configured without a key, one only with a key.
        let configured = [
            MeshPeer { address: "10.0.0.1:1".into(), key: String::new() },
            MeshPeer { address: "10.0.0.9:1".into(), key: a.clone() },
        ];
        let paused = || -> Vec<String> {
            let targets = merged_dial_targets(&configured, &load_peers(&dir.0), "");
            let mut paused: Vec<_> = targets.into_iter().filter(|t| t.paused).map(|t| t.peer.address).collect();
            paused.sort();
            paused
        };
        assert!(paused().is_empty());
        set_paused(&dir.0, &a, "", true, 2).unwrap();
        let all = ["10.0.0.1:1", "10.0.0.2:1", "10.0.0.9:1"];
        assert_eq!(paused(), all);
        // Word of the device from another machine, or a link it opens.
        upsert_peer_addr(&dir.0, &a, "twin", "10.0.0.2:1", "gossip", 3).unwrap();
        record_connected(&dir.0, &a, "twin", None, &["10.0.0.1:1".into()], "handshake", 4).unwrap();
        assert_eq!(paused(), all);
        set_paused(&dir.0, &a, "", false, 5).unwrap();
        assert!(paused().is_empty());
        // An address where no device is known, and then the device there.
        set_paused(&dir.0, "", "10.0.0.7:1", true, 6).unwrap();
        assert_eq!(paused(), ["10.0.0.7:1"]);
        upsert_peer_addr(&dir.0, "", "", "10.0.0.7:1", "lan", 7).unwrap();
        assert_eq!(paused(), ["10.0.0.7:1"], "a LAN beacon does not resume it");
        set_paused(&dir.0, "", "10.0.0.7:1", false, 8).unwrap();
        assert!(paused().is_empty());
        // Another device that takes over a paused address is not paused.
        set_paused(&dir.0, &b, "", true, 9).unwrap();
        record_connected(&dir.0, &"c".repeat(64), "new", None, &["10.0.0.3:1".into()], "handshake", 10).unwrap();
        assert!(paused().is_empty());
        // A book of an earlier version has no pause.
        let earlier: RecordedPeer = serde_json::from_str(r#"{"fingerprint":"aa"}"#).unwrap();
        assert!(!earlier.paused && !serde_json::to_string(&earlier).unwrap().contains("paused"));
    }

    fn record(fp: &str, name: &str, addrs: &[(&str, &str)]) -> RecordedPeer {
        RecordedPeer {
            fingerprint: fp.into(),
            name: name.into(),
            addresses: addrs
                .iter()
                .map(|(addr, source)| PeerAddressRecord { addr: (*addr).into(), source: (*source).into(), last_seen_ms: 1 })
                .collect(),
            last_connected_ms: None,
            last_ip: None,
            paused: false,
        }
    }

    /// `(address, device, name, pin)` of every dial target.
    fn dialled(book: &PeerBook, own_fp: &str) -> Vec<(String, String, String, String)> {
        merged_dial_targets(&[], book, own_fp)
            .into_iter()
            .map(|t| (t.peer.address, t.fingerprint, t.name, t.peer.key))
            .collect()
    }

    #[test]
    fn an_address_a_device_also_lists_is_dialled_as_that_device() {
        let castle = "c".repeat(64);
        let own = "d".repeat(64);
        // A LAN beacon was heard from 192.168.50.5 before castle said the
        // address was its own, so the bare record comes first in the book.
        let book = PeerBook {
            version: 1,
            peers: vec![
                record("", "", &[("192.168.50.5:7447", "lan")]),
                record(&castle, "castle", &[("100.86.59.51:7447", "handshake"), ("192.168.50.5:7447", "handshake")]),
                record("", "", &[("192.168.50.9:7447", "lan")]),
                record("", "", &[("192.168.50.169:7447", "lan")]),
                record(&own, "leaf", &[("192.168.50.169:7447", "handshake")]),
            ],
        };
        assert_eq!(
            dialled(&book, &own),
            [
                // castle's, but dialled without a pin as before: only the beacon's record names no key.
                ("192.168.50.5:7447".to_string(), castle.clone(), "castle".to_string(), String::new()),
                ("100.86.59.51:7447".to_string(), castle.clone(), "castle".to_string(), castle.clone()),
                // No device has claimed this one: it stays a bare address.
                ("192.168.50.9:7447".to_string(), String::new(), String::new(), String::new()),
                // Only this machine's own record lists this one. The beacon
                // came from another device, so it is dialled as it was.
                ("192.168.50.169:7447".to_string(), String::new(), String::new(), String::new()),
            ],
        );
    }

    #[test]
    fn a_configured_key_in_any_form_is_dialled_as_the_fingerprint_of_its_device() {
        // The public key of a device as hex, and its fingerprint.
        let spki = format!("302a300506032b6570032100{}", "5a".repeat(32));
        let castle = fingerprint(&hex_decode(&spki).unwrap());
        // A LAN beacon was heard from the configured address before castle
        // linked, so a record without a device lists it and comes first.
        let book = PeerBook {
            version: 1,
            peers: vec![
                record("", "", &[("192.168.50.5:7447", "lan")]),
                record(&castle, "castle", &[("100.86.59.51:7447", "handshake")]),
            ],
        };
        for key in [castle.clone(), castle.to_uppercase(), spki.clone(), spki.to_uppercase()] {
            let configured = [MeshPeer { address: "192.168.50.5:7447".into(), key: key.clone() }];
            let targets = merged_dial_targets(&configured, &book, "");
            let at = &targets[0];
            assert_eq!(
                (at.peer.address.as_str(), at.fingerprint.as_str(), at.peer.key.as_str(), at.name.as_str()),
                ("192.168.50.5:7447", castle.as_str(), castle.as_str(), "castle"),
                "{key}"
            );
            // The name is that of the device the key names. A record of
            // another device that lists the address does not name this one.
            let elsewhere = PeerBook {
                version: 1,
                peers: vec![record(&"b".repeat(64), "minis", &[("192.168.50.5:7447", "handshake")])],
            };
            assert_eq!(merged_dial_targets(&configured, &elsewhere, "")[0].name, "", "{key}");
            // An entry with this machine's own key is left out, and its
            // address is not dialled without a pin for a record that names
            // no device.
            assert!(merged_dial_targets(&configured, &book, &castle).is_empty(), "{key}");
            // A device that the peer book records at the address is dialled
            // there, pinned to that device, whichever record comes first.
            let minis = "b".repeat(64);
            let recorded = PeerBook {
                version: 1,
                peers: vec![
                    record("", "", &[("192.168.50.5:7447", "lan")]),
                    record(&minis, "minis", &[("192.168.50.5:7447", "handshake")]),
                ],
            };
            let targets = merged_dial_targets(&configured, &recorded, &castle);
            assert_eq!(targets.len(), 1, "{key}: {targets:?}");
            let at = &targets[0];
            assert_eq!(
                (at.peer.address.as_str(), at.peer.key.as_str(), at.fingerprint.as_str(), at.name.as_str(), at.configured),
                ("192.168.50.5:7447", minis.as_str(), minis.as_str(), "minis", false),
                "{key}"
            );
        }
    }

    /// A peer book that was edited by hand may hold the public key of a
    /// device where its fingerprint belongs. What is recorded of the device
    /// later goes into that record, and not into a second one beside it.
    #[test]
    fn a_device_recorded_by_its_public_key_keeps_one_record() {
        let spki = format!("302a300506032b6570032100{}", "5a".repeat(32));
        let castle = fingerprint(&hex_decode(&spki).unwrap());
        let edited = |dir: &Path| {
            std::fs::create_dir_all(dir.join("mesh")).unwrap();
            std::fs::write(dir.join("mesh/mesh-membership.bin"), b"stub").unwrap();
            let book = PeerBook { version: 1, peers: vec![record(&spki.to_uppercase(), "castle", &[("192.168.1.10:7447", "handshake")])] };
            std::fs::write(dir.join("mesh").join(PEERS_FILE), serde_json::to_vec(&book).unwrap()).unwrap();
        };
        let addresses = |peer: &RecordedPeer| -> Vec<String> { peer.addresses.iter().map(|a| a.addr.clone()).collect() };

        // The device links: its record has the fingerprint every version
        // writes from then on, and the IP the link came from.
        let dir = crate::relay::tests::TempDir::new();
        edited(&dir.0);
        record_connected(&dir.0, &castle, "castle", Some("10.0.0.5"), &["10.0.0.5:7447".into()], "handshake", 2000).unwrap();
        let book = load_peers(&dir.0);
        assert_eq!(book.peers.len(), 1, "{book:?}");
        assert_eq!((book.peers[0].fingerprint.as_str(), book.peers[0].last_ip.as_deref()), (castle.as_str(), Some("10.0.0.5")));
        assert_eq!(addresses(&book.peers[0]), ["10.0.0.5:7447", "192.168.1.10:7447"]);

        // Another machine passes an address of the device on.
        let dir = crate::relay::tests::TempDir::new();
        edited(&dir.0);
        upsert_peer_addr(&dir.0, &castle, "castle", "10.0.0.5:7447", "gossip", 2000).unwrap();
        let book = load_peers(&dir.0);
        assert_eq!(book.peers.len(), 1, "{book:?}");
        assert_eq!(addresses(&book.peers[0]), ["10.0.0.5:7447", "192.168.1.10:7447"]);
    }

    /// A peer book that was edited by hand may hold the public key of a
    /// device where its fingerprint belongs. The record is that of the
    /// device all the same: it names the device, and this machine's own is
    /// not dialled.
    #[test]
    fn a_public_key_in_the_peer_book_is_the_record_of_its_device() {
        let key = |byte: &str| format!("302a300506032b6570032100{}", byte.repeat(32));
        let fp = |spki: &str| fingerprint(&hex_decode(spki).unwrap());
        let (castle, own) = (key("5a"), key("6b"));
        let book = PeerBook {
            version: 1,
            peers: vec![
                record("", "", &[("192.168.50.9:7447", "lan")]),
                record(&castle, "castle", &[("100.86.59.51:7447", "handshake")]),
                record(&own.to_uppercase(), "leaf", &[("192.168.50.169:7447", "handshake"), ("192.168.50.9:7447", "handshake")]),
            ],
        };
        let configured = [MeshPeer { address: "192.168.50.5:7447".into(), key: castle.clone() }];
        let targets: Vec<_> = merged_dial_targets(&configured, &book, &fp(&own))
            .into_iter()
            .map(|t| (t.peer.address, t.fingerprint, t.name, t.peer.key))
            .collect();
        let castle = fp(&castle);
        assert_eq!(
            targets,
            [
                ("192.168.50.5:7447".to_string(), castle.clone(), "castle".to_string(), castle.clone()),
                // Only this machine's own record lists this one as well: it
                // stays the bare address it was.
                ("192.168.50.9:7447".to_string(), String::new(), String::new(), String::new()),
                ("100.86.59.51:7447".to_string(), castle.clone(), "castle".to_string(), castle.clone()),
            ],
        );
    }

    /// Every version has written a fingerprint to the peer book in small
    /// letters. A file that was edited by hand may hold it in capitals.
    #[test]
    fn a_fingerprint_in_capitals_in_the_peer_book_is_dialled_as_its_device() {
        let castle = "c".repeat(64);
        let book = PeerBook {
            version: 1,
            peers: vec![
                record("", "", &[("192.168.50.5:7447", "lan")]),
                record(&castle.to_uppercase(), "castle", &[("100.86.59.51:7447", "handshake"), ("192.168.50.5:7447", "handshake")]),
            ],
        };
        assert_eq!(
            dialled(&book, ""),
            [
                ("192.168.50.5:7447".to_string(), castle.clone(), "castle".to_string(), String::new()),
                ("100.86.59.51:7447".to_string(), castle.clone(), "castle".to_string(), castle.clone()),
            ],
        );
    }

    #[test]
    fn an_address_this_machine_once_had_is_still_dialled_for_the_device_that_has_it_now() {
        let (own, minis) = ("d".repeat(64), "b".repeat(64));
        // An old DHCP lease of this machine, gossiped back to it, now belongs to minis.
        let book = PeerBook {
            version: 1,
            peers: vec![
                record("", "", &[("192.168.50.20:7447", "lan")]),
                record(&own, "leaf", &[("192.168.50.20:7447", "gossip")]),
                record(&minis, "minis", &[("192.168.50.20:7447", "handshake")]),
            ],
        };
        assert_eq!(
            dialled(&book, &own),
            [("192.168.50.20:7447".to_string(), minis.clone(), "minis".to_string(), String::new())],
            "the address is dialled, without a pin as before, and is listed under minis"
        );
    }

    #[test]
    fn an_address_two_devices_list_belongs_to_the_one_seen_there_last() {
        let (castle, minis) = ("c".repeat(64), "b".repeat(64));
        let seen = |fp: &str, name: &str, last_seen_ms: u64| {
            let mut peer = record(fp, name, &[("192.168.50.20:7447", "handshake")]);
            peer.addresses[0].last_seen_ms = last_seen_ms;
            peer
        };
        let book = |castle_seen: u64, minis_seen: u64| PeerBook {
            version: 1,
            peers: vec![
                record("", "", &[("192.168.50.20:7447", "lan")]),
                seen(&castle, "castle", castle_seen),
                seen(&minis, "minis", minis_seen),
            ],
        };
        // castle had the address; minis was seen there later.
        assert_eq!(dialled(&book(1_000, 2_000), "")[0].2, "minis");
        assert_eq!(dialled(&book(2_000, 1_000), "")[0].2, "castle");
        assert_eq!(dialled(&book(1_000, 1_000), "")[0].2, "castle", "seen at the same time: the first record, as before");
    }

    #[test]
    fn only_what_the_dialer_can_use_is_an_address() {
        for addr in [
            // A socket address.
            "192.168.1.5:7447",
            "[fd7a:115c:a1e0::7f11:b936]:7447",
            "[fe80::1%3]:7447",
            // An IPv6 address without brackets, which the resolver is given
            // once the port has been split off at the last colon.
            "fd7a::1:7447",
            "::1:7447",
            "fe80::1%en0:7447",
            "fe80::1%3:7447",
            // A host name.
            "castle.local:7447",
            "castle.example.:7447",
            "build_host-2:7447",
            "localhost:1",
        ] {
            assert!(dialable(addr), "{addr}");
        }
        for addr in [
            "",
            "castle.local",
            "castle.local:",
            ":7447",
            "fd7a::1",
            "192.168.1.5:0",
            "fd7a::1:0",
            "castle.local:70000",
            "192.168.1.5:7447 ",
            "minis  backoff  192.0.2.9:7447",
            "192.0.2.8:7447\u{202e}",
            "castle\u{200b}.local:7447",
            "-castle.local:7447",
            "castle..local:7447",
            // In brackets the dialer takes a zone only as a number.
            "[fe80::1%en0]:7447",
            "fe80::1%:7447",
            "fe80::1%en 0:7447",
            "fe80::1%en0\u{202e}:7447",
            "castle.local%en0:7447",
            "http://castle.local:7447",
            "castle.local:7447/x",
            "c\u{e4}stle.local:7447",
        ] {
            assert!(!dialable(addr), "{addr:?}");
        }
    }
}
