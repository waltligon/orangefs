use crate::authz::{Action, Identity};
use crate::state::{parse_record_key, KekVersion, Service};
use ofs_key_proto::*;
use std::sync::Arc;
use zeroize::Zeroize;

pub struct Reply {
    pub status: Status,
    pub payload: Vec<u8>,
}

impl Reply {
    fn err(status: Status) -> Self {
        Self {
            status,
            payload: Vec::new(),
        }
    }
    fn ok(payload: Vec<u8>) -> Self {
        Self {
            status: Status::Ok,
            payload,
        }
    }
}

pub fn handle(svc: &Service, id: &Identity, op: Op, payload: &[u8]) -> Reply {
    if svc.revocation.is_revoked(id) {
        let _ = svc.audit.emit(&id.cn, "revoked", 0, "-", "deny");
        return Reply::err(Status::Revoked);
    }
    if !matches!(op, Op::Health | Op::ReplicaPrepare | Op::ReplicaCommit | Op::ReplicaFetch | Op::ReplicaRepair)
        && !svc.allow_rate(&id.cn)
    {
        let _ = svc.audit.emit(&id.cn, "rate", 0, "-", "deny");
        return Reply::err(Status::RateLimited);
    }
    match op {
        Op::Health => Reply::ok(b"ok".to_vec()),
        Op::CreateDek => create_one(svc, id, payload),
        Op::Unwrap => unwrap_one(svc, id, payload),
        Op::BatchCreate => batch_create(svc, id, payload),
        Op::BatchUnwrap => batch_unwrap(svc, id, payload),
        Op::Rewrap => rewrap(svc, id, payload),
        Op::Rotate => rotate(svc, id, payload),
        Op::Export => export(svc, id, payload),
        Op::Restore => restore(svc, id, payload),
        Op::ReplicaPrepare => replica_prepare(svc, id, payload),
        Op::ReplicaCommit => replica_commit(svc, id, payload),
        Op::ReplicaFetch => replica_fetch(svc, id, payload),
        Op::ReplicaRepair => replica_repair(svc, id),
        Op::PurgeIdentity => Reply::err(Status::BadRequest),
    }
}

fn audit_or_fail(svc: &Service, id: &Identity, op: &str, fs: u32, kek: &str, result: &str) -> Option<Reply> {
    if svc.audit.emit(&id.cn, op, fs, kek, result) {
        None
    } else {
        Some(Reply::err(Status::AuditBackpressure))
    }
}

fn parse_create(payload: &[u8]) -> Result<(u32, [u8; 16], &str), Status> {
    let mut c = Cursor::new(payload);
    let fs = c.u32().map_err(|_| Status::BadRequest)?;
    let oid = c.oid().map_err(|_| Status::BadRequest)?;
    let kek = c.kek_id().map_err(|_| Status::BadRequest)?;
    if c.rest() != 0 {
        return Err(Status::BadRequest);
    }
    Ok((fs, oid, kek))
}

fn create_one(svc: &Service, id: &Identity, payload: &[u8]) -> Reply {
    let (fs, oid, kek_id) = match parse_create(payload) {
        Ok(v) => v,
        Err(s) => return Reply::err(s),
    };
    if !svc.authz.allow(id, fs, kek_id, Action::Write) {
        let _ = audit_or_fail(svc, id, "create", fs, kek_id, "deny");
        return Reply::err(Status::Denied);
    }
    let Some(cur) = svc.current_kek(fs, kek_id) else {
        return Reply::err(Status::NotFound);
    };
    let mut dek = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut dek);
    let wrapped = match wrap_dek(&cur.kek, &dek, fs, &oid, kek_id, cur.version) {
        Ok(w) => w,
        Err(_) => {
            dek.zeroize();
            return Reply::err(Status::Crypto);
        }
    };
    if let Some(r) = audit_or_fail(svc, id, "create", fs, kek_id, "ok") {
        dek.zeroize();
        return r;
    }
    let mut out = Vec::with_capacity(4 + 32 + 1 + WRAP_KS_LEN);
    out.extend_from_slice(&cur.version.to_le_bytes());
    out.extend_from_slice(&dek);
    out.push(WRAP_KS_LEN as u8);
    out.extend_from_slice(&wrapped);
    dek.zeroize();
    Reply::ok(out)
}

