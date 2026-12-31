//! Peer credential identification for loopback TCP and Unix domain sockets.
//!
//! On Unix domain sockets, the kernel directly authenticates the connecting
//! process's effective UID (`getpeereid` on macOS, `SO_PEERCRED` on Linux).
//!
//! On loopback TCP:
//! - Linux reads `/proc/net/tcp` and `/proc/net/tcp6`.
//! - macOS first queries `sysctl net.inet.tcp.pcblist_n` (which returns all
//!   sockets when running as root), then falls back to `lsof` to positively
//!   identify sockets owned by the daemon's own user.  If the client socket
//!   is NOT visible to `lsof`:
//!     * `peer.port() < 1024` (reserved port): only root / kernel_task can
//!       bind < 1024 on macOS, so this is accepted as uid 0.
//!     * `peer.port() >= 1024`: FAIL CLOSED (`None`) unless a per-session
//!       128-bit mount capability token is active (`caller::has_mount_token()`),
//!       which prevents unauthorized local users from mounting or guessing
//!       random-generation filehandles even when `mount_nfs -o noresvport` is
//!       used unprivileged.

use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::io::RawFd;

#[cfg(target_os = "linux")]
pub fn unix_peer_uid(fd: RawFd) -> Option<u32> {
    #[repr(C)]
    struct UCred {
        pid: i32,
        uid: u32,
        gid: u32,
    }
    const SOL_SOCKET: i32 = 1;
    const SO_PEERCRED: i32 = 17;
    extern "C" {
        fn getsockopt(
            sockfd: i32,
            level: i32,
            optname: i32,
            optval: *mut std::ffi::c_void,
            optlen: *mut u32,
        ) -> i32;
    }
    let mut cred = UCred { pid: 0, uid: u32::MAX, gid: u32::MAX };
    let mut len = std::mem::size_of::<UCred>() as u32;
    let rc = unsafe {
        getsockopt(
            fd,
            SOL_SOCKET,
            SO_PEERCRED,
            (&mut cred as *mut UCred).cast(),
            &mut len,
        )
    };
    if rc == 0 && len as usize == std::mem::size_of::<UCred>() {
        Some(cred.uid)
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
pub fn unix_peer_uid(fd: RawFd) -> Option<u32> {
    extern "C" {
        fn getpeereid(fildes: std::ffi::c_int, euid: *mut u32, egid: *mut u32) -> std::ffi::c_int;
    }
    let mut euid: u32 = u32::MAX;
    let mut egid: u32 = u32::MAX;
    let rc = unsafe { getpeereid(fd, &mut euid, &mut egid) };
    if rc == 0 {
        Some(euid)
    } else {
        None
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub fn unix_peer_uid(_fd: RawFd) -> Option<u32> {
    None
}

#[cfg(target_os = "linux")]
fn parse_proc_addr(s: &str) -> Option<(Vec<u8>, u16)> {
    let (a, p) = s.split_once(':')?;
    let port = u16::from_str_radix(p, 16).ok()?;
    let mut bytes = Vec::new();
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
extern "C" {
    fn sysctlbyname(
        name: *const std::ffi::c_char,
        oldp: *mut std::ffi::c_void,
        oldlenp: *mut usize,
        newp: *mut std::ffi::c_void,
        newlen: usize,
    ) -> std::ffi::c_int;
}

#[cfg(target_os = "macos")]
fn macos_pcblist_uid(local: SocketAddr, peer: SocketAddr) -> Option<u32> {
    const XSO_SOCKET: u32 = 0x001;
    const XSO_INPCB: u32 = 0x010;
    let name = std::ffi::CString::new("net.inet.tcp.pcblist_n").ok()?;
    let mut len: usize = 0;
    if unsafe { sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) } != 0 {
        return None;
    }
    len += len / 8 + 4096;
    let mut buf = vec![0u8; len];
    if unsafe { sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) } != 0 {
        return None;
    }
    buf.truncate(len);
    let rd32 = |o: usize| -> Option<u32> {
        buf.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    };
    let rd16be = |o: usize| -> Option<u16> {
        buf.get(o..o + 2).map(|b| u16::from_be_bytes(b.try_into().unwrap()))
    };
    let mut off = 0usize;
    let mut cur: Option<bool> = None;
    while off + 8 <= buf.len() {
        let rlen = rd32(off)? as usize;
        let kind = rd32(off + 4)?;
        if rlen < 8 {
            break;
        }
        if kind == XSO_INPCB {
            let fport = rd16be(off + 16)?;
            let lport = rd16be(off + 18)?;
            cur = Some(lport == peer.port() && fport == local.port());
        } else if kind == XSO_SOCKET {
            if cur == Some(true) {
                return rd32(off + 64);
            }
            cur = None;
        }
        off += (rlen + 7) & !7;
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
    let out = std::process::Command::new("/usr/bin/id").args(["-u", name]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

#[cfg(target_os = "macos")]
fn macos_peer_uid(local: SocketAddr, peer: SocketAddr) -> Option<u32> {
    // 1. If running with privileges (e.g. LaunchDaemon as root), pcblist_n
    //    returns the exact owner uid for every local TCP socket.
    if let Some(uid) = macos_pcblist_uid(local, peer) {
        return Some(uid);
    }
    // 2. Otherwise query lsof for sockets visible to our user.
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
    // 3. Socket not visible to lsof.
    //    - A reserved source port (< 1024) can ONLY be bound by root / kernel_task.
    if peer.port() < 1024 {
        return Some(0);
    }
    //    - An unprivileged source port (>= 1024) that lsof cannot see may belong
    //      to another local user OR to an unprivileged mount_nfs -o noresvport.
    //      Accept as kernel client ONLY when a 128-bit secret mount_token is
    //      active (blocking unauthorized local users from mounting or guessing
    //      random-generation filehandles). Otherwise fail closed!
    if saw_header && crate::caller::has_mount_token() {
        return Some(0);
    }
    None
}

/// Returns the uid that owns the client end of the loopback TCP connection,
/// if the OS reports it (or kernel/root when verified by reserved port).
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
