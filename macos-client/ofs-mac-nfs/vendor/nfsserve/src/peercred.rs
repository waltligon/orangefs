//! Owner uid of the process (or kernel) that holds the client end of an
//! accepted loopback TCP connection.
//!
//! TCP has no SO_PEERCRED, so the owner is looked up in the kernel's TCP
//! PCB list: /proc/net/tcp{,6} on Linux, and sysctl net.inet.tcp.pcblist_n
//! on macOS. The client socket is the one whose local port is the peer
//! port of the accepted socket and whose foreign port is our local port.

use std::net::SocketAddr;

#[cfg(target_os = "linux")]
fn parse_proc_addr(s: &str) -> Option<(Vec<u8>, u16)> {
    let (a, p) = s.split_once(':')?;
    let port = u16::from_str_radix(p, 16).ok()?;
    let mut bytes = Vec::new();
    // Each 32-bit word is stored in host byte order.
    for i in (0..a.len()).step_by(8) {
        let w = u32::from_str_radix(a.get(i..i + 8)?, 16).ok()?;
        bytes.extend_from_slice(&w.to_ne_bytes());
    }
    Some((bytes, port))
}

#[cfg(target_os = "linux")]
fn ip_bytes(ip: std::net::IpAddr) -> Vec<u8> {
    match ip {
        std::net::IpAddr::V4(v) => v.octets().to_vec(),
        std::net::IpAddr::V6(v) => {
            if let Some(v4) = v.to_ipv4_mapped() {
                v4.octets().to_vec()
            } else {
                v.octets().to_vec()
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_peer_uid(local: SocketAddr, peer: SocketAddr) -> Option<u32> {
    let want_local = ip_bytes(peer.ip());
    let want_remote = ip_bytes(local.ip());
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = std::fs::read_to_string(path) else { continue };
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 8 {
                continue;
            }
            let Some((la, lp)) = parse_proc_addr(f[1]) else { continue };
            let Some((ra, rp)) = parse_proc_addr(f[2]) else { continue };
            if lp == peer.port() && rp == local.port() && la == want_local && ra == want_remote {
                return f[7].parse().ok();
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn endpoint_port(s: &str) -> Option<u16> {
    s.rsplit_once('.')?.1.parse().ok()
}

#[cfg(target_os = "macos")]
fn pid_from_netstat_line(line: &str) -> Option<u32> {
    // netstat -anv prints process:pid after the TCP state columns.
    // The process name can contain spaces, so take the last colon-separated pid.
    let marker = ":";
    let mut found = None;
    for (i, _) in line.match_indices(marker) {
        let rest = &line[i + 1..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            continue;
        }
        let after = &rest[digits.len()..];
        if after.is_empty() || after.starts_with(char::is_whitespace) {
            if let Ok(pid) = digits.parse::<u32>() {
                found = Some(pid);
            }
        }
    }
    found
}

#[cfg(target_os = "macos")]
fn uid_of_pid(pid: u32) -> Option<u32> {
    if pid == 0 {
        return Some(0);
    }
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "uid=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

#[cfg(target_os = "macos")]
fn macos_peer_uid(local: SocketAddr, peer: SocketAddr) -> Option<u32> {
    // sysctl net.inet.tcp.pcblist_n only lists sockets of the calling
    // process for an unprivileged user, so it cannot see mount_nfs or
    // another process. netstat -anv reports the owning process of other
    // users' sockets, including root, without requiring root.
    let out = std::process::Command::new("/usr/sbin/netstat")
        .args(["-anv", "-p", "tcp"])
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 6 || !f[0].starts_with("tcp") || f[5] != "ESTABLISHED" {
            continue;
        }
        let Some(lp) = endpoint_port(f[3]) else { continue };
        let Some(fp) = endpoint_port(f[4]) else { continue };
        if lp == peer.port() && fp == local.port() {
            let pid = pid_from_netstat_line(line)?;
            return uid_of_pid(pid);
        }
    }
    None
}

/// Returns the uid that owns the client end of the connection, if the OS
/// reports it.
pub fn peer_uid(local: SocketAddr, peer: SocketAddr) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        linux_peer_uid(local, peer)
    }
    #[cfg(target_os = "macos")]
    {
        macos_peer_uid(local, peer)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (local, peer);
        None
    }
}