fn parse_unwrap(payload: &[u8]) -> Result<(u32, [u8; 16], &str, u32, &[u8]), Status> {
    let mut c = Cursor::new(payload);
    let fs = c.u32().map_err(|_| Status::BadRequest)?;
    let oid = c.oid().map_err(|_| Status::BadRequest)?;
    let kek = c.kek_id().map_err(|_| Status::BadRequest)?;
    let ver = c.u32().map_err(|_| Status::BadRequest)?;
    let n = c.u8().map_err(|_| Status::BadRequest)? as usize;
    let wrapped = c.take(n).map_err(|_| Status::BadRequest)?;
    if c.rest() != 0 {
        return Err(Status::BadRequest);
    }
    Ok((fs, oid, kek, ver, wrapped))
}

fn unwrap_one(svc: &Service, id: &Identity, payload: &[u8]) -> Reply {
    let (fs, oid, kek_id, ver, wrapped) = match parse_unwrap(payload) {
        Ok(v) => v,
        Err(s) => return Reply::err(s),
    };
    if !svc.authz.allow(id, fs, kek_id, Action::Read) {
        let _ = audit_or_fail(svc, id, "unwrap", fs, kek_id, "deny");
        return Reply::err(Status::Denied);
    }
    let Some(kek) = svc.kek_at(fs, kek_id, ver) else {
        return Reply::err(Status::NotFound);
    };
    match unwrap_dek(&kek, wrapped, fs, &oid, kek_id, ver) {
        Ok(mut dek) => {
            if let Some(r) = audit_or_fail(svc, id, "unwrap", fs, kek_id, "ok") {
                dek.zeroize();
                return r;
            }
            let out = dek.to_vec();
            dek.zeroize();
            svc.unwraps.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Reply::ok(out)
        }
        Err(_) => {
            let _ = audit_or_fail(svc, id, "unwrap", fs, kek_id, "crypto");
            Reply::err(Status::Crypto)
        }
    }
}

fn batch_create(svc: &Service, id: &Identity, payload: &[u8]) -> Reply {
    let mut c = Cursor::new(payload);
    let n = match c.u16() {
        Ok(n) if n > 0 && n <= 256 => n,
        _ => return Reply::err(Status::BadRequest),
    };
    let mut out = Vec::new();
    out.extend_from_slice(&n.to_le_bytes());
    for _ in 0..n {
        let fs = match c.u32() {
            Ok(v) => v,
            Err(_) => return Reply::err(Status::BadRequest),
        };
        let oid = match c.oid() {
            Ok(v) => v,
            Err(_) => return Reply::err(Status::BadRequest),
        };
        let kek_id = match c.kek_id() {
            Ok(v) => v,
            Err(_) => return Reply::err(Status::BadRequest),
        };
        let mut item = Vec::new();
        item.extend_from_slice(&fs.to_le_bytes());
        item.extend_from_slice(&oid);
        put_kek_id(&mut item, kek_id);
        let r = create_one(svc, id, &item);
        if r.status != Status::Ok {
            return r;
        }
        out.extend_from_slice(&r.payload);
    }
    Reply::ok(out)
}

fn batch_unwrap(svc: &Service, id: &Identity, payload: &[u8]) -> Reply {
    let mut c = Cursor::new(payload);
    let n = match c.u16() {
        Ok(n) if n > 0 && n <= 256 => n,
        _ => return Reply::err(Status::BadRequest),
    };
    let mut out = Vec::new();
    out.extend_from_slice(&n.to_le_bytes());
    for _ in 0..n {
        // each item is a full unwrap payload; length-prefixed
        let ilen = match c.u16() {
            Ok(v) => v as usize,
            Err(_) => return Reply::err(Status::BadRequest),
        };
        let item = match c.take(ilen) {
            Ok(v) => v,
            Err(_) => return Reply::err(Status::BadRequest),
        };
        let r = unwrap_one(svc, id, item);
        if r.status != Status::Ok {
            return r;
        }
        out.extend_from_slice(&r.payload);
    }
    Reply::ok(out)
}

fn rewrap(svc: &Service, id: &Identity, payload: &[u8]) -> Reply {
    let (fs, oid, kek_id, ver, wrapped) = match parse_unwrap(payload) {
        Ok(v) => v,
        Err(s) => return Reply::err(s),
    };
    if !svc.authz.allow(id, fs, kek_id, Action::Write) {
        return Reply::err(Status::Denied);
    }
    let Some(old) = svc.kek_at(fs, kek_id, ver) else {
        return Reply::err(Status::NotFound);
    };
    let Some(cur) = svc.current_kek(fs, kek_id) else {
        return Reply::err(Status::NotFound);
    };
    let mut dek = match unwrap_dek(&old, wrapped, fs, &oid, kek_id, ver) {
        Ok(d) => d,
        Err(_) => return Reply::err(Status::Crypto),
    };
    let wrapped_new = match wrap_dek(&cur.kek, &dek, fs, &oid, kek_id, cur.version) {
        Ok(w) => w,
        Err(_) => {
            dek.zeroize();
            return Reply::err(Status::Crypto);
        }
    };
    dek.zeroize();
    if let Some(r) = audit_or_fail(svc, id, "rewrap", fs, kek_id, "ok") {
        return r;
    }
    let mut out = Vec::new();
    out.extend_from_slice(&cur.version.to_le_bytes());
    out.push(WRAP_KS_LEN as u8);
    out.extend_from_slice(&wrapped_new);
    Reply::ok(out)
}

