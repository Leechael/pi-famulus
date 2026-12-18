use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

pub const LAN_DISCOVERY_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 74, 47);
pub const LAN_DISCOVERY_PORT: u16 = 7447;
const BEACON_MAX_BYTES: usize = 256;

pub fn lan_discovery_disabled_by_env() -> bool {
    std::env::var_os("PI_FAMULUS_NO_LAN_DISCOVERY").is_some()
        || std::env::var_os("PI_FAMULUS_TEST_CLOCK").is_some()
}

fn is_usable_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_unspecified() && !v4.is_link_local() && !v4.is_multicast(),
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

#[cfg(unix)]
fn interface_ips() -> Vec<IpAddr> {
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
        if up && !loopback && !ifa.ifa_addr.is_null() {
            let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
            if family == libc::AF_INET {
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                let ip = IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
                if is_usable_ip(ip) {
                    out.push(ip);
                }
            } else if family == libc::AF_INET6 {
                let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
                let ip = IpAddr::V6(std::net::Ipv6Addr::from(sin6.sin6_addr.s6_addr));
                if is_usable_ip(ip) {
                    out.push(ip);
                }
            }
        }
        cur = ifa.ifa_next;
    }
    unsafe { libc::freeifaddrs(ifap) };
    out
}

#[cfg(not(unix))]
fn interface_ips() -> Vec<IpAddr> {
    Vec::new()
}

pub fn detect_local_ips() -> Vec<IpAddr> {
    let primary = route_probe_ip();
    let mut raw = interface_ips();
    if let Some(ip) = primary {
        raw.push(ip);
    }
    let mut seen = HashSet::new();
    raw.retain(|ip| seen.insert(*ip));
    raw.sort_by_key(|ip| {
        let is_primary = Some(*ip) == primary;
        let tier = match ip {
            IpAddr::V4(v4) if is_primary => 0,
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

pub fn format_host_port(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("{v4}:{port}"),
        IpAddr::V6(v6) => format!("[{v6}]:{port}"),
    }
}

pub fn advertised_addrs(listen: &str, bound_port: Option<u16>) -> Vec<String> {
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
    let mut out = Vec::new();
    if let Some(addr) = parsed {
        if addr.ip().is_loopback() {
            out.push(format_host_port(addr.ip(), port));
            return out;
        }
        if !addr.ip().is_unspecified() {
            out.push(format_host_port(addr.ip(), port));
        }
    } else if let Some((host, _)) = listen.rsplit_once(':') {
        out.push(format!("{host}:{port}"));
    }
    for ip in detect_local_ips() {
        let candidate = format_host_port(ip, port);
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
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
}
