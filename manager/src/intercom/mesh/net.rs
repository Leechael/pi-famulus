use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::Path;

pub const LAN_DISCOVERY_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 74, 47);
pub const LAN_DISCOVERY_PORT: u16 = 7447;
const BEACON_MAX_BYTES: usize = 256;

pub fn lan_discovery_disabled_by_env() -> bool {
    std::env::var_os("PI_FAMULUS_NO_LAN_DISCOVERY").is_some()
        || std::env::var_os("PI_FAMULUS_TEST_CLOCK").is_some()
}

/// 198.18.0.0/15 is set aside for benchmarks. Proxy tools that hand out
/// fake IPs put it on a local TUN device, so no other machine reaches it.
fn is_fake_ip_range(v4: Ipv4Addr) -> bool {
    let [a, b, ..] = v4.octets();
    a == 198 && (b & 0xfe) == 18
}

/// Whether another mesh device can use `addr`, as far as the address itself
/// tells: what is passed on about other devices is checked with this.
pub fn usable_by_peers(addr: &str) -> bool {
    !matches!(addr.parse::<SocketAddr>(), Ok(SocketAddr::V4(v4)) if is_fake_ip_range(*v4.ip()))
}

fn is_usable_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !v4.is_loopback()
                && !v4.is_unspecified()
                && !v4.is_link_local()
                && !v4.is_multicast()
                && !is_fake_ip_range(v4)
        }
        IpAddr::V6(v6) => {
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && (v6.segments()[0] & 0xffc0) != 0xfe80
        }
    }
}

fn is_rfc1918(v4: Ipv4Addr) -> bool {
    let [a, b, ..] = v4.octets();
    a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
}

fn is_cgnat(v4: Ipv4Addr) -> bool {
    let [a, b, ..] = v4.octets();
    a == 100 && (64..=127).contains(&b)
}

fn route_probe_ip() -> Option<IpAddr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    if sock.connect("10.255.255.255:80").is_ok() {
        if let Ok(local) = sock.local_addr() {
            if is_usable_ip(local.ip()) {
                return Some(local.ip());
            }
        }
    }
    if sock.connect("192.0.2.1:80").is_ok() {
        if let Ok(local) = sock.local_addr() {
            if is_usable_ip(local.ip()) {
                return Some(local.ip());
            }
        }
    }
    None
}

/// Where Linux describes its network interfaces.
const SYSFS_NET: &str = "/sys/class/net";

/// A hardware interface has a `device` link; a bridge, bond or VLAN names
/// the interfaces it runs on in `lower_*` links.
fn backed_by_hardware(interface: &Path, depth: u8) -> bool {
    interface.join("device").exists()
        || (depth > 0
            && std::fs::read_dir(interface).is_ok_and(|entries| {
                entries.flatten().any(|entry| {
                    entry.file_name().to_string_lossy().starts_with("lower_")
                        && backed_by_hardware(&entry.path(), depth - 1)
                })
            }))
}

