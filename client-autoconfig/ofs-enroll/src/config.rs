use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollConfig {
    pub listen: String,
    pub data_dir: PathBuf,
    pub entity_id: String,
    pub organization_name: String,
    pub enrollment_audience: String,
    pub profile_id: String,
    #[serde(default = "default_pool")]
    pub uid_pool: [u32; 2],
    #[serde(default = "default_gid")]
    pub base_gid: u32,
    #[serde(default = "default_cert_ttl")]
    pub cert_ttl_secs: u64,
    pub allowed_issuers: Vec<IssuerConfig>,
    #[serde(default)]
    pub ldap: Option<LdapConfig>,
    pub kid_map_path: PathBuf,
    #[serde(default)]
    pub profile_toml: Option<PathBuf>,
    #[serde(default)]
    pub trust_anchor_id: Option<String>,
    #[serde(default = "default_profile_ttl")]
    pub profile_ttl_secs: i64,
}

fn default_pool() -> [u32; 2] {
    [500000, 999999]
}
fn default_gid() -> u32 {
    500000
}
fn default_cert_ttl() -> u64 {
    28800
}
fn default_profile_ttl() -> i64 {
    86400
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssuerConfig {
    pub issuer: String,
    pub jwks_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LdapConfig {
    pub url: String,
    pub bind_dn: String,
    pub bind_password: String,
    pub people_dn: String,
    pub groups_dn: String,
}

impl EnrollConfig {
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Ok(toml::from_str(&text)?)
    }
}
