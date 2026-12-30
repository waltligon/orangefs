use crate::audit::AuditLog;
use crate::ca::Ca;
use crate::config::EnrollConfig;
use crate::dpop::verify_dpop;
use crate::ldap_export::export_lease;
use crate::store::{ofs_kid_from_spki, Device, Store};
use crate::tokens::verify_access_token;
use anyhow::Result;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct AppState {
    pub cfg: EnrollConfig,
    pub store: Arc<Mutex<Store>>,
    pub ca: Arc<Ca>,
    pub audit: Arc<Mutex<AuditLog>>,
    pub www: PathBuf,
    pub seen_jti: Arc<Mutex<HashMap<String, Instant>>>,
    pub rate: Arc<Mutex<HashMap<String, VecDeque<Instant>>>>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/.well-known/openid-federation", get(serve_well_known_fed))
        .route("/.well-known/orangefs-client", get(serve_well_known_ofs))
        .route("/orangefs/profile.jwt", get(serve_profile))
        .route("/orangefs/profile-jwks.jwt", get(serve_jwks))
        .route("/orangefs/ca-bundle.pem", get(serve_ca))
        .route("/v1/enroll", post(enroll))
        .route("/v1/renew", post(renew))
        .route("/v1/devices", get(list_devices).delete(revoke_device))
        .route("/v1/status", get(status))
        .route("/metrics", get(metrics))
        .with_state(state)
}

async fn serve_file(path: PathBuf, ctype: &str) -> impl IntoResponse {
    match std::fs::read(&path) {
        Ok(b) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, ctype.to_string())],
            b,
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve_well_known_fed(State(st): State<AppState>) -> impl IntoResponse {
    serve_file(st.www.join(".well-known/openid-federation"), "application/entity-statement+jwt").await
}
async fn serve_well_known_ofs(State(st): State<AppState>) -> impl IntoResponse {
    serve_file(st.www.join(".well-known/orangefs-client"), "application/json").await
}
async fn serve_profile(State(st): State<AppState>) -> impl IntoResponse {
    serve_file(st.www.join("orangefs/profile.jwt"), "application/jwt").await
}
async fn serve_jwks(State(st): State<AppState>) -> impl IntoResponse {
    serve_file(st.www.join("orangefs/profile-jwks.jwt"), "application/jwt").await
}
async fn serve_ca(State(st): State<AppState>) -> impl IntoResponse {
    serve_file(st.www.join("orangefs/ca-bundle.pem"), "application/x-pem-file").await
}

#[derive(Deserialize)]
struct EnrollBody {
    profile_id: String,
    profile_seq: u64,
    csr: String,
    #[serde(default)]
    mounts: Vec<String>,
    #[serde(default)]
    device: Value,
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    let v = headers.get(axum::http::header::AUTHORIZATION)?.to_str().ok()?;
    v.strip_prefix("DPoP ")
        .or_else(|| v.strip_prefix("Bearer "))
        .map(|s| s.to_string())
}

fn dpop_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("DPoP")
        .or_else(|| headers.get("dpop"))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