/// Whether `name` carries a container or VM network that only this machine
/// reaches. With sysfs (Linux) the kind decides: a bridge with no hardware
/// interface below it (docker0, br-…, cni0, podman0, virbr0), and veth by
/// name. Elsewhere only the name can tell: those, and on macOS the vmnet
/// bridges (bridge100 and up) and the vmnet/vnic interfaces of VM tools.
fn container_interface(sysfs: &Path, name: &str) -> bool {
    let entry = sysfs.join(name);
    if entry.exists() {
        return name.starts_with("veth")
            || (entry.join("bridge").is_dir() && !backed_by_hardware(&entry, 4));
    }
    let vmnet_bridge = name
        .strip_prefix("bridge")
        .and_then(|n| n.parse::<u32>().ok())
        .is_some_and(|n| n >= 100);
    vmnet_bridge
        || [
            "docker", "br-", "veth", "cni", "podman", "virbr", "vmnet", "vnic",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// The addresses of `interfaces` that other machines can be expected to
/// reach, the one the default route uses first.
fn usable_ips(
    sysfs: &Path,
    interfaces: &[(String, IpAddr)],
    primary: Option<IpAddr>,
) -> Vec<IpAddr> {
    let mut raw: Vec<IpAddr> = interfaces
        .iter()
        .filter(|(name, ip)| is_usable_ip(*ip) && !container_interface(sysfs, name))
        .map(|(_, ip)| *ip)
        .collect();
    // Where interfaces cannot be listed, the route's source address is all there is.
    let primary =
        primary.filter(|ip| is_usable_ip(*ip) && (interfaces.is_empty() || raw.contains(ip)));
    raw.extend(primary);
    let mut seen = HashSet::new();
    raw.retain(|ip| seen.insert(*ip));
    raw.sort_by_key(|ip| {
        let is_primary = Some(*ip) == primary;
        let tier = match ip {
            IpAddr::V4(_) if is_primary => 0,
            IpAddr::V4(v4) if is_rfc1918(*v4) => 1,
            IpAddr::V4(v4) if is_cgnat(*v4) => 2,
            IpAddr::V4(_) => 3,
            IpAddr::V6(_) if is_primary => 4,
            IpAddr::V6(_) => 5,
        };
        (tier, ip.to_string())
    });
    raw
}

#[cfg(unix)]
fn interface_addrs() -> Vec<(String, IpAddr)> {
    let mut out = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 || ifap.is_null() {
        return out;
    }
    let mut cur = ifap;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        let up = (ifa.ifa_flags as i32 & libc::IFF_UP) != 0;
        let loopback = (ifa.ifa_flags as i32 & libc::IFF_LOOPBACK) != 0;
        if up && !loopback && !ifa.ifa_addr.is_null() && !ifa.ifa_name.is_null() {
            let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }
                .to_string_lossy()
                .into_owned();
            let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
            if family == libc::AF_INET {
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                out.push((
                    name,
                    IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr))),
                ));
            } else if family == libc::AF_INET6 {
                let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
                out.push((
                    name,
                    IpAddr::V6(std::net::Ipv6Addr::from(sin6.sin6_addr.s6_addr)),
                ));
            }
        }
        cur = ifa.ifa_next;
    }
    unsafe { libc::freeifaddrs(ifap) };
    out
}

#[cfg(not(unix))]
fn interface_addrs() -> Vec<(String, IpAddr)> {
    Vec::new()
}

pub fn detect_local_ips() -> Vec<IpAddr> {
    usable_ips(Path::new(SYSFS_NET), &interface_addrs(), route_probe_ip())
}

pub fn format_host_port(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("{v4}:{port}"),
        IpAddr::V6(v6) => format!("[{v6}]:{port}"),
    }
}

/// The addresses this device tells its peers and puts into invites: those
/// its listener takes connections on, by the address it is bound to and not
/// by what `mesh.listen` says. A listener on a wildcard is told as the local
/// addresses of that family that a peer can be expected to reach (see
/// `usable_ips`), and one on the IPv6 wildcard as those of both families
/// where it takes IPv4 connections too. A listener on one address that
/// `mesh.listen` gives is told as that address, whatever it is. When
/// `mesh.listen` gives a name, the name is told as it is written: an invite
/// carries it and each peer resolves it. A peer that is told over a link
/// takes addresses only, so the address the name led to follows it, if it
/// is one a peer can be expected to reach: the system chose it, and may
/// have chosen a container bridge. Without a listener nothing is told.
pub fn advertised_addrs(listen: &str, bound: Option<Bound>) -> Vec<String> {
    #[cfg(test)]
    if let Some(given) = TEST_LOCAL_IPS.with_borrow(Clone::clone) {
        return advertised_from(listen, bound, || given);
    }
    advertised_from(listen, bound, detect_local_ips)
}

#[cfg(test)]
thread_local! {
    /// The addresses a unit test gives the machine in the place of its own,
    /// for what the thread of that test advertises.
    pub(crate) static TEST_LOCAL_IPS: std::cell::RefCell<Option<Vec<IpAddr>>> = const { std::cell::RefCell::new(None) };
}

fn advertised_from(
    listen: &str,
    bound: Option<Bound>,
    local_ips: impl FnOnce() -> Vec<IpAddr>,
) -> Vec<String> {
    let Some(Bound { addr, takes_v4 }) = bound.filter(|bound| bound.addr.port() != 0) else {
        return Vec::new();
    };
    let at = |ip: IpAddr| format_host_port(ip, addr.port());
    // In its IPv6-mapped form too, 0.0.0.0 is the IPv4 wildcard.
    if addr.ip().to_canonical().is_unspecified() {
        let taken = |ip: &IpAddr| Bound { addr, takes_v4 }.takes(*ip);
        return local_ips().into_iter().filter(taken).map(at).collect();
    }
    let Some((host, _)) = listen
        .rsplit_once(':')
        .filter(|_| listen.parse::<SocketAddr>().is_err())
    else {
        return vec![at(addr.ip())];
    };
    let reachable = local_ips().contains(&addr.ip()).then(|| at(addr.ip()));
    std::iter::once(format!("{host}:{}", addr.port()))
        .chain(reachable)
        .collect()
}

