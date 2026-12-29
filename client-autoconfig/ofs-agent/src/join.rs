use crate::config_out::{generate_checked, write_managed};
use crate::http::{self, ReqwestFetcher};
use crate::keys::DeviceKey;
use crate::policy::load_policy;
use anyhow::{anyhow, Result};
use ofs_profile::seq::{default_store_path, SeqStore};
use ofs_profile::verify::{verify_join, VerifyRequest};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AgentState {
    pub entity_id: Option<String>,
    pub profile_id: Option<String>,
    pub seq: Option<u64>,
    pub organization: Option<String>,
    pub username: Option<String>,
    pub uid: Option<u32>,
    pub cert_exp: Option<i64>,
    pub next_renew: Option<i64>,
    pub kid: Option<String>,
    pub revoked: bool,
    pub enrollment_endpoint: Option<String>,
    pub refresh_token: Option<String>,
    pub idp_issuer: Option<String>,
    pub mounts: Vec<String>,
}

pub fn user_dir() -> PathBuf {
    let caller = crate::caller::current_caller();
    let safe: String = caller
        .sid
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect();
    state_dir().join("users").join(safe)
}

/// Create the caller's private state directory (device key, refresh token,
/// state.json). Only the agent and administrators may read it.
fn ensure_user_dir(dir: &Path, user: &Path) -> Result<()> {
    crate::protect::harden_state_root(dir)?;
    let users = dir.join("users");
    crate::protect::refuse_link(&users)?;
    std::fs::create_dir_all(&users)?;
    crate::protect::refuse_link(user)?;
    std::fs::create_dir_all(user)?;
    crate::protect::restrict_service_only(user)?;
    Ok(())
}

/// Every user on this computer with a saved join.
fn joined_users(dir: &Path) -> Vec<(PathBuf, AgentState)> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir.join("users")) {
        for e in rd.flatten() {
            let p = e.path();
            if crate::protect::refuse_link(&p).is_err() || !p.is_dir() {
                continue;
            }
            let st = load_state(&p);
            if st.entity_id.is_some() {
                out.push((p, st));
            }
        }
    }
    out
}

/// Rebuild the shared managed file for one organization from the mount
/// selections of every user joined to it, so one user cannot drop another
/// user's mounts. Removes the file when nobody is joined. Returns true when
/// the Windows managed file changed and the client must restart.
fn regenerate_managed(
    dir: &Path,
    entity: &str,
    base: &ofs_profile::schema::ClientProfile,
    username: &str,
    key_path: &Path,
) -> Result<bool> {
    let host = host_of(entity);
    let mut enabled = std::collections::BTreeSet::new();
    for (_, st) in joined_users(dir) {
        if st.entity_id.as_deref() == Some(entity) && !st.revoked {
            enabled.extend(st.mounts.iter().cloned());
        }
    }
    let win = dir.join("managed.d").join(format!("{host}.cfg"));
    if enabled.is_empty() {
        crate::protect::refuse_link(&win)?;
        let existed = win.exists();
        let _ = std::fs::remove_file(&win);
        let _ = std::fs::remove_file(dir.join(format!("managed-{host}.conf")));
        let _ = std::fs::remove_file(dir.join(format!("managed-{host}.tab")));
        return Ok(existed);
    }
    let mut profile = base.clone();
    profile.mounts.retain(|m| enabled.contains(&m.id));
    let cert_dir = dir.join("certs").join(&host);
    let generated = generate_checked(
        &profile,
        entity,
        username,
        &cert_dir,
        key_path,
        &cert_dir.join(format!("{username}.pem")),
        &dir.join("ca-bundle.pem"),
        &dir.join(format!("managed-{host}.tab")),
    )?;
    let changed = write_managed(dir, &host, &generated)?;
    crate::protect::restrict_managed_dir(&dir.join("managed.d"))?;
    Ok(changed)
}

/// Restart the shared client only when its configuration changed. Otherwise
/// ask it to drop cached credentials, which keeps every mount up.
fn apply_managed(changed: bool) {
    if changed {
        crate::apply::restart_client();
    } else {
        crate::apply::reload_credentials();
    }
}