async fn enroll(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<EnrollBody>,
) -> impl IntoResponse {
    match enroll_inner(&st, &headers, body, false) {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn renew(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<EnrollBody>,
) -> impl IntoResponse {
    match enroll_inner(&st, &headers, body, true) {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

fn enroll_inner(st: &AppState, headers: &HeaderMap, body: EnrollBody, renew: bool) -> Result<Value> {
    let token = bearer(headers).ok_or_else(|| anyhow::anyhow!("missing access token"))?;
    let proof = dpop_header(headers).ok_or_else(|| anyhow::anyhow!("missing DPoP proof"))?;
    let now = ofs_profile::now_unix();
    let access = verify_access_token(
        &token,
        &st.cfg.allowed_issuers,
        &st.cfg.enrollment_audience,
        now,
    )?;
    let url = if renew {
        format!("{}/renew", st.cfg.enrollment_audience.trim_end_matches('/'))
    } else {
        format!("{}/enroll", st.cfg.enrollment_audience.trim_end_matches('/'))
    };
    // Also accept the listen URL form used by local tests.
    let dpop = verify_dpop(&proof, "POST", &url, &token, now).or_else(|_| {
        let alt = if renew {
            format!("http://{}/v1/renew", st.cfg.listen)
        } else {
            format!("http://{}/v1/enroll", st.cfg.listen)
        };
        verify_dpop(&proof, "POST", &alt, &token, now)
    })?;
    remember_jti(st, &proof)?;
    rate_limit(st, &access.sub)?;

    if body.profile_id != st.cfg.profile_id {
        anyhow::bail!("profile_id mismatch");
    }

    let store = st.store.lock().unwrap();
    if let Some(lease) = store.lease_for(&access.issuer, &access.sub)? {
        if lease.state == "tombstoned" {
            anyhow::bail!("subject lease is tombstoned");
        }
    }
    let lease = store.allocate_lease(
        &access.issuer,
        &access.sub,
        st.cfg.uid_pool,
        vec![st.cfg.base_gid],
    )?;
    drop(store);

    if let Some(ldap) = &st.cfg.ldap {
        export_lease(ldap, &lease)?;
    }

    let (cert_pem, spki) = st.ca.sign_csr(&body.csr, &lease.username, st.cfg.cert_ttl_secs)?;
    let kid = ofs_kid_from_spki(&spki);
    let exp = now + st.cfg.cert_ttl_secs as i64;
    let device = Device {
        kid: kid.clone(),
        issuer: access.issuer.clone(),
        sub: access.sub.clone(),
        username: lease.username.clone(),
        cert_pem: cert_pem.clone(),
        exp,
        revoked: false,
    };
    {
        let store = st.store.lock().unwrap();
        store.insert_device(&device, &hex::encode(&spki))?;
        write_kid_map(&st.cfg, &store)?;
    }
    st.audit.lock().unwrap().append(json!({
        "event": if renew { "renew" } else { "enroll" },
        "issuer": access.issuer,
        "sub": access.sub,
        "kid": kid,
        "uid": lease.uid,
        "username": lease.username,
        "mounts": body.mounts,
        "profile_seq": body.profile_seq,
        "jkt": dpop.jkt,
        "device": body.device,
    }))?;

    let lifetime = st.cfg.cert_ttl_secs as i64;
    let jitter = (rand::random::<u64>() % (lifetime as u64 / 5).max(1)) as i64;
    let renew_after = now + (lifetime * 6 / 10) + jitter.min(lifetime / 5);

    Ok(json!({
        "certificate_chain": cert_pem,
        "lease": {
            "username": lease.username,
            "uid": lease.uid,
            "gids": lease.gids,
            "state": lease.state
        },
        "granted_mounts": body.mounts,
        "renew_after": renew_after,
        "kid": kid,
        "cert_exp": exp
    }))
}

fn remember_jti(st: &AppState, proof: &str) -> Result<()> {
    let parts: Vec<&str> = proof.split('.').collect();
    if parts.len() != 3 {
        anyhow::bail!("DPoP proof is malformed");
    }
    let payload: Value = serde_json::from_slice(
        &ofs_profile::b64::decode(parts[1]).map_err(|e| anyhow::anyhow!("{e}"))?,
    )?;
    let jti = payload
        .get("jti")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("DPoP proof missing jti"))?
        .to_string();
    let mut seen = st.seen_jti.lock().unwrap();
    let now = Instant::now();
    seen.retain(|_, t| now.duration_since(*t) < Duration::from_secs(600));
    if seen.contains_key(&jti) {
        anyhow::bail!("DPoP jti replay");
    }
    seen.insert(jti, now);
    Ok(())
}

fn rate_limit(st: &AppState, sub: &str) -> Result<()> {
    let mut rate = st.rate.lock().unwrap();
    let q = rate.entry(sub.to_string()).or_default();
    let now = Instant::now();
    while q.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(60)) {
        q.pop_front();
    }
    if q.len() >= 20 {
        anyhow::bail!("enrollment rate limit exceeded");
    }
    q.push_back(now);
    Ok(())
}

fn write_kid_map(cfg: &EnrollConfig, store: &Store) -> Result<()> {
    if let Some(parent) = cfg.kid_map_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let map = store.kid_map()?;
    let tmp = cfg.kid_map_path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&Value::Object(map))?)?;
    std::fs::rename(tmp, &cfg.kid_map_path)?;
    Ok(())
}

async fn list_devices(State(st): State<AppState>, headers: HeaderMap) -> impl IntoResponse {
    match list_inner(&st, &headers) {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

fn list_inner(st: &AppState, headers: &HeaderMap) -> Result<Value> {
    let token = bearer(headers).ok_or_else(|| anyhow::anyhow!("missing access token"))?;
    let access = verify_access_token(
        &token,
        &st.cfg.allowed_issuers,
        &st.cfg.enrollment_audience,
        ofs_profile::now_unix(),
    )?;
    let store = st.store.lock().unwrap();
    let devices = store.devices_for(&access.issuer, &access.sub)?;
    Ok(json!(devices
        .into_iter()
        .map(|d| json!({
            "kid": d.kid,
            "exp": d.exp,
            "revoked": d.revoked,
            "username": d.username
        }))
        .collect::<Vec<_>>()))
}

#[derive(Deserialize)]
struct RevokeBody {
    kid: String,
}

async fn revoke_device(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<RevokeBody>,
) -> impl IntoResponse {
    match revoke_inner(&st, &headers, &body.kid) {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

fn revoke_inner(st: &AppState, headers: &HeaderMap, kid: &str) -> Result<Value> {
    let token = bearer(headers).ok_or_else(|| anyhow::anyhow!("missing access token"))?;
    let access = verify_access_token(
        &token,
        &st.cfg.allowed_issuers,
        &st.cfg.enrollment_audience,
        ofs_profile::now_unix(),
    )?;
    let store = st.store.lock().unwrap();
    if let Some((dev, _)) = store.device(kid)? {
        if dev.issuer != access.issuer || dev.sub != access.sub {
            anyhow::bail!("device does not belong to this subject");
        }
    }
    store.revoke_kid(kid)?;
    store.tombstone(&access.issuer, &access.sub)?;
    if let Some(ldap) = &st.cfg.ldap {
        if let Some(mut lease) = store.lease_for(&access.issuer, &access.sub)? {
            lease.state = "tombstoned".into();
            let _ = export_lease(ldap, &lease);
        }
    }
    write_kid_map(&st.cfg, &store)?;
    drop(store);
    st.audit.lock().unwrap().append(json!({
        "event": "revoke",
        "issuer": access.issuer,
        "sub": access.sub,
        "kid": kid
    }))?;
    Ok(json!({"revoked": kid}))
}

async fn status(State(st): State<AppState>) -> impl IntoResponse {
    Json(json!({
        "ok": true,
        "entity_id": st.cfg.entity_id,
        "profile_id": st.cfg.profile_id
    }))
}

async fn metrics(State(st): State<AppState>) -> impl IntoResponse {
    let store = st.store.lock().unwrap();
    let revoked = store.revoked_kids().unwrap_or_default().len();
    format!("ofs_enroll_revoked_kids {revoked}\n")
}