/// Where a listener takes connections: the address it is bound to and, for
/// one on the IPv6 wildcard, whether it takes IPv4 connections as well.
#[derive(Clone, Copy, Debug)]
pub struct Bound {
    pub addr: SocketAddr,
    pub takes_v4: bool,
}

/// The port of the listener, to tell a machine that will dial `from`: the
/// address of this machine that a link to it leaves from. None when the
/// listener takes no connection there, or when that address is not known.
pub fn port_at(bound: Option<Bound>, from: Option<IpAddr>) -> Option<u16> {
    bound
        .filter(|bound| from.is_some_and(|from| bound.takes(from)))
        .map(|bound| bound.addr.port())
}

/// The port of the listener, to announce in a LAN beacon. A machine that
/// hears a beacon dials the address it came from, which `source` gives when
/// the system tells it. A listener that takes connections at every IPv4
/// address of this machine takes one there whichever address that is: it is
/// announced, and `source` is not asked. Any other listener is announced
/// only when the beacon leaves from an address it takes connections at.
/// When the system does not tell that address, such a listener is not
/// announced: the machines that hear a beacon would dial a port that may be
/// closed there, and a machine that is not announced is still reached at
/// the addresses of its invite and of `mesh.peers`.
pub fn beacon_port(bound: Option<Bound>, source: impl FnOnce() -> Option<IpAddr>) -> Option<u16> {
    let bound = bound?;
    let taken = bound.takes_every_v4() || source().is_some_and(|from| bound.takes(from));
    taken.then(|| bound.addr.port())
}

impl Bound {
    /// Whether the listener takes a connection to `ip`, an address of this
    /// machine: every address of its family for a wildcard, and the IPv4
    /// ones too for an IPv6 wildcard that takes them; else its own address.
    /// An IPv4 address in its IPv6-mapped form, the listener's or `ip`,
    /// counts as that IPv4 address: a link that a listener on [::] took
    /// over IPv4 has one, and a listener on [::ffff:0.0.0.0] is one on IPv4.
    fn takes(&self, ip: IpAddr) -> bool {
        let (at, ip) = (self.addr.ip().to_canonical(), ip.to_canonical());
        match at.is_unspecified() {
            true if ip.is_ipv4() => self.takes_every_v4(),
            true => at.is_ipv6(),
            false => at == ip,
        }
    }

    /// Whether the listener takes a connection at every IPv4 address of this
    /// machine: one on the IPv4 wildcard, or on the IPv6 wildcard where it
    /// takes IPv4 connections too.
    fn takes_every_v4(&self) -> bool {
        let at = self.addr.ip().to_canonical();
        at.is_unspecified() && (at.is_ipv4() || self.takes_v4)
    }
}

/// The address a datagram to `dest` leaves this machine from, as the system
/// routes it now. Nothing is sent. None when the system does not tell: it
/// refuses to connect a socket to `dest`, as some do for a multicast group
/// or the broadcast address without a route, or gives the unspecified
/// address.
pub fn source_toward(dest: SocketAddr) -> Option<IpAddr> {
    let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    probe.set_broadcast(true).ok()?;
    probe.connect(dest).ok()?;
    probe
        .local_addr()
        .ok()
        .map(|addr| addr.ip())
        .filter(|ip| !ip.is_unspecified())
}

/// Where `listener` takes connections, as its socket says once it is bound.
pub fn bound(listener: &tokio::net::TcpListener) -> Option<Bound> {
    let addr = listener.local_addr().ok()?;
    Some(Bound {
        addr,
        takes_v4: takes_v4(listener),
    })
}

/// Where a listener for `listen` would take connections. A listener binds
/// the first address its text leads to that can be bound; this is the first
/// address the text leads to, and that address is not bound here. An invite
/// is made by a process that has no listener to ask, on a machine whose
/// daemon may hold the port.
pub fn would_bind(listen: &str) -> Option<Bound> {
    let addr = std::net::ToSocketAddrs::to_socket_addrs(listen)
        .ok()?
        .next()?;
    let wildcard = || std::net::TcpListener::bind((std::net::Ipv6Addr::UNSPECIFIED, 0));
    let takes_v4 = addr.is_ipv6()
        && addr.ip().is_unspecified()
        && wildcard().is_ok_and(|probe| takes_v4(&probe));
    Some(Bound { addr, takes_v4 })
}