pub fn state_dir() -> PathBuf {
    if let Ok(p) = std::env::var("ORANGEFS_AGENT_STATE") {
        return PathBuf::from(p);
    }
    if cfg!(windows) {
        PathBuf::from(r"C:\ProgramData\OrangeFS")
    } else if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/OrangeFS")
    } else {
        dirs_fallback()
    }
}

fn dirs_fallback() -> PathBuf {
    std::env::var("HOME")
        .map(|h| PathBuf::from(h).join(".orangefs"))
        .unwrap_or_else(|_| PathBuf::from("/tmp/orangefs-agent"))
}

pub fn load_state(dir: &Path) -> AgentState {
    std::fs::read_to_string(dir.join("state.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_state(dir: &Path, state: &AgentState) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("state.json"), serde_json::to_vec_pretty(state)?)?;
    Ok(())
}

pub fn preview_join(url: &str) -> Result<serde_json::Value> {
    let dir = state_dir();
    let user = user_dir();
    ensure_user_dir(&dir, &user)?;
    let policy = load_policy(&dir);
    let mut store = SeqStore::load(&default_store_path(&user))?;
    let verified = verify_join(
        &ReqwestFetcher,
        VerifyRequest {
            join_url: url,
            policy: &policy,
            seq_store: &mut store,
            now: ofs_profile::now_unix(),
            client_version: ofs_profile::CLIENT_VERSION,
            pin: pin_from_url(url).as_deref(),
        },
    )?;
    store.save(&default_store_path(&user))?;
    Ok(serde_json::json!({
        "org": verified.organization_name,
        "trust_chain": verified.trust_chain,
        "trust_anchor": verified.trust_anchor,
        "mounts": verified.profile.mounts,
        "warnings": verified.warnings,
        "transport": verified.profile.transport,
        "enrollment_endpoint": verified.enrollment_endpoint,
        "seq": verified.profile.seq
    }))
}

pub fn join(url: &str, mounts: &[String], headless: bool) -> Result<AgentState> {
    let dir = state_dir();
    let user = user_dir();
    ensure_user_dir(&dir, &user)?;
    let policy = load_policy(&dir);
    if !policy.allow_user_join && policy.profile_urls.is_empty() {
        anyhow::bail!("user join is disabled by policy");
    }
    let mut store = SeqStore::load(&default_store_path(&user))?;
    let verified = verify_join(
        &ReqwestFetcher,
        VerifyRequest {
            join_url: url,
            policy: &policy,
            seq_store: &mut store,
            now: ofs_profile::now_unix(),
            client_version: ofs_profile::CLIENT_VERSION,
            pin: pin_from_url(url).as_deref(),
        },
    )?;
    store.save(&default_store_path(&user))?;

    // The Windows client has one global certificate configuration, so one
    // organization can be managed per computer. A user may not replace the
    // organization another user on this computer has joined.
    for (other_dir, st) in joined_users(&dir) {
        if other_dir != user
            && !st.revoked
            && st.entity_id.as_deref() != Some(verified.entity_id.as_str())
        {
            anyhow::bail!(
                "another organization ({}) is managed on this computer; it must be left before joining a different one",
                st.organization.clone().unwrap_or_default()
            );
        }
    }

    if verified.profile.transport.mode == "fvpn-required"
        && std::env::var("ORANGEFS_VPN_UP").ok().as_deref() != Some("1")
    {
        anyhow::bail!(
            "profile requires Federated VPN to {}",
            verified
                .profile
                .transport
                .vpn_gateway
                .clone()
                .unwrap_or_default()
        );
    }

    let key_path = user.join("device.key");
    let key = if key_path.exists() {
        DeviceKey::load(&key_path)?
    } else {
        let k = DeviceKey::generate();
        k.save(&key_path)?;
        k
    };

    let idp = discover_idp(&verified)?;
    let tokens = sign_in(&idp, headless)?;
    let exchanged = exchange(&idp, &tokens.access_token, &verified.enrollment_endpoint)?;

    let csr = key.csr_pem()?;
    let enroll_url = format!(
        "{}/enroll",
        verified.enrollment_endpoint.trim_end_matches('/')
    );
    let dpop = key.dpop("POST", &enroll_url, &exchanged)?;
    let body = serde_json::json!({
        "profile_id": verified.profile.profile_id,
        "profile_seq": verified.profile.seq,
        "csr": csr,
        "device": { "os": std::env::consts::OS, "agent_version": ofs_profile::CLIENT_VERSION, "key_storage": "file-acl" },
        "mounts": if mounts.is_empty() {
            verified.profile.mounts.iter().map(|m| m.id.clone()).collect::<Vec<_>>()
        } else {
            mounts.to_vec()
        }
    });
    let enrolled = http::post_json(&enroll_url, &exchanged, &dpop, &body)?;
    let cert = enrolled
        .get("certificate_chain")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("enroll response missing certificate"))?;
    // The lease username names files the agent writes as SYSTEM, so it must
    // be a plain file name, not a path.
    let username = safe_file_name(
        enrolled["lease"]["username"].as_str().unwrap_or("unknown"),
        "lease username",
    )?;
    let uid = enrolled["lease"]["uid"].as_u64().unwrap_or(0) as u32;
    let kid = enrolled["kid"].as_str().unwrap_or("").to_string();
    let cert_exp = enrolled["cert_exp"].as_i64();
    let next_renew = enrolled["renew_after"].as_i64();

    let certs_root = dir.join("certs");
    crate::protect::refuse_link(&certs_root)?;
    let cert_dir = certs_root.join(host_of(&verified.entity_id));
    crate::protect::refuse_link(&cert_dir)?;
    std::fs::create_dir_all(&cert_dir)?;
    let cert_path = cert_dir.join(format!("{username}.pem"));
    crate::config_out::write_atomic(&cert_path, cert.as_bytes())?;
    crate::config_out::write_atomic(&dir.join("ca-bundle.pem"), &verified.ca_bundle_pem)?;
    crate::protect::restrict_ca_bundle(&dir.join("ca-bundle.pem"))?;

    let user_cert_dir = cert_dir.join(local_user_name()?);
    crate::protect::refuse_link(&user_cert_dir)?;
    std::fs::create_dir_all(&user_cert_dir)?;
    crate::protect::restrict_user_secret(&user_cert_dir)?;
    let cert_file = user_cert_dir.join("orangefs-cert.pem");
    let key_file = user_cert_dir.join("orangefs-cert-key.pem");
    crate::config_out::write_atomic(&cert_file, cert.as_bytes())?;
    crate::protect::restrict_user_secret(&cert_file)?;
    crate::config_out::write_atomic(&key_file, &std::fs::read(&key_path)?)?;
    // The private key is for the client service only (see INTEGRATION.md).
    crate::protect::restrict_service_only(&key_file)?;
    crate::config_out::write_atomic(
        &user.join("profile.json"),
        &serde_json::to_vec_pretty(&verified.profile)?,
    )?;
    // Fail on unsafe profile fields before anything is saved as joined.
    generate_checked(
        &verified.profile,
        &verified.entity_id,
        &username,
        &cert_dir,
        &key_path,
        &cert_path,
        &dir.join("ca-bundle.pem"),
        &dir.join("managed-check.tab"),
    )?;
    let entity_for_config = verified.entity_id.clone();
    let profile_for_config = verified.profile.clone();

    let state = AgentState {
        entity_id: Some(verified.entity_id),
        profile_id: Some(verified.profile.profile_id),
        seq: Some(verified.profile.seq),
        organization: Some(verified.organization_name),
        username: Some(username),
        uid: Some(uid),
        cert_exp,
        next_renew,
        kid: Some(kid),
        revoked: false,
        enrollment_endpoint: Some(verified.enrollment_endpoint),
        refresh_token: tokens.refresh_token,
        idp_issuer: Some(idp.issuer),
        mounts: if mounts.is_empty() {
            verified.profile.mounts.iter().map(|m| m.id.clone()).collect()
        } else {
            mounts.to_vec()
        },
    };
    save_state(&user, &state)?;
    let changed = regenerate_managed(
        &dir,
        &entity_for_config,
        &profile_for_config,
        state.username.as_deref().unwrap_or("user"),
        &key_path,
    )?;
    apply_managed(changed);
    Ok(state)
}

pub fn renew() -> Result<AgentState> {
    let dir = state_dir();
    let user = user_dir();
    let mut state = load_state(&user);
    let endpoint = state
        .enrollment_endpoint
        .clone()
        .ok_or_else(|| anyhow!("not joined"))?;
    let issuer = state
        .idp_issuer
        .clone()
        .ok_or_else(|| anyhow!("missing idp issuer"))?;
    let refresh = state
        .refresh_token
        .clone()
        .ok_or_else(|| anyhow!("missing refresh token"))?;
    let key = DeviceKey::load(&user.join("device.key"))?;
    let token_endpoint = format!("{}/token", issuer.trim_end_matches('/'));
    let refreshed = http::post_form(
        &token_endpoint,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh),
        ],
    )?;
    let access = refreshed["access_token"]
        .as_str()
        .ok_or_else(|| anyhow!("refresh missing access_token"))?;
    let exchanged = exchange_at(&token_endpoint, access, &endpoint)?;
    let csr = key.csr_pem()?;
    let renew_url = format!("{}/renew", endpoint.trim_end_matches('/'));
    let dpop = key.dpop("POST", &renew_url, &exchanged)?;
    let body = serde_json::json!({
        "profile_id": state.profile_id,
        "profile_seq": state.seq,
        "csr": csr,
        "mounts": state.mounts,
        "device": { "os": std::env::consts::OS, "agent_version": ofs_profile::CLIENT_VERSION, "key_storage": "file-acl" }
    });
    let enrolled = http::post_json(&renew_url, &exchanged, &dpop, &body)?;
    let cert = enrolled["certificate_chain"]
        .as_str()
        .ok_or_else(|| anyhow!("renew missing certificate"))?;
    let username = safe_file_name(
        state.username.as_deref().unwrap_or("user"),
        "lease username",
    )?;
    let entity = state.entity_id.clone().unwrap_or_default();
    let cert_dir = dir.join("certs").join(host_of(&entity));
    crate::protect::refuse_link(&cert_dir)?;
    std::fs::create_dir_all(&cert_dir)?;
    let user_cert_dir = cert_dir.join(local_user_name()?);
    crate::protect::refuse_link(&user_cert_dir)?;
    std::fs::create_dir_all(&user_cert_dir)?;
    let cert_file = user_cert_dir.join("orangefs-cert.pem");
    // Atomic replace: the client may read the certificate at any moment.
    crate::config_out::write_atomic(&cert_file, cert.as_bytes())?;
    crate::config_out::write_atomic(&cert_dir.join(format!("{username}.pem")), cert.as_bytes())?;
    crate::protect::restrict_user_secret(&cert_file)?;
    state.cert_exp = enrolled["cert_exp"].as_i64();
    state.next_renew = enrolled["renew_after"].as_i64();
    state.kid = enrolled["kid"].as_str().map(|s| s.to_string());
    save_state(&user, &state)?;
    /* Renewal replaces the certificate in place. The client reloads
       credentials on the next request and keeps its mounts. */
    crate::apply::reload_credentials();
    Ok(state)
}

