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
    if svc.revoked_set.load().contains(&id.cn) || svc.revocation.is_revoked(id) {
        let _ = svc.audit.emit(&id.cn, "revoked", 0, "-", "-", "deny");
        return Reply::err(Status::Revoked);
    }
    if !matches!(op, Op::Health | Op::ReplicaPrepare | Op::ReplicaCommit | Op::ReplicaFetch | Op::ReplicaRepair)
        && !svc.allow_rate(&id.cn)
    {
        let _ = svc.audit.emit(&id.cn, "rate", 0, "-", "-", "deny");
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
        // Raft and policy writes are handled on the async connection path.
        Op::SetPolicy | Op::SetRevoked => Reply::err(Status::Unavailable),
        // handled asynchronously in main
        Op::Export => export(svc, id, payload),
        Op::Restore => restore(svc, id, payload),
        Op::ReplicaPrepare => replica_prepare(svc, id, payload),
        Op::ReplicaCommit => replica_commit(svc, id, payload),
        Op::ReplicaFetch => replica_fetch(svc, id, payload),
        Op::ReplicaRepair => replica_repair(svc, id),
        Op::PurgeIdentity => Reply::err(Status::BadRequest),
        Op::RaftRpc | Op::SetPolicy | Op::SetRevoked => Reply::err(Status::BadRequest),
    }
}

fn policy_allows(svc: &Service, id: &Identity, fs: u32, kek: &str, action: Action) -> bool {
    let text = svc.policy_text.load();
    if text.trim().is_empty() {
        return svc.authz.allow(id, fs, kek, action);
    }
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        let mut p = line.split_whitespace();
        let Some(fs_s) = p.next() else { continue };
        let Some(k) = p.next() else { continue };
        if fs_s.parse::<u32>().ok() != Some(fs) || k != kek { continue; }
        let mut readers = Vec::new();
        let mut writers = Vec::new();
        for f in p {
            if let Some(r) = f.strip_prefix("readers=") {
                readers.extend(r.split(',').filter_map(|g| g.parse::<u32>().ok()));
            } else if let Some(w) = f.strip_prefix("writers=") {
                writers.extend(w.split(',').filter_map(|g| g.parse::<u32>().ok()));
            }
        }
        let writer = id.groups.iter().any(|g| writers.contains(g));
        return match action {
            Action::Write => writer,
            Action::Read => writer || id.groups.iter().any(|g| readers.contains(g)),
            Action::Admin => false,
        };
    }
    false
}