/// Whether the IPv6 socket `socket` takes IPv4 connections as well. The
/// system decides that for a socket which was not told otherwise, as the
/// daemon's listener is not (`net.ipv6.bindv6only` on Linux and
/// `net.inet6.ip6.v6only` on macOS, which both let it by default).
#[cfg(unix)]
fn takes_v4(socket: &impl std::os::fd::AsRawFd) -> bool {
    let mut only: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: the descriptor is open while `socket` is borrowed, and `only`
    // is as long as `len` says.
    let read = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IPV6,
            libc::IPV6_V6ONLY,
            (&raw mut only).cast(),
            &raw mut len,
        )
    };
    read != 0 || only == 0
}

/// A Windows socket takes IPv6 connections only, unless it is told otherwise.
#[cfg(not(unix))]
fn takes_v4<T>(_socket: &T) -> bool {
    false
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LanBeacon {
    v: u8,
    mesh: String,
    device: String,
    port: u16,
}

fn prefix16(hex: &str) -> &str {
    &hex[..hex.len().min(16)]
}

pub fn encode_beacon(mesh_id_hex: &str, device_fp: &str, port: u16) -> Option<Vec<u8>> {
    if port == 0 || mesh_id_hex.len() < 16 || device_fp.len() < 16 {
        return None;
    }
    let bytes = serde_json::to_vec(&LanBeacon {
        v: 1,
        mesh: prefix16(mesh_id_hex).to_ascii_lowercase(),
        device: prefix16(device_fp).to_ascii_lowercase(),
        port,
    })
    .ok()?;
    (bytes.len() <= BEACON_MAX_BYTES).then_some(bytes)
}

pub fn decode_beacon(bytes: &[u8], own_mesh_id_hex: &str, own_device_fp: &str) -> Option<u16> {
    if bytes.len() > BEACON_MAX_BYTES {
        return None;
    }
    let beacon: LanBeacon = serde_json::from_slice(bytes).ok()?;
    if beacon.v != 1 || beacon.port == 0 {
        return None;
    }
    if own_mesh_id_hex.len() < 16 || own_device_fp.len() < 16 {
        return None;
    }
    if !beacon.mesh.eq_ignore_ascii_case(prefix16(own_mesh_id_hex)) {
        return None;
    }
    if beacon.device.eq_ignore_ascii_case(prefix16(own_device_fp)) {
        return None;
    }
    Some(beacon.port)
}

#[cfg(unix)]
pub fn bind_lan_udp() -> std::io::Result<tokio::net::UdpSocket> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let sock = unsafe { UdpSocket::from_raw_fd(fd) };
    let yes: libc::c_int = 1;
    unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            (&raw const yes).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "linux"
        ))]
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_REUSEPORT,
            (&raw const yes).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    let addr = libc::sockaddr_in {
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd"
        ))]
        sin_len: std::mem::size_of::<libc::sockaddr_in>() as u8,
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: LAN_DISCOVERY_PORT.to_be(),
        sin_addr: libc::in_addr { s_addr: 0 },
        sin_zero: [0; 8],
    };
    let rc = unsafe {
        libc::bind(
            sock.as_raw_fd(),
            (&raw const addr).cast(),
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let _ = sock.join_multicast_v4(&LAN_DISCOVERY_GROUP, &Ipv4Addr::UNSPECIFIED);
    let _ = sock.set_multicast_loop_v4(false);
    let _ = sock.set_broadcast(true);
    sock.set_nonblocking(true)?;
    tokio::net::UdpSocket::from_std(sock)
}

#[cfg(not(unix))]
pub fn bind_lan_udp() -> std::io::Result<tokio::net::UdpSocket> {
    let sock = UdpSocket::bind(SocketAddr::from((
        Ipv4Addr::UNSPECIFIED,
        LAN_DISCOVERY_PORT,
    )))?;
    let _ = sock.join_multicast_v4(&LAN_DISCOVERY_GROUP, &Ipv4Addr::UNSPECIFIED);
    let _ = sock.set_multicast_loop_v4(false);
    let _ = sock.set_broadcast(true);
    sock.set_nonblocking(true)?;
    tokio::net::UdpSocket::from_std(sock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beacon_roundtrip_filters_own_device_and_other_meshes() {
        let mesh = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let other_mesh = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let dev_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let dev_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        let bytes = encode_beacon(mesh, dev_a, 7447).unwrap();
        assert_eq!(decode_beacon(&bytes, mesh, dev_b), Some(7447));
        assert_eq!(decode_beacon(&bytes, mesh, dev_a), None);
        assert_eq!(decode_beacon(&bytes, other_mesh, dev_b), None);
        assert_eq!(decode_beacon(b"not-json", mesh, dev_b), None);
    }

    fn bound_at(addr: &str, takes_v4: bool) -> Option<Bound> {
        Some(Bound {
            addr: addr.parse().unwrap(),
            takes_v4,
        })
    }

    #[test]
    fn advertised_addrs_keeps_loopback_isolated_and_tells_nothing_without_a_listener() {
        assert_eq!(
            advertised_addrs("127.0.0.1:0", bound_at("127.0.0.1:54321", false)),
            ["127.0.0.1:54321"]
        );
        for listen in ["off", "", "0.0.0.0:7447", "castle.local:7447"] {
            assert!(advertised_addrs(listen, None).is_empty(), "{listen}");
        }
    }

    /// castle's interfaces, with a proxy tool's TUN device on the default route.
    #[cfg(unix)]
    fn interfaces() -> Vec<(String, IpAddr)> {
        [
            ("utun4", "198.18.0.1"),
            ("enp4s0", "192.168.50.5"),
            ("enp4s0", "fd12:3456:789a::5"),
            ("enp4s0", "fe80::32c6:7096:1e38:5162"),
            ("tailscale0", "100.86.59.51"),
            ("tailscale0", "fd7a:115c:a1e0:ab12:4843:cd96:6256:3b33"),
            ("docker0", "172.17.0.1"),
            ("br-82573706527d", "172.18.0.1"),
            ("br-82573706527d", "fd00:dead:beef::1"),
            ("veth49d4efc", "10.88.0.2"),
            ("br-lan", "192.168.60.1"),
        ]
        .into_iter()
        .map(|(name, ip)| (name.to_string(), ip.parse().unwrap()))
        .collect()
    }

    /// What Linux shows in /sys/class/net for those interfaces: docker0 and
    /// br-82573706527d are bridges with nothing but a veth below them, br-lan
    /// is a bridge on a bond of the wired interface.
    #[cfg(unix)]
    fn sysfs() -> crate::relay::tests::TempDir {
        let dir = crate::relay::tests::TempDir::new();
        let mkdir = |path: &str| std::fs::create_dir_all(dir.0.join(path)).unwrap();
        let lower = |upper: &str, name: &str| {
            std::os::unix::fs::symlink(
                format!("../{name}"),
                dir.0.join(upper).join(format!("lower_{name}")),
            )
            .unwrap()
        };
        for name in ["utun4", "tailscale0", "veth49d4efc", "bond0"] {
            mkdir(name);
        }
        for bridge in ["docker0", "br-82573706527d", "br-lan"] {
            mkdir(&format!("{bridge}/bridge"));
        }
        mkdir("enp4s0/device");
        lower("br-82573706527d", "veth49d4efc");
        lower("br-lan", "bond0");
        lower("bond0", "enp4s0");
        dir
    }

    #[cfg(unix)]
    #[test]
    fn peers_are_told_only_addresses_they_can_reach() {
        let sysfs = sysfs();
        let primary: Option<IpAddr> = Some("198.18.0.1".parse().unwrap());
        let told = |at: &str| {
            advertised_from(at, bound_at(at, true), || {
                usable_ips(&sysfs.0, &interfaces(), primary)
            })
        };
        let reachable = [
            "192.168.50.5:7447",
            "192.168.60.1:7447",
            "100.86.59.51:7447",
            "[fd12:3456:789a::5]:7447",
            "[fd7a:115c:a1e0:ab12:4843:cd96:6256:3b33]:7447",
        ];
        // A listener on the IPv6 wildcard that takes IPv4 connections too.
        assert_eq!(
            told("[::]:7447"),
            reachable,
            "the LAN, a LAN bridge, Tailscale and ULAs stay; the proxy TUN, the container bridges and the veth go"
        );
        assert_eq!(told("0.0.0.0:7447"), reachable[..3]);
        // An address `mesh.listen` names is advertised whatever it is, and
        // alone: nothing listens at the others.
        for named in ["198.18.0.1:7447", "172.17.0.1:7447"] {
            assert_eq!(told(named), [named]);
        }
    }

    /// What a machine with a LAN address, a Tailscale address and a ULA tells
    /// of its listener, by the address the listener is bound to.
    #[test]
    fn peers_are_told_where_the_listener_is_bound() {
        let local = || {
            ["192.168.50.5", "100.86.59.51", "fd12:3456:789a::5"]
                .map(|ip| ip.parse().unwrap())
                .to_vec()
        };
        let told = |listen: &str, at: &str, takes_v4: bool| {
            advertised_from(listen, bound_at(at, takes_v4), local)
        };
        // One address: that one alone, at the port the listener has.
        for named in [
            "192.168.50.5:7447",
            "10.9.9.9:7447",
            "127.0.0.1:7447",
            "[fd12:3456:789a::5]:7447",
            "[::1]:7447",
        ] {
            assert_eq!(told(named, named, true), [named]);
        }
        assert_eq!(
            told("192.168.50.5:0", "192.168.50.5:40123", true),
            ["192.168.50.5:40123"]
        );
        // The IPv4 wildcard takes IPv4 connections and no others.
        let v4 = ["192.168.50.5:7447", "100.86.59.51:7447"];
        assert_eq!(told("0.0.0.0:7447", "0.0.0.0:7447", true), v4);
        // The IPv6 wildcard takes IPv4 ones too where its socket says so.
        let both = [v4[0], v4[1], "[fd12:3456:789a::5]:7447"];
        assert_eq!(told("[::]:7447", "[::]:7447", true), both);
        assert_eq!(told("[::]:7447", "[::]:7447", false), both[2..]);
        assert_eq!(
            told("[::]:0", "[::]:40123", false),
            ["[fd12:3456:789a::5]:40123"]
        );
        // A name is told as it is written, which is what an invite carries
        // and a peer resolves, and then the address it led the listener to,
        // which is what a peer takes over a link.
        assert_eq!(
            told("castle.local:7447", "192.168.50.5:7447", true),
            ["castle.local:7447", "192.168.50.5:7447"]
        );
        assert_eq!(
            told("castle.local:0", "192.168.50.5:40123", true),
            ["castle.local:40123", "192.168.50.5:40123"]
        );
        // The address a name led to is whichever the system resolved the
        // name to. It is told like the addresses of a wildcard: if another
        // machine can be expected to reach it, which the address of a
        // container bridge and a loopback address are not.
        assert_eq!(
            told("castle.local:7447", "172.17.0.1:7447", true),
            ["castle.local:7447"]
        );
        assert_eq!(
            told("localhost:7447", "127.0.0.1:7447", true),
            ["localhost:7447"]
        );
        // An address that `mesh.listen` gives itself is told whatever it is.
        assert_eq!(
            told("172.17.0.1:7447", "172.17.0.1:7447", true),
            ["172.17.0.1:7447"]
        );
        // A link-local address is told without the zone of its listener,
        // which numbers an interface of this machine and no other.
        assert_eq!(
            told("[fe80::1%3]:7447", "[fe80::1%3]:7447", true),
            ["[fe80::1]:7447"]
        );
        // A listener without a port.
        assert!(told("192.168.50.5:0", "192.168.50.5:0", true).is_empty());
    }

    /// `[::ffff:0.0.0.0]` is the IPv4 wildcard in its IPv6-mapped form. Its
    /// listener takes IPv4 connections at every address of the machine, and
    /// is told as one on 0.0.0.0 is.
    #[test]
    fn the_mapped_ipv4_wildcard_is_told_as_the_addresses_of_the_machine() {
        let local = || {
            ["192.168.50.5", "100.86.59.51", "fd12:3456:789a::5"]
                .map(|ip| ip.parse().unwrap())
                .to_vec()
        };
        for takes_v4 in [true, false] {
            let listen = "[::ffff:0.0.0.0]:7447";
            let told = advertised_from(listen, bound_at(listen, takes_v4), local);
            assert_eq!(told, ["192.168.50.5:7447", "100.86.59.51:7447"]);
        }
    }

    /// A machine tells the port of its listener for an address of its own
    /// only where the listener takes connections: a peer records the port
    /// with the address a link comes from, and a machine that hears a beacon
    /// dials the address the beacon came from.
    #[test]
    fn the_port_is_told_only_for_an_address_the_listener_takes() {
        let port = |at: &str, takes_v4: bool, from: &str| {
            port_at(bound_at(at, takes_v4), Some(from.parse().unwrap()))
        };
        // A listener on one address: that address, and no other.
        assert_eq!(port("127.0.0.1:7447", false, "127.0.0.1"), Some(7447));
        assert_eq!(port("127.0.0.1:7447", false, "::1"), None);
        assert_eq!(port("192.168.50.5:7447", false, "100.86.59.51"), None);
        // The IPv4 wildcard: every IPv4 address, and no IPv6 one.
        assert_eq!(port("0.0.0.0:7447", false, "192.168.50.5"), Some(7447));
        assert_eq!(port("0.0.0.0:7447", false, "fd12:3456:789a::5"), None);
        // The IPv6 wildcard: IPv4 ones too where its socket takes them. A
        // link it took over IPv4 has that address in its mapped form.
        assert_eq!(port("[::]:7447", false, "fd12:3456:789a::5"), Some(7447));
        assert_eq!(port("[::]:7447", false, "192.168.50.5"), None);
        assert_eq!(port("[::]:7447", true, "192.168.50.5"), Some(7447));
        assert_eq!(port("[::]:7447", true, "::ffff:192.168.50.5"), Some(7447));
        // The IPv4 wildcard in its mapped form is a listener on IPv4 alone.
        assert_eq!(
            port("[::ffff:0.0.0.0]:7447", true, "::ffff:192.168.50.5"),
            Some(7447)
        );
        assert_eq!(
            port("[::ffff:0.0.0.0]:7447", true, "fd12:3456:789a::5"),
            None
        );
        // No listener, or no address to tell it for.
        assert_eq!(port_at(None, Some(Ipv4Addr::LOCALHOST.into())), None);
        assert_eq!(port_at(bound_at("0.0.0.0:7447", false), None), None);
    }

    /// A machine that hears a beacon dials the address it came from, so a
    /// beacon carries the port only when the listener takes connections at
    /// the address the system sends it from. A datagram to this machine
    /// leaves from the address it goes to; nothing is sent here.
    #[test]
    fn a_beacon_tells_the_port_only_from_an_address_the_listener_takes() {
        let dest: SocketAddr = "127.0.0.1:9".parse().unwrap();
        assert_eq!(source_toward(dest), Some(Ipv4Addr::LOCALHOST.into()));
        let beacon = |at: &str| beacon_port(bound_at(at, false), || source_toward(dest));
        assert_eq!(beacon("0.0.0.0:7447"), Some(7447));
        assert_eq!(beacon("127.0.0.1:7447"), Some(7447));
        assert_eq!(beacon("127.0.0.2:7447"), None);
        assert_eq!(beacon("[::]:7447"), None);
        assert_eq!(
            beacon_port(bound_at("[::]:7447", true), || source_toward(dest)),
            Some(7447)
        );
    }

    /// The system does not always say which address a beacon leaves from:
    /// it may refuse to connect a socket to the multicast group or to the
    /// broadcast address, or give the unspecified address for it. A
    /// listener that takes connections at every IPv4 address of the machine
    /// is announced all the same, as it takes one at whichever address that
    /// is, and the address is not asked for. A listener on one address, and
    /// one on the IPv6 wildcard that takes no IPv4 connections, are not
    /// announced then: nothing is announced that may be closed.
    #[test]
    fn a_beacon_without_a_known_source_is_sent_for_a_listener_on_every_ipv4_address_alone() {
        for unknown in [None, Some(IpAddr::from(Ipv4Addr::UNSPECIFIED))] {
            let beacon = |at: &str, takes_v4: bool| beacon_port(bound_at(at, takes_v4), || unknown);
            assert_eq!(beacon("0.0.0.0:7447", false), Some(7447), "{unknown:?}");
            assert_eq!(beacon("[::]:7447", true), Some(7447), "{unknown:?}");
            assert_eq!(
                beacon("[::ffff:0.0.0.0]:7447", true),
                Some(7447),
                "{unknown:?}"
            );
            assert_eq!(beacon("[::]:7447", false), None, "{unknown:?}");
            assert_eq!(beacon("192.168.50.5:7447", false), None, "{unknown:?}");
            assert_eq!(
                beacon("[fd12:3456:789a::5]:7447", false),
                None,
                "{unknown:?}"
            );
        }
        // The address is not asked for where it decides nothing.
        let unasked = || -> Option<IpAddr> { panic!("the source of a beacon was asked for") };
        assert_eq!(
            beacon_port(bound_at("0.0.0.0:7447", false), unasked),
            Some(7447)
        );
        assert_eq!(
            beacon_port(bound_at("[::]:7447", true), unasked),
            Some(7447)
        );
        assert_eq!(beacon_port(None, unasked), None);
    }

    /// `mesh.listen` may give a name that leads to a wildcard, as `0` does:
    /// the system takes it for 0.0.0.0. The machine tells its addresses, as
    /// for the wildcard, and not the name, which would lead every other
    /// machine to itself.
    #[test]
    fn a_name_that_leads_to_a_wildcard_is_told_as_the_addresses_of_the_machine() {
        let local = || {
            ["192.168.50.5", "fd12:3456:789a::5"]
                .map(|ip| ip.parse().unwrap())
                .to_vec()
        };
        assert_eq!(
            advertised_from("0:7447", bound_at("0.0.0.0:7447", false), local),
            ["192.168.50.5:7447"]
        );
        // The same for an invite, which is made without a listener to ask.
        #[cfg(unix)]
        assert_eq!(
            advertised_from("0:7447", would_bind("0:7447"), local),
            ["192.168.50.5:7447"]
        );
    }

    /// The daemon leaves it to the system whether its listener on the IPv6
    /// wildcard takes IPv4 connections, and tells its peers what that
    /// listener then does.
    #[cfg(unix)]
    #[test]
    fn the_ipv6_wildcard_is_told_as_its_listener_takes_connections() {
        // A machine without IPv6 has no such listener.
        let Ok(listener) = std::net::TcpListener::bind("[::]:0") else {
            return;
        };
        let over_v4 =
            SocketAddr::from((Ipv4Addr::LOCALHOST, listener.local_addr().unwrap().port()));
        let taken =
            std::net::TcpStream::connect_timeout(&over_v4, std::time::Duration::from_secs(5))
                .is_ok();
        assert_eq!(takes_v4(&listener), taken);
        // What an invite is made from, with no listener to ask.
        assert_eq!(
            would_bind("[::]:7447").map(|bound| bound.takes_v4),
            Some(taken)
        );
        assert_eq!(
            would_bind("0:7447").map(|bound| bound.addr),
            Some("0.0.0.0:7447".parse().unwrap())
        );
        assert!(would_bind("").is_none() && would_bind("off").is_none());
    }

    #[test]
    fn without_sysfs_container_and_vm_interfaces_are_told_by_name() {
        let nowhere = Path::new("/nonexistent/sys/class/net");
        let dropped = [
            "docker0",
            "br-82573706527d",
            "veth49d4efc",
            "cni0",
            "podman0",
            "virbr0",
            "bridge100",
            "vmnet8",
            "vnic0",
        ];
        let kept = [
            "en0",
            "bridge0",
            "utun3",
            "tailscale0",
            "wg0",
            "eth0",
            "br0",
        ];
        for name in dropped {
            assert!(container_interface(nowhere, name), "{name}");
        }
        for name in kept {
            assert!(!container_interface(nowhere, name), "{name}");
        }
        let lan: IpAddr = "192.168.1.20".parse().unwrap();
        let interfaces = [
            ("en0".to_string(), lan),
            ("bridge100".to_string(), "192.168.64.1".parse().unwrap()),
        ];
        assert_eq!(usable_ips(nowhere, &interfaces, Some(lan)), [lan]);
        // No interface list at all: the route's source address is advertised.
        assert_eq!(usable_ips(nowhere, &[], Some(lan)), [lan]);
        assert!(usable_ips(nowhere, &[], Some("198.18.0.1".parse().unwrap())).is_empty());
    }

    #[test]
    fn fake_ip_addresses_of_other_devices_are_not_passed_on() {
        for addr in ["198.18.0.1:7447", "198.19.255.254:7447"] {
            assert!(!usable_by_peers(addr), "{addr}");
        }
        for addr in [
            "198.17.255.1:7447",
            "198.20.0.1:7447",
            "192.168.50.5:7447",
            "100.86.59.51:7447",
            "[fd7a:115c:a1e0::1]:7447",
            "castle.local:7447",
        ] {
            assert!(usable_by_peers(addr), "{addr}");
        }
    }
}
