use serde::{Deserialize, Serialize};

pub const CLIENT_VERSION: &str = "2.11.0";
pub const MAX_PROFILE_LIFETIME_SECS: i64 = 30 * 24 * 3600;
pub const MAX_CERT_TTL_SECS: u64 = 86400;
pub const MAX_CREDENTIAL_TTL_SECS: u64 = 3600;
pub const CLOCK_SKEW_SECS: i64 = 300;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientProfile {
    pub iss: String,
    pub profile_id: String,
    pub seq: u64,
    pub iat: i64,
    pub exp: i64,
    #[serde(default)]
    pub prev_hash: Option<String>,
    #[serde(default)]
    pub min_client_version: Option<String>,
    pub servers: Vec<ServerEntry>,
    pub transport: Transport,
    pub security: Security,
    pub ca_bundle_uri: String,
    pub identity: Identity,
    pub mounts: Vec<Mount>,
    #[serde(default)]
    pub encryption: Vec<EncryptionHint>,
    #[serde(default)]
    pub revocation: Revocation,
    #[serde(default)]
    pub organization_name: Option<String>,
    #[serde(default)]
    pub allowed_server_names: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerEntry {
    pub uri: String,
    pub fs: String,
    #[serde(default)]
    pub fs_id: Option<u32>,
}

#[derive(Debug, Clone, Serialize,Deserialize)]
pub struct Transport {
    pub mode: String,
    #[serde(default)]
    pub vpn_gateway: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Security {
    pub mode: String,
    #[serde(default = "default_crypto")]
    pub crypto_profile: String,
    #[serde(default = "default_key_alg")]
    pub client_key_alg: String,
    #[serde(default = "default_cred_ttl")]
    pub credential_ttl_secs: u64,
    #[serde(default = "default_cert_ttl")]
    pub cert_ttl_secs: u64,
    #[serde(default = "default_agent_ttl")]
    pub agent_cert_ttl_secs: u64,
    pub ca_bundle_sha256: Vec<String>,
}

fn default_crypto() -> String {
    "modern".into()
}
fn default_key_alg() -> String {
    "ecdsa-p256-sha256".into()
}
fn default_cred_ttl() -> u64 {
    300
}
fn default_cert_ttl() -> u64 {
    28800
}
fn default_agent_ttl() -> u64 {
    900
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Identity {
    #[serde(default = "default_uid_auth")]
    pub uid_authority: String,
    #[serde(default = "default_pool")]
    pub uid_pool: [u32; 2],
    #[serde(default)]
    pub internal_issuers: Vec<String>,
}

fn default_uid_auth() -> String {
    "lease".into()
}
fn default_pool() -> [u32; 2] {
    [500000, 999999]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mount {
    pub id: String,
    pub fs: String,
    #[serde(default = "default_root")]
    pub root: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub requires_trust_mark: Option<String>,
    #[serde(default)]
    pub windows: Option<MountHint>,
    #[serde(default)]
    pub mac: Option<MountHint>,
    #[serde(default)]
    pub read_only: bool,
}

fn default_root() -> String {
    "/".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MountHint {
    #[serde(default)]
    pub drive: Option<String>,
    #[serde(default)]
    pub dir: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncryptionHint {
    pub root: String,
    pub require: bool,
    pub alg: String,
    pub kek_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Revocation {
    #[serde(default)]
    pub feeds: Vec<String>,
    #[serde(default)]
    pub ssf_stream: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrangeFsMetadata {
    pub client_profile_uri: String,
    pub profile_signing_jwks_uri: String,
    pub enrollment_endpoint: String,
    #[serde(default)]
    pub file_system_names: Vec<String>,
    #[serde(default)]
    pub organization_name: Option<String>,
    #[serde(default)]
    pub allowed_server_names: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WellKnownPointer {
    pub entity_id: String,
}

pub fn parse_profile(value: &serde_json::Value) -> crate::error::Result<ClientProfile> {
    let p: ClientProfile = serde_json::from_value(value.clone())?;
    Ok(p)
}

pub fn version_less(a: &str, b: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.split(|c: char| !c.is_ascii_digit())
            .filter(|p| !p.is_empty())
            .filter_map(|p| p.parse().ok())
            .collect()
    };
    let mut aa = parse(a);
    let mut bb = parse(b);
    let n = aa.len().max(bb.len());
    aa.resize(n, 0);
    bb.resize(n, 0);
    aa < bb
}
