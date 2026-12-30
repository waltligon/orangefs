use crate::error::{ProfileError, Result};
use crate::schema::{ClientProfile, CLIENT_VERSION};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path};
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalPolicy {
    #[serde(default = "default_min_mode")]
    pub min_security_mode: String,
    #[serde(default)]
    pub allow_user_join: bool,
    #[serde(default)]
    pub auto_join: bool,
    #[serde(default)]
    pub allowed_drive_letters: Vec<String>,
    #[serde(default)]
    pub profile_urls: Vec<String>,
    #[serde(default)]
    pub trust_anchors: Vec<String>,
    #[serde(default)]
    pub trust_anchor_jwk_sha256: Vec<String>,
    #[serde(default)]
    pub required_trust_mark: Option<String>,
    #[serde(default)]
    pub allow_key_mode_same_org: bool,
    #[serde(default = "default_true")]
    pub allow_user_join_defaulted: bool,
}

fn default_min_mode() -> String {
    "pki".into()
}
fn default_true() -> bool {
    true
}

impl Default for LocalPolicy {
    fn default() -> Self {
        Self {
            min_security_mode: "pki".into(),
            allow_user_join: true,
            auto_join: false,
            allowed_drive_letters: Vec::new(),
            profile_urls: Vec::new(),
            trust_anchors: Vec::new(),
            trust_anchor_jwk_sha256: Vec::new(),
            required_trust_mark: None,
            allow_key_mode_same_org: false,
            allow_user_join_defaulted: true,
        }
    }
}

pub fn apply_profile_policy(
    profile: &ClientProfile,
    entity_id: &str,
    policy: &LocalPolicy,
    allowed_server_names: &[String],
) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    match profile.security.mode.as_str() {
        "pki" | "key" | "none" => {}
        other => {
            return Err(ProfileError::msg(format!(
                "unknown security.mode '{other}' is refused"
            )))
        }
    }
    let rank = |m: &str| match m {
        "none" => 0,
        "key" => 1,
        "pki" => 2,
        _ => -1,
    };
    if rank(&profile.security.mode) < rank(&policy.min_security_mode) {
        return Err(ProfileError::msg(format!(
            "profile security.mode {} is below MinSecurityMode {}",
            profile.security.mode, policy.min_security_mode
        )));
    }
    if profile.security.mode == "none" {
        return Err(ProfileError::msg(
            "security.mode none is refused for automatic join",
        ));
    }
    if profile.security.mode == "key" && !policy.allow_key_mode_same_org {
        return Err(ProfileError::msg(
            "key-mode auto-join is refused; cross-organization joins require pki",
        ));
    }
    if profile.security.crypto_profile != "modern" && profile.security.crypto_profile != "strict" {
        return Err(ProfileError::msg(
            "crypto_profile must be modern or strict",
        ));
    }
    if profile.security.cert_ttl_secs == 0 || profile.security.cert_ttl_secs > crate::schema::MAX_CERT_TTL_SECS
    {
        return Err(ProfileError::msg(
            "cert_ttl_secs must be between 1 and 86400",
        ));
    }
    if profile.security.credential_ttl_secs == 0
        || profile.security.credential_ttl_secs > crate::schema::MAX_CREDENTIAL_TTL_SECS
    {
        return Err(ProfileError::msg(
            "credential_ttl_secs must be between 1 and 3600",
        ));
    }
    match profile.transport.mode.as_str() {
        "fvpn-required" | "private-network" | "open-lan" => {}
        other => {
            return Err(ProfileError::msg(format!(
                "unknown transport.mode '{other}'"
            )))
        }
    }
    if profile.transport.mode == "fvpn-required" && profile.transport.vpn_gateway.is_none() {
        return Err(ProfileError::msg(
            "fvpn-required profiles must name vpn_gateway",
        ));
    }
    if let Some(min) = &profile.min_client_version {
        if crate::schema::version_less(CLIENT_VERSION, min) {
            return Err(ProfileError::msg(format!(
                "client {CLIENT_VERSION} is older than min_client_version {min}"
            )));
        }
    }
    let entity_host = Url::parse(entity_id)
        .ok()
        .and_then(|u| u.host_str().map(|s| s.to_string()))
        .unwrap_or_default();
    for server in &profile.servers {
        check_server_uri(&server.uri, &entity_host, allowed_server_names)?;
    }
    check_https_uri(&profile.ca_bundle_uri, "ca_bundle_uri")?;
    for mount in &profile.mounts {
        confine_root(&mount.root)?;
        if mount.id.is_empty()
            || !mount
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(ProfileError::msg(format!(
                "mount id '{}' is not allowed",
                mount.id
            )));
        }
        if let Some(win) = &mount.windows {
            if let Some(dir) = &win.dir {
                confine_label(dir)?;
            }
            if let Some(drive) = &win.drive {
                if !is_drive_letter(drive) {
                    return Err(ProfileError::msg(format!(
                        "windows drive hint '{drive}' is not a drive letter"
                    )));
                }
            }
        }
        if let Some(mac) = &mount.mac {
            if let Some(dir) = &mac.dir {
                confine_label(dir)?;
            }
        }
    }
    for enc in &profile.encryption {
        confine_root(&enc.root)?;
        if enc.kek_id.is_empty() {
            return Err(ProfileError::msg("encryption hint missing kek_id"));
        }
        if enc.alg != "A256GCM" {
            warnings.push(format!("unknown encryption alg {}", enc.alg));
        }
    }
    if profile.identity.uid_pool[0] >= profile.identity.uid_pool[1] {
        return Err(ProfileError::msg("uid_pool is empty or inverted"));
    }
    if profile.identity.uid_pool[0] < 1000 {
        return Err(ProfileError::msg(
            "uid_pool must not overlap system or internal uids below 1000",
        ));
    }
    Ok(warnings)
}

