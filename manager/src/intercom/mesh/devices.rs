//! One entry per mesh device. The daemon reports a row for every dial
//! address; `mesh status` and `top` show each device once.

use crate::proto::{MeshDetailStatus, PeerDetailStatus};

/// A device of the mesh, or an address where no device has answered yet.
pub struct Device<'a> {
    /// The row shown for it: its link, or else the address being tried.
    pub row: &'a PeerDetailStatus,
    /// Every per-address row of the device, `row` included.
    pub rows: Vec<&'a PeerDetailStatus>,
    /// Its name; empty for an address that no known device owns.
    pub name: &'a str,
    /// How many addresses are recorded for it besides the one shown.
    pub more: usize,
}

impl Device<'_> {
    pub fn connected(&self) -> bool {
        self.row.state.starts_with("connected")
    }

    /// Whether this machine leaves dialling it (`mesh peers pause`).
    pub fn paused(&self) -> bool {
        self.rows.iter().any(|row| row.paused)
    }

    /// The fingerprint its rows carry; empty for an unidentified address.
    pub fn fingerprint(&self) -> &str {
        self.rows.iter().map(|row| row.fingerprint.as_str()).find(|fp| !fp.is_empty()).unwrap_or("")
    }

    /// Whether it is known to be the root of the mesh.
    pub fn is_root(&self, mesh: Option<&MeshDetailStatus>) -> bool {
        mesh.is_some_and(|mesh| {
            !mesh.root_device_fp.is_empty() && self.fingerprint().eq_ignore_ascii_case(&mesh.root_device_fp)
        })
    }

    /// How a message names it: `leaf (0123456789ab)`, or its address.
    pub fn title(&self) -> String {
        let fp: String = self.fingerprint().chars().take(12).collect();
        match (self.name, fp.as_str()) {
            ("", "") => self.address().to_string(),
            ("", fp) => fp.to_string(),
            (name, "") => name.to_string(),
            (name, fp) => format!("{name} ({fp})"),
        }
    }

    /// False for an address that was only heard of (a LAN beacon, `mesh
    /// peers add`) and where no device has authenticated.
    pub fn identified(&self) -> bool {
        !self.row.fingerprint.is_empty() || !self.name.is_empty()
    }

    /// The address in use, or the one being tried; empty when none is
    /// known. A link the other side opened did not use an address this
    /// machine dials, so it has the recorded address at the IP it came from.
    pub fn address(&self) -> &str {
        let row = self.row;
        let from = (row.state == "connected-inbound" && !row.remote_ip.is_empty()).then_some(row.remote_ip.as_str());
        let at_ip = |addr: &&str| addr.parse::<std::net::SocketAddr>().is_ok_and(|a| Some(a.ip().to_string().as_str()) == from);
        match from {
            Some(ip) => row.all_addrs.iter().map(|a| a.addr.as_str()).find(at_ip).unwrap_or(ip),
            None => &row.address,
        }
    }

    /// `address`, and the count of the others while the device is not connected.
    pub fn address_cell(&self) -> String {
        let addr = if self.address().is_empty() { "-" } else { self.address() };
        if self.connected() || self.more == 0 {
            addr.to_string()
        } else {
            format!("{addr} (+{} more)", self.more)
        }
    }
}

/// What groups a row with others: the device's fingerprint. A configured
/// address has none until it answers, but the peer book may record it for a
/// device, whose rows then list it. Fingerprints are compared with
/// [`same_device`].
fn device_key<'a>(row: &'a PeerDetailStatus, rows: &'a [PeerDetailStatus]) -> (u8, &'a str) {
    let listed = |other: &&PeerDetailStatus| {
        !other.fingerprint.is_empty() && other.all_addrs.iter().any(|a| a.addr == row.address)
    };
    if !row.fingerprint.is_empty() {
        (0, &row.fingerprint)
    } else if let Some(owner) = rows.iter().find(listed) {
        (0, &owner.fingerprint)
    } else if !row.name.is_empty() {
        (1, &row.name)
    } else {
        (2, &row.address)
    }
}

/// Whether two keys name one device. A fingerprint is hex, and a key in
/// `mesh.peers` is kept as it was typed: its letter case says nothing.
fn same_device(a: (u8, &str), b: (u8, &str)) -> bool {
    a.0 == b.0 && if a.0 == 0 { a.1.eq_ignore_ascii_case(b.1) } else { a.1 == b.1 }
}

/// Which row speaks for a device: its link, then a dial in progress, then
/// the address that is retried next.
fn rank(row: &PeerDetailStatus) -> (u8, u64) {
    let order = match row.state.as_str() {
        state if state.starts_with("connected") => 0,
        "connecting" => 1,
        "backoff" => 2,
        "disconnected" => 3,
        "paused" => 4,
        "standby" => 5,
        _ => 6,
    };
    (order, row.retry_at_ms.unwrap_or(u64::MAX))
}