pub fn leave() -> Result<()> {
    let dir = state_dir();
    let user = user_dir();
    let state = load_state(&user);
    let saved_profile: Option<ofs_profile::schema::ClientProfile> =
        std::fs::read(user.join("profile.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok());
    if let (Some(endpoint), Some(kid), Some(issuer), Some(refresh)) = (
        state.enrollment_endpoint.clone(),
        state.kid.clone(),
        state.idp_issuer.clone(),
        state.refresh_token.clone(),
    ) {
        let token_endpoint = format!("{}/token", issuer.trim_end_matches('/'));
        if let Ok(refreshed) = http::post_form(
            &token_endpoint,
            &[("grant_type", "refresh_token"), ("refresh_token", &refresh)],
        ) {
            if let Some(access) = refreshed["access_token"].as_str() {
                if let Ok(exchanged) = exchange_at(&token_endpoint, access, &endpoint) {
                    let client = reqwest::blocking::Client::new();
                    let _ = client
                        .delete(format!("{}/devices", endpoint.trim_end_matches('/')))
                        .header("Authorization", format!("DPoP {exchanged}"))
                        .json(&serde_json::json!({"kid": kid}))
                        .send();
                }
            }
        }
    }
    let _ = std::fs::remove_file(user.join("device.key"));
    let _ = std::fs::remove_file(user.join("device.key.dpapi"));
    let _ = std::fs::remove_file(user.join("state.json"));
    let _ = std::fs::remove_file(user.join("profile.json"));
    if let Some(name) = state.username.as_ref() {
        let _ = name;
    }
    let user_name = local_user_name()?;
    let mut changed = false;
    if let Some(entity) = state.entity_id.as_ref() {
        let host = host_of(entity);
        let mine = dir.join("certs").join(&host).join(&user_name);
        if crate::protect::refuse_link(&mine).is_ok() {
            let _ = std::fs::remove_dir_all(mine);
        }
        // Keep the managed file while other users of this organization
        // remain joined; drop only this user's mounts.
        changed = match saved_profile.as_ref() {
            Some(profile) => regenerate_managed(
                &dir,
                entity,
                profile,
                state.username.as_deref().unwrap_or("user"),
                &user.join("device.key"),
            )?,
            None => false,
        };
    }
    apply_managed(changed);
    Ok(())
}

pub fn rewrite_mounts(enabled: &[String]) -> Result<()> {
    // The caller's selection is already saved in its state.json; the
    // managed file is the union over every joined user.
    let _ = enabled;
    let dir = state_dir();
    let user = user_dir();
    let state = load_state(&user);
    let entity = state
        .entity_id
        .clone()
        .ok_or_else(|| anyhow!("not joined"))?;
    let raw = std::fs::read(user.join("profile.json"))?;
    let profile: ofs_profile::schema::ClientProfile = serde_json::from_slice(&raw)?;
    let changed = regenerate_managed(
        &dir,
        &entity,
        &profile,
        state.username.as_deref().unwrap_or("user"),
        &user.join("device.key"),
    )?;
    apply_managed(changed);
    Ok(())
}

struct Idp {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    par_endpoint: Option<String>,
}

struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
}

fn discover_idp(verified: &ofs_profile::VerifiedProfile) -> Result<Idp> {
    let issuer = std::env::var("ORANGEFS_IDP").unwrap_or_else(|_| {
        verified
            .profile
            .identity
            .internal_issuers
            .first()
            .cloned()
            .unwrap_or_else(|| verified.entity_id.clone())
    });
    let disc_url = format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    );
    let disc: serde_json::Value = serde_json::from_slice(&http::get(&disc_url)?)?;
    Ok(Idp {
        issuer: disc["issuer"].as_str().unwrap_or(&issuer).to_string(),
        authorization_endpoint: disc["authorization_endpoint"]
            .as_str()
            .ok_or_else(|| anyhow!("IdP missing authorization_endpoint"))?
            .to_string(),
        token_endpoint: disc["token_endpoint"]
            .as_str()
            .ok_or_else(|| anyhow!("IdP missing token_endpoint"))?
            .to_string(),
        par_endpoint: disc["pushed_authorization_request_endpoint"]
            .as_str()
            .map(|s| s.to_string()),
    })
}

