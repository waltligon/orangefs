use crate::audit::AuditRec;
use crate::authz::{Action, Identity, KeyPolicy};
use crate::state::Service;
use ofs_key_proto::*;
use zeroize::Zeroize;

pub struct Reply {
    pub status: Status,
    pub payload: Vec<u8>,
}

impl Reply {
    pub fn err(status: Status) -> Self {
        Self {
            status,
            payload: Vec::new(),
        }
    }
    pub fn ok(payload: Vec<u8>) -> Self {
        Self {
            status: Status::Ok,
            payload,
        }
    }
}

pub struct ReqCtx<'a> {
    pub id: &'a Identity,
    pub req_id: u32,
    pub fp_hex: &'a str,
}

pub async fn handle(svc: &Service, ctx: &ReqCtx<'_>, op: Op, payload: &[u8]) -> Reply {
    let id = ctx.id;
    if svc.revoked_set.load().contains(&id.cn) || svc.revocation.is_revoked(id) {
        let _ = audit(svc, ctx, "revoked", 0, "-", "-", "deny").await;
        return Reply::err(Status::Revoked);
    }
    let items = match op {
        Op::BatchCreate | Op::BatchUnwrap => payload
            .get(0..2)
            .map(|b| u16::from_le_bytes(b.try_into().unwrap()) as f64)
            .unwrap_or(1.0),
        _ => 1.0,
    };
    if !matches!(op, Op::Health) && !svc.allow_rate_n(&id.cn, items.max(1.0)) {
        let _ = audit(svc, ctx, "rate", 0, "-", "-", "deny").await;
        return Reply::err(Status::RateLimited);
    }
    match op {
        Op::Health => Reply::ok(b"ok".to_vec()),
        Op::CreateDek => create_one(svc, ctx, payload).await,
        Op::Unwrap => unwrap_one(svc, ctx, payload).await,
        Op::BatchCreate => batch_create(svc, ctx, payload).await,
        Op::BatchUnwrap => batch_unwrap(svc, ctx, payload).await,
        Op::Rewrap => rewrap(svc, ctx, payload).await,
        Op::Export => export(svc, ctx).await,
        Op::PurgeIdentity => Reply::err(Status::BadRequest),
        _ => Reply::err(Status::BadRequest),
    }
}

fn policy_allows(svc: &Service, id: &Identity, fs: u32, kek: &str, action: Action) -> bool {
    let map = svc.policy_map.load();
    // Policy comes from the replicated map.  An empty map denies; the local
    // policy file is only the bootstrap seed.
    let Some(p) = map.get(&(fs, kek.to_string())) else {
        return false;
    };
    policy_match(p, id, action)
}

fn policy_match(p: &KeyPolicy, id: &Identity, action: Action) -> bool {
    let writer = id.groups.iter().any(|g| p.writers.contains(g));
    match action {
        Action::Write => writer,
        Action::Read => writer || id.groups.iter().any(|g| p.readers.contains(g)),
        Action::Admin => false,
    }
}

pub fn is_admin(svc: &Service, id: &Identity) -> bool {
    let fp = hex::encode(id.fingerprint);
    svc.admin_pins.iter().any(|p| p == &fp)
}

async fn audit(svc: &Service, ctx: &ReqCtx<'_>, op: &str, fs: u32, kek: &str, oid: &str, result: &str) -> bool {
    svc.audit
        .emit(AuditRec {
            identity: &ctx.id.cn,
            op,
            fs_id: fs,
            kek_id: kek,
            oid_hex: oid,
            result,
            req_id: ctx.req_id,
            fingerprint_hex: ctx.fp_hex,
            ver: 0,
        })
        .await
}

async fn audit_or_fail(svc: &Service, ctx: &ReqCtx<'_>, op: &str, fs: u32, kek: &str, oid: &str, result: &str) -> Option<Reply> {
    if audit(svc, ctx, op, fs, kek, oid, result).await {
        None
    } else {
        Some(Reply::err(Status::AuditBackpressure))
    }
}

fn oid_hex(oid: &[u8; 16]) -> String {
    hex::encode(oid)
}

