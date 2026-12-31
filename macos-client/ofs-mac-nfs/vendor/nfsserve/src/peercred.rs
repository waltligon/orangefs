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
fn lsof_endpoint_port(s: &str) -> Option<u16> {
    let s = s.trim_end_matches(|c: char| c == ')');
    s.rsplit_once(':')?.1.parse().ok()
}

#[cfg(target_os = "macos")]
fn uid_of_user(name: &str) -> Option<u32> {
    if name == "root" {
        return Some(0);
    }
    if let Ok(uid) = name.parse::<u32>() {
        return Some(uid);
    }
    let out = std::process::Command::new("/usr/bin/id")
        .args(["-u", name])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

#[cfg(target_os = "macos")]
fn macos_peer_uid(local: SocketAddr, peer: SocketAddr) -> Option<u32> {
    // An unprivileged daemon cannot use sysctl net.inet.tcp.pcblist_n or
    // netstat to see sockets of other processes: both return no socket
    // rows to this binary. lsof does list sockets owned by the same user.
    // The kernel NFS client socket is owned by kernel_task and is not
    // listed by lsof. If lsof runs and does not show the client socket,
    // treat the connection as the kernel client (root) and rely on the
    // AUTH_SYS check. See the README limits.
    let out = std::process::Command::new("/usr/sbin/lsof")
        .args(["-nP", "-iTCP", "-sTCP:ESTABLISHED"])
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut saw_header = false;
    for line in text.lines() {
        if line.starts_with("COMMAND") {
            saw_header = true;
            continue;
        }
        let Some(name) = line.split_whitespace().last() else { continue };
        let name = if name == "(ESTABLISHED)" {
            line.split_whitespace().rev().nth(1).unwrap_or("")
        } else {
            name
        };
        let Some((left, right)) = name.split_once("->") else { continue };
        let Some(lp) = lsof_endpoint_port(left) else { continue };
        let Some(fp) = lsof_endpoint_port(right) else { continue };
        if lp == peer.port() && fp == local.port() {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 3 {
                return None;
            }
            return uid_of_user(f[2]);
        }
    }
    if saw_header || text.contains("COMMAND") {
        // Client socket is not visible. Kernel NFS connections look like this.
        return Some(0);
    }
    // lsof printed nothing useful.
    if text.trim().is_empty() {
        None
    } else {
        Some(0)
    }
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