fn sign_in(idp: &Idp, headless: bool) -> Result<Tokens> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let verifier = b64_random();
    let challenge = ofs_profile::b64::encode(&Sha256::digest(verifier.as_bytes()));
    let state = b64_random();
    let auth_url = if let Some(par) = &idp.par_endpoint {
        let pushed = http::post_form(
            par,
            &[
                ("response_type", "code"),
                ("client_id", "orangefs-agent"),
                ("redirect_uri", &redirect),
                ("state", &state),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("scope", "openid"),
            ],
        )?;
        let request_uri = pushed["request_uri"]
            .as_str()
            .ok_or_else(|| anyhow!("PAR response missing request_uri"))?;
        format!(
            "{}?client_id=orangefs-agent&request_uri={}",
            idp.authorization_endpoint,
            urlencoding(request_uri)
        )
    } else {
        format!(
            "{}?response_type=code&client_id=orangefs-agent&redirect_uri={}&state={}&code_challenge={}&code_challenge_method=S256&scope=openid",
            idp.authorization_endpoint,
            urlencoding(&redirect),
            urlencoding(&state),
            urlencoding(&challenge)
        )
    };
    if headless {
        // Follow the IdP redirect ourselves; the test IdP auto-approves.
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let resp = client.get(&auth_url).send()?;
        let loc = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| anyhow!("IdP did not redirect"))?
            .to_string();
        return finish_code(idp, &listener, &redirect, &verifier, &state, Some(loc));
    }
    // Interactive sign-in: print the URL and open the system browser.
    // RFC 8252: native apps use the system browser, not an embedded webview.
    println!("OPEN_BROWSER {auth_url}");
    let _ = std::fs::write(state_dir().join("pending-auth.url"), &auth_url);
    open_system_browser(&auth_url);
    finish_code(idp, &listener, &redirect, &verifier, &state, None)
}

