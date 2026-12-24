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
            !v4.is_loopback() && !v4.is_unspecified() && !v4.is_link_local() && !v4.is_multicast() && !is_fake_ip_range(v4)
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
                    entry.file_name().to_string_lossy().starts_with("lower_") && backed_by_hardware(&entry.path(), depth - 1)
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
        return name.starts_with("veth") || (entry.join("bridge").is_dir() && !backed_by_hardware(&entry, 4));
    }
    let vmnet_bridge = name.strip_prefix("bridge").and_then(|n| n.parse::<u32>().ok()).is_some_and(|n| n >= 100);
    vmnet_bridge
        || ["docker", "br-", "veth", "cni", "podman", "virbr", "vmnet", "vnic"].iter().any(|prefix| name.starts_with(prefix))
}

/// The addresses of `interfaces` that other machines can be expected to
/// reach, the one the default route uses first.
fn usable_ips(sysfs: &Path, interfaces: &[(String, IpAddr)], primary: Option<IpAddr>) -> Vec<IpAddr> {
    let mut raw: Vec<IpAddr> = interfaces
        .iter()
        .filter(|(name, ip)| is_usable_ip(*ip) && !container_interface(sysfs, name))
        .map(|(_, ip)| *ip)
        .collect();
    // Where interfaces cannot be listed, the route's source address is all there is.
    let primary = primary.filter(|ip| is_usable_ip(*ip) && (interfaces.is_empty() || raw.contains(ip)));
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
            let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_string_lossy().into_owned();
            let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
            if family == libc::AF_INET {
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                out.push((name, IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)))));
            } else if family == libc::AF_INET6 {
                let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
                out.push((name, IpAddr::V6(std::net::Ipv6Addr::from(sin6.sin6_addr.s6_addr))));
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
/// its listener takes connections on. One address that `mesh.listen` names
/// is told alone, whatever it is, and a name as it is written: each peer
/// resolves it. A wildcard is told as the local addresses of its family
/// that a peer can be expected to reach (see `usable_ips`), and the IPv6
/// wildcard as those of both families where it takes IPv4 connections too.
pub fn advertised_addrs(listen: &str, bound_port: Option<u16>) -> Vec<String> {
    advertised_from(listen, bound_port, detect_local_ips, v6_wildcard_takes_v4)
}

fn advertised_from(
    listen: &str,
    bound_port: Option<u16>,
    local_ips: impl FnOnce() -> Vec<IpAddr>,
    v6_takes_v4: impl FnOnce() -> bool,
) -> Vec<String> {
    if listen.is_empty() || listen == "off" {
        return Vec::new();
    }
    let parsed = listen.parse::<SocketAddr>().ok();
    let port = bound_port
        .or_else(|| parsed.map(|addr| addr.port()))
        .or_else(|| listen.rsplit_once(':').and_then(|(_, p)| p.parse().ok()))
        .unwrap_or(0);
    if port == 0 {
        return Vec::new();
    }
    let Some(addr) = parsed else {
        return listen.rsplit_once(':').map(|(host, _)| format!("{host}:{port}")).into_iter().collect();
    };
    if !addr.ip().is_unspecified() {
        return vec![format_host_port(addr.ip(), port)];
    }
    let v4 = addr.is_ipv4() || v6_takes_v4();
    let taken = |ip: &IpAddr| if ip.is_ipv4() { v4 } else { addr.is_ipv6() };
    local_ips().into_iter().filter(taken).map(|ip| format_host_port(ip, port)).collect()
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
        libc::getsockopt(socket.as_raw_fd(), libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, (&raw mut only).cast(), &raw mut len)
    };
    read != 0 || only == 0
}

/// Whether a listener on the IPv6 wildcard takes IPv4 connections as well:
/// one that the standard library opens there, close-on-exec as all of its
/// sockets are, is asked what it does.
#[cfg(unix)]
fn v6_wildcard_takes_v4() -> bool {
    std::net::TcpListener::bind((std::net::Ipv6Addr::UNSPECIFIED, 0)).is_ok_and(|probe| takes_v4(&probe))
}