/// Group the per-address rows by device, in the order the devices first
/// appear; addresses that no device owns follow.
pub fn devices(rows: &[PeerDetailStatus]) -> Vec<Device<'_>> {
    let mut groups: Vec<((u8, &str), Vec<&PeerDetailStatus>)> = Vec::new();
    for row in rows {
        let key = device_key(row, rows);
        match groups.iter_mut().find(|(other, _)| same_device(*other, key)) {
            Some((_, members)) => members.push(row),
            None => groups.push((key, vec![row])),
        }
    }
    let mut out: Vec<Device<'_>> = groups
        .into_iter()
        .map(|(_, rows)| {
            let row = *rows.iter().min_by_key(|row| rank(row)).expect("a group has a row");
            let name = rows.iter().map(|r| r.name.as_str()).find(|name| !name.is_empty()).unwrap_or("");
            let mut others: Vec<&str> = rows
                .iter()
                .flat_map(|r| std::iter::once(r.address.as_str()).chain(r.all_addrs.iter().map(|a| a.addr.as_str())))
                .filter(|addr| !addr.is_empty() && *addr != row.address)
                .collect();
            others.sort_unstable();
            others.dedup();
            Device { row, rows, name, more: others.len() }
        })
        .collect();
    out.sort_by_key(|device| !device.identified());
    out
}

/// What a row shows for each device: its name, with the start of its
/// fingerprint when another device goes by the same name, as one does that
/// joined again under a new key.
pub fn labels(devices: &[Device<'_>]) -> Vec<String> {
    let shared = |device: &Device<'_>| {
        devices.iter().filter(|other| other.name.eq_ignore_ascii_case(device.name)).count() > 1
    };
    devices
        .iter()
        .map(|device| match device.name {
            "" => "-".to_string(),
            _ if shared(device) => device.title(),
            name => name.to_string(),
        })
        .collect()
}