fn open_system_browser(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd").args(["/C", "start", "", url]).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

fn finish_code(
    idp: &Idp,
    listener: &TcpListener,
    redirect: &str,
    verifier: &str,
    state: &str,
    injected: Option<String>,
) -> Result<Tokens> {
    let callback = if let Some(loc) = injected {
        loc
    } else {
        let (mut stream, _) = listener.accept()?;
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf)?;
        let req = String::from_utf8_lossy(&buf[..n]);
        let path = req.split_whitespace().nth(1).unwrap_or("/");
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nSigned in. You can close this window.\n");
        format!("http://127.0.0.1{path}")
    };
    let url = url::Url::parse(&callback)?;
    let mut code = None;
    let mut got_state = None;
    for (k, v) in url.query_pairs() {
        if k == "code" {
            code = Some(v.into_owned());
        } else if k == "state" {
            got_state = Some(v.into_owned());
        }
    }
    if got_state.as_deref() != Some(state) {
        anyhow::bail!("OIDC state mismatch");
    }
    let code = code.ok_or_else(|| anyhow!("authorization code missing"))?;
    let tokens = http::post_form(
        &idp.token_endpoint,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", redirect),
            ("code_verifier", verifier),
            ("client_id", "orangefs-agent"),
        ],
    )?;
    Ok(Tokens {
        access_token: tokens["access_token"]
            .as_str()
            .ok_or_else(|| anyhow!("token response missing access_token"))?
            .to_string(),
        refresh_token: tokens["refresh_token"].as_str().map(|s| s.to_string()),
    })
}

