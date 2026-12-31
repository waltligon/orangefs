//! Caller restriction for loopback TCP and Unix domain socket listeners.
//!
//! When enabled, a connection is served only if the OS reports that the
//! client socket is owned by root or by the allowed uid.  On Unix domain
//! sockets, peer identity comes directly from the kernel (getpeereid on
//! macOS, SO_PEERCRED on Linux) and cannot be forged.  On each RPC call
//! carrying AUTH_SYS credentials, a non-root peer must present its own
//! verified uid (preventing AUTH_SYS uid=0 forgery).
//!
//! When a per-session mount capability token is configured, MOUNTPROC3_MNT
//! requires the export path to start with `/<token>` (constant-time match)
//! and MOUNTPROC3_EXPORT hides exports from unauthenticated enumeration.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::RwLock;

static ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOW_UID: AtomicU32 = AtomicU32::new(0);
static MOUNT_TOKEN: RwLock<Option<String>> = RwLock::new(None);

pub fn set_allowed_uid(uid: u32) {
    ALLOW_UID.store(uid, Ordering::SeqCst);
    ENABLED.store(true, Ordering::SeqCst);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::SeqCst)
}

pub fn uid_allowed(uid: u32) -> bool {
    uid == 0 || uid == ALLOW_UID.load(Ordering::SeqCst)
}

pub fn set_mount_token(token: Option<String>) {
    let mut g = MOUNT_TOKEN.write().unwrap();
    *g = token.filter(|t| !t.is_empty());
}

pub fn has_mount_token() -> bool {
    MOUNT_TOKEN.read().unwrap().is_some()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Strip the required `/<token>` prefix from a MOUNTPROC3_MNT path when a
/// mount token is active.  Returns `Some(remainder)` (starting with `/` or
/// empty) on match, or `None` if the token is missing or wrong.
pub fn check_and_strip_mount_token(requested: &str) -> Option<String> {
    let g = MOUNT_TOKEN.read().unwrap();
    let Some(tok) = g.as_ref() else {
        return Some(requested.to_string());
    };
    let trimmed = requested.strip_prefix('/')?;
    let (head, rest) = match trimmed.split_once('/') {
        Some((h, r)) => (h, r),
        None => (trimmed, ""),
    };
    if !ct_eq(head.as_bytes(), tok.as_bytes()) {
        return None;
    }
    if rest.is_empty() {
        Some("/".to_string())
    } else {
        Some(format!("/{rest}"))
    }
}

/// Connection-level decision. Unknown owner is refused.
pub fn connection_allowed(peer_uid: Option<u32>) -> bool {
    if !enabled() {
        return true;
    }
    match peer_uid {
        Some(u) => uid_allowed(u),
        None => false,
    }
}

/// Per-RPC AUTH_SYS check.
///
/// When the connection's peer uid is a known non-zero user, AUTH_SYS MUST
/// match that exact uid so a userspace client cannot forge uid=0.  When the
/// peer is root/kernel (uid 0), AUTH_SYS must be 0 or `ALLOW_UID`.
pub fn auth_uid_allowed(peer_uid: Option<u32>, auth_uid: u32) -> bool {
    if !enabled() {
        return true;
    }
    match peer_uid {
        Some(0) => uid_allowed(auth_uid),
        Some(p) => uid_allowed(p) && auth_uid == p,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_root_peer_cannot_forge_root_auth_sys() {
        set_allowed_uid(501);
        assert!(auth_uid_allowed(Some(501), 501));
        assert!(!auth_uid_allowed(Some(501), 0));
        assert!(!auth_uid_allowed(Some(501), 502));
        assert!(auth_uid_allowed(Some(0), 501));
        assert!(auth_uid_allowed(Some(0), 0));
        assert!(!auth_uid_allowed(Some(0), 502));
        assert!(!auth_uid_allowed(None, 501));
    }

    #[test]
    fn mount_token_enforced_constant_time() {
        set_mount_token(Some("deadbeef01234567".into()));
        assert_eq!(check_and_strip_mount_token("/deadbeef01234567/fs1").as_deref(), Some("/fs1"));
        assert_eq!(check_and_strip_mount_token("/deadbeef01234567").as_deref(), Some("/"));
        assert_eq!(check_and_strip_mount_token("/fs1"), None);
        assert_eq!(check_and_strip_mount_token("/deadbeef01234568/fs1"), None);
        set_mount_token(None);
        assert_eq!(check_and_strip_mount_token("/fs1").as_deref(), Some("/fs1"));
    }
}