fn parse_create(payload: &[u8]) -> Result<(u32, [u8; 16], &str), Status> {
    let mut c = Cursor::new(payload);
    let fs = c.u32().map_err(|_| Status::BadRequest)?;
    let oid = c.oid().map_err(|_| Status::BadRequest)?;
    let kek = c.kek_id().map_err(|_| Status::BadRequest)?;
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

async fn create_one(svc: &Service, ctx: &ReqCtx<'_>, payload: &[u8]) -> Reply {
    let (fs, oid, kek_id) = match parse_create(payload) {
        Ok(v) => v,
        Err(s) => return Reply::err(s),
    };
    let oh = oid_hex(&oid);
    if !policy_allows(svc, ctx.id, fs, kek_id, Action::Write) {
        let _ = audit_or_fail(svc, ctx, "create", fs, kek_id, &oh, "deny").await;
        return Reply::err(Status::Denied);
    }
    let Some(cur) = svc.current_kek(fs, kek_id) else {
        let _ = audit(svc, ctx, "create", fs, kek_id, &oh, "notfound").await;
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
    if let Some(r) = audit_or_fail(svc, ctx, "create", fs, kek_id, &oh, "ok").await {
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

async fn unwrap_one(svc: &Service, ctx: &ReqCtx<'_>, payload: &[u8]) -> Reply {
    unwrap_one_ex(svc, ctx, payload, true).await
}

async fn unwrap_one_ex(svc: &Service, ctx: &ReqCtx<'_>, payload: &[u8], audit_ok: bool) -> Reply {
    let (fs, oid, kek_id, ver, wrapped, cs, alg) = match parse_unwrap(payload) {
        Ok(v) => v,
        Err(s) => return Reply::err(s),
    };
    let oh = oid_hex(&oid);
    if !policy_allows(svc, ctx.id, fs, kek_id, Action::Read) {
        let _ = audit_or_fail(svc, ctx, "unwrap", fs, kek_id, &oh, "deny").await;
        return Reply::err(Status::Denied);
    }
    let Some(mut kek) = svc.kek_at(fs, kek_id, ver) else {
        let _ = audit(svc, ctx, "unwrap", fs, kek_id, &oh, "notfound").await;
        return Reply::err(Status::NotFound);
    };
    let result = unwrap_dek(&kek, wrapped, fs, &oid, kek_id, ver, cs, alg);
    kek.zeroize();
    match result {
        Ok(mut dek) => {
            if audit_ok {
                if let Some(r) = audit_or_fail(svc, ctx, "unwrap", fs, kek_id, &oh, "ok").await {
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
            let _ = audit_or_fail(svc, ctx, "unwrap", fs, kek_id, &oh, "crypto").await;
            Reply::err(Status::Crypto)
        }
    }
}

async fn batch_create(svc: &Service, ctx: &ReqCtx<'_>, payload: &[u8]) -> Reply {
    let mut c = Cursor::new(payload);
    let n = match c.u16() {
        Ok(n) if n > 0 && n <= 256 => n,
        _ => return Reply::err(Status::BadRequest),
    };
    let mut out = Vec::new();
    out.extend_from_slice(&n.to_le_bytes());
    let mut oids = Vec::new();
    let mut fs0 = 0u32;
    let mut kek0 = String::new();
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
        fs0 = fs;
        kek0 = kek_id.to_string();
        oids.push(oid_hex(&oid));
        let mut item = Vec::new();
        item.extend_from_slice(&fs.to_le_bytes());
        item.extend_from_slice(&oid);
        put_kek_id(&mut item, kek_id);
        item.extend_from_slice(&65520u32.to_le_bytes());
        item.push(1);
        // Recreate a create payload that includes cs/alg if the batch item omitted them.
        let r = create_one_no_audit(svc, ctx, &item).await;
        if r.status != Status::Ok {
            return r;
        }
        out.extend_from_slice(&r.payload);
    }
    let list = oids.join(",");
    if !audit(svc, ctx, "batch-create", fs0, &kek0, &list, "ok").await {
        return Reply::err(Status::AuditBackpressure);
    }
    Reply::ok(out)
}

async fn create_one_no_audit(svc: &Service, ctx: &ReqCtx<'_>, payload: &[u8]) -> Reply {
    let (fs, oid, kek_id) = match parse_create(payload) {
        Ok(v) => v,
        Err(s) => return Reply::err(s),
    };
    if !policy_allows(svc, ctx.id, fs, kek_id, Action::Write) {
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
    let mut out = Vec::with_capacity(4 + 32 + 1 + WRAP_KS_LEN);
    out.extend_from_slice(&cur.version.to_le_bytes());
    out.extend_from_slice(&dek);
    out.push(WRAP_KS_LEN as u8);
    out.extend_from_slice(&wrapped);
    dek.zeroize();
    Reply::ok(out)
}

async fn batch_unwrap(svc: &Service, ctx: &ReqCtx<'_>, payload: &[u8]) -> Reply {
    let mut c = Cursor::new(payload);
    let n = match c.u16() {
        Ok(n) if n > 0 && n <= 256 => n,
        _ => return Reply::err(Status::BadRequest),
    };
    let mut out = Vec::new();
    out.extend_from_slice(&n.to_le_bytes());
    let mut oids = Vec::new();
    let mut fs0 = 0u32;
    let mut kek0 = String::new();
    for _ in 0..n {
        let ilen = match c.u16() {
            Ok(v) => v as usize,
            Err(_) => return Reply::err(Status::BadRequest),
        };
        let item = match c.take(ilen) {
            Ok(v) => v,
            Err(_) => return Reply::err(Status::BadRequest),
        };
        if let Ok((fs, oid, kek, _, _, _, _)) = parse_unwrap(item) {
            fs0 = fs;
            kek0 = kek.to_string();
            oids.push(oid_hex(&oid));
        }
        let r = unwrap_one_ex(svc, ctx, item, false).await;
        if r.status != Status::Ok {
            return r;
        }
        out.extend_from_slice(&r.payload);
    }
    let list = oids.join(",");
    if !audit(svc, ctx, "batch-unwrap", fs0, &kek0, &list, "ok").await {
        return Reply::err(Status::AuditBackpressure);
    }
    Reply::ok(out)
}

async fn rewrap(svc: &Service, ctx: &ReqCtx<'_>, payload: &[u8]) -> Reply {
    let (fs, oid, kek_id, ver, wrapped, cs, alg) = match parse_unwrap(payload) {
        Ok(v) => v,
        Err(s) => return Reply::err(s),
    };
    let oh = oid_hex(&oid);
    if !policy_allows(svc, ctx.id, fs, kek_id, Action::Write) {
        let _ = audit(svc, ctx, "rewrap", fs, kek_id, &oh, "deny").await;
        return Reply::err(Status::Denied);
    }
    let Some(mut old) = svc.kek_at(fs, kek_id, ver) else {
        let _ = audit(svc, ctx, "rewrap", fs, kek_id, &oh, "notfound").await;
        return Reply::err(Status::NotFound);
    };
    let Some(cur) = svc.current_kek(fs, kek_id) else {
        old.zeroize();
        return Reply::err(Status::NotFound);
    };
    let dek_res = unwrap_dek(&old, wrapped, fs, &oid, kek_id, ver, cs, alg);
    old.zeroize();
    let mut dek = match dek_res {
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
    if let Some(r) = audit_or_fail(svc, ctx, "rewrap", fs, kek_id, &oh, "ok").await {
        return r;
    }
    let mut out = Vec::new();
    out.extend_from_slice(&cur.version.to_le_bytes());
    out.push(WRAP_KS_LEN as u8);
    out.extend_from_slice(&wrapped_new);
    Reply::ok(out)
}

pub fn rotate_prepare(svc: &Service, id: &Identity, payload: &[u8]) -> Result<(u32, String, u32, u32, Vec<u8>, Vec<u8>), Status> {
    let mut c = Cursor::new(payload);
    let fs = c.u32().map_err(|_| Status::BadRequest)?;
    let kek_id = c.kek_id().map_err(|_| Status::BadRequest)?.to_string();
    if !is_admin(svc, id) {
        return Err(Status::Denied);
    }
    let current = svc.current_kek(fs, &kek_id).map(|k| k.version).unwrap_or(0);
    let next = current + 1;
    let mut kek = [0u8; 32];
    let mut vwk = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut kek);
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut vwk);
    let sealed = crate::wrap_keys::wrap_kek_v1(&vwk, fs, &kek_id, next, &kek).map_err(|_| Status::Crypto)?;
    let sealed_vwk = crate::wrap_keys::seal_vwk(&svc.root, fs, &kek_id, next, &vwk).map_err(|_| Status::Crypto)?;
    kek.zeroize();
    // Propose-time seal check: verify both VWK and wrapped KEK round-trip.
    let mut check_vwk = crate::wrap_keys::unseal_vwk(&svc.root, fs, &kek_id, next, &sealed_vwk).map_err(|_| Status::Crypto)?;
    let mut pt = unseal_record(&check_vwk, KIND_KEK, fs, &kek_id, next, &sealed[4..]).map_err(|_| Status::Crypto)?;
    let ok = pt.len() == 32 && check_vwk == vwk;
    pt.zeroize();
    check_vwk.zeroize();
    vwk.zeroize();
    if !ok {
        return Err(Status::Crypto);
    }
    Ok((fs, kek_id, current, next, sealed, sealed_vwk))
}

async fn export(svc: &Service, ctx: &ReqCtx<'_>) -> Reply {
    if !is_admin(svc, ctx.id) {
        return Reply::err(Status::Denied);
    }
    match crate::replica::export_sealed(svc) {
        Ok(blob) => {
            let _ = audit_or_fail(svc, ctx, "export", 0, "-", "-", "ok").await;
            Reply::ok(blob)
        }
        Err(_) => Reply::err(Status::Unavailable),
    }
}