/// The device that `target` names: a name, a fingerprint or the start of
/// one, or an address of its rows.
pub fn find<'d, 'a>(devices: &'d [Device<'a>], target: &str) -> Result<&'d Device<'a>, String> {
    let wanted = target.trim().to_ascii_lowercase();
    if wanted.is_empty() {
        return Err("a device name, fingerprint or address is required".into());
    }
    let named = |device: &&Device<'_>| {
        device.name.eq_ignore_ascii_case(&wanted)
            || device.fingerprint().to_ascii_lowercase().starts_with(&wanted)
            || device.rows.iter().any(|row| row.address.eq_ignore_ascii_case(&wanted))
    };
    let found: Vec<_> = devices.iter().filter(named).collect();
    match found[..] {
        [] => Err(format!("unknown device {target:?}; `mesh status` lists the devices")),
        [device] => Ok(device),
        _ => Err(format!(
            "ambiguous device {target:?}: pass a fingerprint; candidates: {}",
            found.iter().map(|device| device.title()).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// `3 devices, 2 connected`, and the unidentified addresses when there are any.
pub fn headline(devices: &[Device<'_>]) -> String {
    let plural = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let known = devices.iter().filter(|device| device.identified()).count();
    let connected = devices.iter().filter(|device| device.connected()).count();
    let mut text = format!("{}, {connected} connected", plural(known, "device", "devices"));
    if known < devices.len() {
        text.push_str(&format!(", {}", plural(devices.len() - known, "unidentified address", "unidentified addresses")));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::PeerAddrInfo;

    fn row(name: &str, fp: &str, address: &str, state: &str, recorded: &[&str]) -> PeerDetailStatus {
        PeerDetailStatus {
            name: name.into(),
            fingerprint: fp.into(),
            address: address.into(),
            state: state.into(),
            all_addrs: recorded
                .iter()
                .map(|addr| PeerAddrInfo { addr: (*addr).into(), source: "handshake".into(), last_seen_ms: 1 })
                .collect(),
            ..Default::default()
        }
    }

    /// `name state address` of every entry.
    fn listed(rows: &[PeerDetailStatus]) -> Vec<String> {
        devices(rows)
            .iter()
            .map(|d| format!("{} {} {}", if d.name.is_empty() { "-" } else { d.name }, d.row.state, d.address_cell()))
            .collect()
    }

    #[test]
    fn rows_with_one_fingerprint_are_one_device_and_its_link_speaks_for_it() {
        let recorded = ["10.0.0.1:7447", "10.0.0.2:7447", "10.0.0.3:7447"];
        let rows = [
            row("cube", "aa", "10.0.0.1:7447", "standby", &recorded),
            row("cube", "aa", "10.0.0.2:7447", "connected-outbound", &recorded),
            row("minis", "bb", "10.0.1.1:7447", "connected-inbound", &[]),
        ];
        assert_eq!(listed(&rows), ["cube connected-outbound 10.0.0.2:7447", "minis connected-inbound 10.0.1.1:7447"]);
        assert_eq!(headline(&devices(&rows)), "2 devices, 2 connected");
    }

    #[test]
    fn a_device_that_is_down_shows_the_dial_in_progress_or_the_next_retry() {
        let recorded = ["10.0.0.1:7447", "10.0.0.2:7447", "10.0.0.3:7447"];
        let waiting = |address: &str, retry_at_ms: u64| PeerDetailStatus {
            retry_at_ms: Some(retry_at_ms),
            ..row("castle", "cc", address, "backoff", &recorded)
        };
        let mut rows = vec![waiting("10.0.0.1:7447", 9_000), waiting("10.0.0.2:7447", 3_000), waiting("10.0.0.3:7447", 5_000)];
        assert_eq!(listed(&rows), ["castle backoff 10.0.0.2:7447 (+2 more)"], "the address retried next");
        rows[2].state = "connecting".into();
        assert_eq!(listed(&rows), ["castle connecting 10.0.0.3:7447 (+2 more)"], "a dial in progress comes first");
        assert_eq!(headline(&devices(&rows)), "1 device, 0 connected");
    }

    #[test]
    fn an_address_with_no_device_is_unidentified_and_listed_last() {
        let rows = [
            row("", "", "10.0.9.9:7447", "backoff", &["10.0.9.9:7447"]),
            row("cube", "aa", "10.0.0.1:7447", "connected-outbound", &["10.0.0.1:7447"]),
        ];
        assert_eq!(listed(&rows), ["cube connected-outbound 10.0.0.1:7447", "- backoff 10.0.9.9:7447"]);
        assert_eq!(headline(&devices(&rows)), "1 device, 1 connected, 1 unidentified address");
        assert_eq!(headline(&devices(&rows[..1])), "0 devices, 0 connected, 1 unidentified address");
    }

    #[test]
    fn a_configured_address_joins_the_device_the_peer_book_records_it_for() {
        // `mesh peers add 10.0.0.1:7447`: no key, so no fingerprint until it
        // answers; the peer book knows it as one of cube's addresses.
        let recorded = ["10.0.0.1:7447", "10.0.0.2:7447"];
        let rows = [
            row("cube", "", "10.0.0.1:7447", "backoff", &recorded),
            row("cube", "aa", "10.0.0.2:7447", "connecting", &recorded),
        ];
        assert_eq!(listed(&rows), ["cube connecting 10.0.0.2:7447 (+1 more)"]);
        // Alone, it is still a device: it has answered under that name before.
        assert_eq!(listed(&rows[..1]), ["cube backoff 10.0.0.1:7447 (+1 more)"]);
    }

    #[test]
    fn a_fingerprint_written_in_capitals_is_the_same_device() {
        // `mesh.peers` takes a key as it was typed. The peer book and a
        // link write fingerprints in lower case.
        let recorded = ["10.0.0.1:7447", "10.0.0.2:7447"];
        let rows = [
            row("cube", "AA", "10.0.0.1:7447", "standby", &recorded),
            row("cube", "aa", "10.0.0.2:7447", "connected-outbound", &recorded),
        ];
        assert_eq!(listed(&rows), ["cube connected-outbound 10.0.0.2:7447"]);
        assert_eq!(headline(&devices(&rows)), "1 device, 1 connected");
        // So is the device whose rows record an address that has no key.
        let rows = [
            row("cube", "", "10.0.0.1:7447", "backoff", &recorded),
            row("cube", "AA", "10.0.0.2:7447", "backoff", &recorded),
            row("cube", "aa", "10.0.0.3:7447", "connecting", &recorded),
        ];
        assert_eq!(listed(&rows), ["cube connecting 10.0.0.3:7447 (+2 more)"]);
    }

    #[test]
    fn a_link_the_other_side_opened_shows_the_address_it_came_from() {
        let recorded = ["100.64.0.7:7447", "192.168.50.197:7447"];
        let mut inbound = row("minis", "bb", "100.64.0.7:7447", "connected-inbound", &recorded);
        assert_eq!(listed(std::slice::from_ref(&inbound)), ["minis connected-inbound 100.64.0.7:7447"], "an older daemon reports no IP");
        inbound.remote_ip = "192.168.50.197".into();
        assert_eq!(listed(std::slice::from_ref(&inbound)), ["minis connected-inbound 192.168.50.197:7447"]);
        inbound.remote_ip = "192.168.50.4".into();
        assert_eq!(listed(std::slice::from_ref(&inbound)), ["minis connected-inbound 192.168.50.4"], "no address is recorded at that IP");
    }
}