fn exchange(idp: &Idp, access: &str, audience: &str) -> Result<String> {
    exchange_at(&idp.token_endpoint, access, audience)
}

fn exchange_at(token_endpoint: &str, access: &str, audience: &str) -> Result<String> {
    let v = http::post_form(
        token_endpoint,
        &[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", access),
            (
                "subject_token_type",
                "urn:ietf:params:oauth:token-type:access_token",
            ),
            ("audience", audience),
            (
                "requested_token_type",
                "urn:ietf:params:oauth:token-type:access_token",
            ),
        ],
    )?;
    Ok(v["access_token"]
        .as_str()
        .ok_or_else(|| anyhow!("token exchange missing access_token"))?
        .to_string())
}

/// File-name form of an entity identifier. Anything other than ASCII
/// letters, digits, '.', '-' and '_' becomes '_', so a backslash or ".."
/// in an entity can not leave the state directory.
pub fn host_of(entity: &str) -> String {
    let raw = entity
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let mut s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() || s.starts_with('.') {
        s.insert(0, '_');
    }
    s.replace("..", "__")
}

/// Accept a name used as one path component, or fail.
pub fn safe_file_name(name: &str, what: &str) -> Result<String> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_');
    if ok {
        Ok(name.to_string())
    } else {
        Err(anyhow!("{what} '{name}' is not a safe file name"))
    }
}

fn b64_random() -> String {
    ofs_profile::b64::encode(&rand::random::<[u8; 32]>())
}

fn urlencoding(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// The caller's account name as the client expands %USERNAME%. Windows
/// account names can contain spaces and dots but never path separators;
/// refuse anything that could leave the certificate directory.
fn local_user_name() -> Result<String> {
    let name = crate::caller::current_caller().name;
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.len() > 256
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '"' | '*' | '?' | '<' | '>' | '|'))
    {
        anyhow::bail!("account name is not usable as a directory name");
    }
    Ok(name)
}

fn pin_from_url(url: &str) -> Option<String> {
    let q = url.split('?').nth(1)?;
    for part in q.split('&') {
        if let Some(v) = part.strip_prefix("pin=") {
            return Some(v.to_string());
        }
    }
    None
}
