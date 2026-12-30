//! Caller restriction for the loopback listener.
//!
//! When enabled, a connection is served only if the OS reports that the
//! client socket is owned by root or by the allowed uid. On each RPC call
//! that carries AUTH_SYS credentials, the credential uid must also be root
//! or the allowed uid. AUTH_NULL calls are left to the connection check,
//! because clients use AUTH_NULL for some protocol calls.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOW_UID: AtomicU32 = AtomicU32::new(0);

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