fn check_https_uri(uri: &str, what: &str) -> Result<()> {
    let u = Url::parse(uri)?;
    if u.scheme() != "https" && u.scheme() != "http" {
        return Err(ProfileError::msg(format!("{what} must be http(s)")));
    }
    if u.host_str().is_none() {
        return Err(ProfileError::msg(format!("{what} must have a host")));
    }
    Ok(())
}

fn check_server_uri(uri: &str, entity_host: &str, allowed: &[String]) -> Result<()> {
    let u = Url::parse(uri).map_err(|_| ProfileError::msg(format!("bad server uri {uri}")))?;
    if u.scheme() != "tcp" {
        return Err(ProfileError::msg(format!(
            "server uri {uri} must use tcp://"
        )));
    }
    let host = u
        .host_str()
        .ok_or_else(|| ProfileError::msg(format!("server uri {uri} has no host")))?;
    if host.parse::<std::net::IpAddr>().is_ok() {
        // Literal addresses are accepted only when listed in signed metadata.
        if allowed.iter().any(|n| n == host) {
            return Ok(());
        }
        return Err(ProfileError::msg(format!(
            "server host {host} is an address and is not listed in signed metadata"
        )));
    }
    if host_under_entity(host, entity_host) || allowed.iter().any(|n| n.eq_ignore_ascii_case(host))
    {
        return Ok(());
    }
    // Loopback is allowed for local tests when listed or when the entity is loopback.
    if host == "localhost" || host == "127.0.0.1" {
        if entity_host == "localhost" || entity_host == "127.0.0.1" || allowed.iter().any(|n| n == host)
        {
            return Ok(());
        }
    }
    Err(ProfileError::msg(format!(
        "server host {host} is not under the entity domain {entity_host} and is not listed in signed metadata"
    )))
}

fn host_under_entity(host: &str, entity_host: &str) -> bool {
    if entity_host.is_empty() {
        return false;
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let entity = entity_host.trim_end_matches('.').to_ascii_lowercase();
    host == entity || host.ends_with(&format!(".{entity}"))
}

pub fn confine_root(root: &str) -> Result<()> {
    if !root.starts_with('/') {
        return Err(ProfileError::msg(format!(
            "mount root '{root}' must be absolute"
        )));
    }
    if root.contains('\0') {
        return Err(ProfileError::msg("mount root contains NUL"));
    }
    let path = Path::new(root);
    for c in path.components() {
        match c {
            Component::ParentDir => {
                return Err(ProfileError::msg(format!(
                    "mount root '{root}' must not contain .."
                )))
            }
            Component::Prefix(_) => {
                return Err(ProfileError::msg("mount root must not have a prefix"))
            }
            _ => {}
        }
    }
    Ok(())
}

fn confine_label(dir: &str) -> Result<()> {
    if dir.is_empty()
        || dir.contains('/')
        || dir.contains('\\')
        || dir.contains("..")
        || dir.contains(':')
    {
        return Err(ProfileError::msg(format!(
            "mount directory hint '{dir}' is not a single path segment"
        )));
    }
    Ok(())
}

fn is_drive_letter(s: &str) -> bool {
    let t = s.trim_end_matches(':');
    t.len() == 1 && t.chars().next().unwrap().is_ascii_alphabetic()
}

pub fn security_rank(mode: &str) -> i32 {
    match mode {
        "none" => 0,
        "key" => 1,
        "pki" => 2,
        _ => -1,
    }
}