fn audit_or_fail(svc: &Service, id: &Identity, op: &str, fs: u32, kek: &str, result: &str) -> Option<Reply> {
    if svc.audit.emit(&id.cn, op, fs, kek, "-", result) {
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
    // cs and ps follow; they are bound into the wrap AAD
    let _cs = c.u32().map_err(|_| Status::BadRequest)?;
    let _alg = c.u8().map_err(|_| Status::BadRequest)?;
    if c.rest() != 0 {
        return Err(Status::BadRequest);
    }
    Ok((fs, oid, kek))
}

fn parse_sizes(payload: &[u8]) -> (u32, u8) {
    let mut c = Cursor::new(payload);
    let _ = c.u32();
    let _ = c.oid();
    let _ = c.kek_id();
    let cs = c.u32().unwrap_or(0);
    let alg = c.u8().unwrap_or(1);
    (cs, alg)
}

fn create_one(svc: &Service, id: &Identity, payload: &[u8]) -> Reply {
    let (fs, oid, kek_id) = match parse_create(payload) {
        Ok(v) => v,
        Err(s) => return Reply::err(s),
    };
    if !policy_allows(svc, id, fs, kek_id, Action::Write) {
        let _ = audit_or_fail(svc, id, "create", fs, kek_id, "deny");
        return Reply::err(Status::Denied);
    }
    let Some(cur) = svc.current_kek(fs, kek_id) else {
        return Reply::err(Status::NotFound);
    };
    let mut dek = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut dek);
    let (cs, alg) = parse_sizes(payload);
    let wrapped = match wrap_dek(&cur.kek, &dek, fs, &oid, kek_id, cur.version, cs, alg) {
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

fn parse_unwrap(payload: &[u8]) -> Result<(u32, [u8; 16], &str, u32, &[u8], u32, u8), Status> {
    let mut c = Cursor::new(payload);
    let fs = c.u32().map_err(|_| Status::BadRequest)?;
    let oid = c.oid().map_err(|_| Status::BadRequest)?;
    let kek = c.kek_id().map_err(|_| Status::BadRequest)?;
    let ver = c.u32().map_err(|_| Status::BadRequest)?;
    let n = c.u8().map_err(|_| Status::BadRequest)? as usize;
    let wrapped = c.take(n).map_err(|_| Status::BadRequest)?;
    let cs = c.u32().map_err(|_| Status::BadRequest)?;
    let alg = c.u8().map_err(|_| Status::BadRequest)?;
    if c.rest() != 0 {
        return Err(Status::BadRequest);
    }
    Ok((fs, oid, kek, ver, wrapped, cs, alg))
}

fn unwrap_one(svc: &Service, id: &Identity, payload: &[u8]) -> Reply {
    unwrap_one_ex(svc, id, payload, true)
}

fn unwrap_one_ex(svc: &Service, id: &Identity, payload: &[u8], audit: bool) -> Reply {
    let (fs, oid, kek_id, ver, wrapped, cs, alg) = match parse_unwrap(payload) {
        Ok(v) => v,
        Err(s) => return Reply::err(s),
    };
    if !policy_allows(svc, id, fs, kek_id, Action::Read) {
        let _ = audit_or_fail(svc, id, "unwrap", fs, kek_id, "deny");
        return Reply::err(Status::Denied);
    }
    let Some(kek) = svc.kek_at(fs, kek_id, ver) else {
        return Reply::err(Status::NotFound);
    };
    match unwrap_dek(&kek, wrapped, fs, &oid, kek_id, ver, cs, alg) {
        Ok(mut dek) => {
            if audit {
                if let Some(r) = audit_or_fail(svc, id, "unwrap", fs, kek_id, "ok") {
                    dek.zeroize();
                    return r;
                }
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
        let r = unwrap_one_ex(svc, id, item, false);
        if r.status != Status::Ok {
            return r;
        }
        out.extend_from_slice(&r.payload);
    }
    // One audit record for the batch, written before the response.
    if !svc.audit.emit(&id.cn, "batch-unwrap", 0, "-", &format!("n={n}"), "ok") {
        return Reply::err(Status::AuditBackpressure);
    }
    Reply::ok(out)
}

fn rewrap(svc: &Service, id: &Identity, payload: &[u8]) -> Reply {
    let (fs, oid, kek_id, ver, wrapped, cs, alg) = match parse_unwrap(payload) {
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
    let mut dek = match unwrap_dek(&old, wrapped, fs, &oid, kek_id, ver, cs, alg) {
        Ok(d) => d,
        Err(_) => return Reply::err(Status::Crypto),
    };
    let wrapped_new = match wrap_dek(&cur.kek, &dek, fs, &oid, kek_id, cur.version, cs, alg) {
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

pub fn rotate_prepare(svc: &Service, id: &Identity, payload: &[u8]) -> Result<(u32, String, u32, Vec<u8>), Status> {
    let mut c = Cursor::new(payload);
    let fs = c.u32().map_err(|_| Status::BadRequest)?;
    let kek_id = c.kek_id().map_err(|_| Status::BadRequest)?.to_string();
    if !svc.admin_pins.iter().any(|p| p == &hex::encode(id.fingerprint))
        && !svc.admin_ids.iter().any(|a| a == &id.cn)
    {
        return Err(Status::Denied);
    }
    let next = svc.current_kek(fs, &kek_id).map(|k| k.version + 1).unwrap_or(1);
    let mut kek = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut kek);
    let sealed = seal_record(&svc.root, KIND_KEK, fs, &kek_id, next, &kek).map_err(|_| Status::Crypto)?;
    kek.iter_mut().for_each(|b| *b = 0);
    Ok((fs, kek_id, next, sealed))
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
