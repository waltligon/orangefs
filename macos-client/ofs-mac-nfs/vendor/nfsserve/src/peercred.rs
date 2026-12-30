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
fn macos_pcblist() -> Option<Vec<u8>> {
    let name = std::ffi::CString::new("net.inet.tcp.pcblist_n").ok()?;
    let mut len: usize = 0;
    if unsafe {
        sysctlbyname(
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    len += len / 8 + 4096;
    let mut buf = vec![0u8; len];
    if unsafe {
        sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr() as *mut std::ffi::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    buf.truncate(len);
    Some(buf)
}

#[cfg(target_os = "macos")]
fn macos_peer_uid(local: SocketAddr, peer: SocketAddr) -> Option<u32> {
    const XSO_SOCKET: u32 = 0x001;
    const XSO_INPCB: u32 = 0x010;
    let buf = macos_pcblist()?;
    let rd32 = |o: usize| -> Option<u32> {
        buf.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    };
    let rd16be = |o: usize| -> Option<u16> {
        buf.get(o..o + 2).map(|b| u16::from_be_bytes(b.try_into().unwrap()))
    };
    let mut off = 0usize;
    let mut cur: Option<bool> = None;
    while off + 8 <= buf.len() {
        let len = rd32(off)? as usize;
        let kind = rd32(off + 4)?;
        if len < 8 {
            break;
        }
        if kind == XSO_INPCB {
            // xinpcb_n: inp_fport at 16, inp_lport at 18 (network order).
            let fport = rd16be(off + 16)?;
            let lport = rd16be(off + 18)?;
            cur = Some(lport == peer.port() && fport == local.port());
        } else if kind == XSO_SOCKET {
            if cur == Some(true) {
                // xsocket_n: so_uid at 64.
                return rd32(off + 64);
            }
            cur = None;
        }
        off += (len + 7) & !7;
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