fn rotate(svc: &Service, id: &Identity, payload: &[u8]) -> Reply {
    let mut c = Cursor::new(payload);
    let fs = match c.u32() {
        Ok(v) => v,
        Err(_) => return Reply::err(Status::BadRequest),
    };
    let kek_id = match c.kek_id() {
        Ok(v) => v.to_string(),
        Err(_) => return Reply::err(Status::BadRequest),
    };
    if !svc.authz.allow(id, fs, &kek_id, Action::Admin) {
        let _ = audit_or_fail(svc, id, "rotate", fs, &kek_id, "deny");
        return Reply::err(Status::Denied);
    }
    match crate::replica::rotate_key(svc, fs, &kek_id) {
        Ok(ver) => {
            let _ = audit_or_fail(svc, id, "rotate", fs, &kek_id, "ok");
            Reply::ok(ver.to_le_bytes().to_vec())
        }
        Err(e) => {
            tracing::warn!("rotate failed: {e}");
            Reply::err(Status::Unavailable)
        }
    }
}

fn export(svc: &Service, id: &Identity, _payload: &[u8]) -> Reply {
    if !svc.authz.allow(id, 0, "-", Action::Admin) {
        return Reply::err(Status::Denied);
    }
    match crate::replica::export_sealed(svc) {
        Ok(blob) => {
            let _ = audit_or_fail(svc, id, "export", 0, "-", "ok");
            Reply::ok(blob)
        }
        Err(_) => Reply::err(Status::Unavailable),
    }
}

fn restore(svc: &Service, id: &Identity, payload: &[u8]) -> Reply {
    if !svc.authz.allow(id, 0, "-", Action::Admin) {
        return Reply::err(Status::Denied);
    }
    match crate::replica::restore_sealed(svc, payload) {
        Ok(()) => {
            let _ = audit_or_fail(svc, id, "restore", 0, "-", "ok");
            Reply::ok(Vec::new())
        }
        Err(_) => Reply::err(Status::Crypto),
    }
}

fn replica_only(svc: &Service, id: &Identity) -> bool {
    id.cn.starts_with("replica-") || svc.admin_ids.iter().any(|a| a == &id.cn)
}

fn replica_prepare(svc: &Service, id: &Identity, payload: &[u8]) -> Reply {
    if !replica_only(svc, id) {
        return Reply::err(Status::Denied);
    }
    match crate::replica::accept_prepare(svc, payload) {
        Ok(()) => Reply::ok(Vec::new()),
        Err(_) => Reply::err(Status::Conflict),
    }
}

fn replica_commit(svc: &Service, id: &Identity, payload: &[u8]) -> Reply {
    if !replica_only(svc, id) {
        return Reply::err(Status::Denied);
    }
    match crate::replica::accept_commit(svc, payload) {
        Ok(()) => Reply::ok(Vec::new()),
        Err(_) => Reply::err(Status::Conflict),
    }
}

fn replica_fetch(svc: &Service, id: &Identity, payload: &[u8]) -> Reply {
    if !replica_only(svc, id) {
        return Reply::err(Status::Denied);
    }
    let _ = payload;
    match crate::replica::export_sealed(svc) {
        Ok(b) => Reply::ok(b),
        Err(_) => Reply::err(Status::Unavailable),
    }
}

fn replica_repair(svc: &Service, id: &Identity) -> Reply {
    if !replica_only(svc, id) {
        return Reply::err(Status::Denied);
    }
    match svc.load_keys_from_store() {
        Ok(()) => Reply::ok(Vec::new()),
        Err(_) => Reply::err(Status::Unavailable),
    }
}

// silence
#[allow(dead_code)]
fn _u(s: &Arc<Service>, k: KekVersion, p: fn(&[u8]) -> Result<(u32, String, u32), String>) {
    let _ = (s, k, p, parse_record_key);
}