/// A Windows socket takes IPv6 connections only, unless it is told otherwise.
#[cfg(not(unix))]
fn v6_wildcard_takes_v4() -> bool {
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
        #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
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
    let sock = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, LAN_DISCOVERY_PORT)))?;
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

    #[test]
    fn advertised_addrs_keeps_loopback_isolated_and_expands_wildcard() {
        assert_eq!(
            advertised_addrs("127.0.0.1:0", Some(54321)),
            vec!["127.0.0.1:54321".to_string()]
        );
        assert!(advertised_addrs("off", Some(7447)).is_empty());
        assert!(advertised_addrs("", Some(7447)).is_empty());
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
            std::os::unix::fs::symlink(format!("../{name}"), dir.0.join(upper).join(format!("lower_{name}"))).unwrap()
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
        let told = |listen: &str| advertised_from(listen, None, || usable_ips(&sysfs.0, &interfaces(), primary), || true);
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

    /// Each form `mesh.listen` takes, on a machine with a LAN address, a
    /// Tailscale address and a ULA.
    #[test]
    fn peers_are_told_only_where_the_listener_takes_connections() {
        let local = || ["192.168.50.5", "100.86.59.51", "fd12:3456:789a::5"].map(|ip| ip.parse().unwrap()).to_vec();
        let told = |listen: &str, bound: Option<u16>, v6_takes_v4: bool| {
            advertised_from(listen, bound, local, || v6_takes_v4)
        };
        // One address: that one alone, at the port the listener has.
        for named in ["192.168.50.5:7447", "10.9.9.9:7447", "127.0.0.1:7447", "[fd12:3456:789a::5]:7447", "[::1]:7447"] {
            assert_eq!(told(named, None, true), [named]);
        }
        assert_eq!(told("192.168.50.5:0", Some(40123), true), ["192.168.50.5:40123"]);
        // The IPv4 wildcard takes IPv4 connections and no others.
        let v4 = ["192.168.50.5:7447", "100.86.59.51:7447"];
        assert_eq!(told("0.0.0.0:7447", None, true), v4);
        assert_eq!(told("0.0.0.0:7447", None, false), v4);
        // The IPv6 wildcard takes IPv4 ones too where the system lets it.
        assert_eq!(told("[::]:7447", None, true), ["192.168.50.5:7447", "100.86.59.51:7447", "[fd12:3456:789a::5]:7447"]);
        assert_eq!(told("[::]:7447", None, false), ["[fd12:3456:789a::5]:7447"]);
        assert_eq!(told("[::]:0", Some(40123), false), ["[fd12:3456:789a::5]:40123"]);
        // A name is told as it is written: every peer resolves it itself.
        assert_eq!(told("castle.local:7447", None, true), ["castle.local:7447"]);
        assert_eq!(told("castle.local:0", Some(40123), true), ["castle.local:40123"]);
        // No listener, or no port yet.
        for listen in ["", "off", "0.0.0.0:0", "192.168.50.5:0", "castle.local"] {
            assert!(told(listen, None, true).is_empty(), "{listen}");
        }
    }

    /// The daemon leaves it to the system whether its listener on the IPv6
    /// wildcard takes IPv4 connections, and tells its peers what the system
    /// then does.
    #[cfg(unix)]
    #[test]
    fn the_ipv6_wildcard_is_told_as_the_system_binds_it() {
        // A machine without IPv6 has no such listener.
        let Ok(listener) = std::net::TcpListener::bind("[::]:0") else {
            return;
        };
        let over_v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, listener.local_addr().unwrap().port()));
        let taken = std::net::TcpStream::connect_timeout(&over_v4, std::time::Duration::from_secs(5)).is_ok();
        assert_eq!(v6_wildcard_takes_v4(), taken);
    }

    #[test]
    fn without_sysfs_container_and_vm_interfaces_are_told_by_name() {
        let nowhere = Path::new("/nonexistent/sys/class/net");
        let dropped = ["docker0", "br-82573706527d", "veth49d4efc", "cni0", "podman0", "virbr0", "bridge100", "vmnet8", "vnic0"];
        let kept = ["en0", "bridge0", "utun3", "tailscale0", "wg0", "eth0", "br0"];
        for name in dropped {
            assert!(container_interface(nowhere, name), "{name}");
        }
        for name in kept {
            assert!(!container_interface(nowhere, name), "{name}");
        }
        let lan: IpAddr = "192.168.1.20".parse().unwrap();
        let interfaces = [("en0".to_string(), lan), ("bridge100".to_string(), "192.168.64.1".parse().unwrap())];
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
        for addr in ["198.17.255.1:7447", "198.20.0.1:7447", "192.168.50.5:7447", "100.86.59.51:7447", "[fd7a:115c:a1e0::1]:7447", "castle.local:7447"] {
            assert!(usable_by_peers(addr), "{addr}");
        }
    }
}
