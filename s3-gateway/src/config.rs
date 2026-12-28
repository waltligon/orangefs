//! Gateway configuration (TOML).
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// host:port to listen on, e.g. "127.0.0.1:3620"
    pub listen: String,
    #[serde(default = "default_region")]
    pub region: String,
    pub orangefs: OrangeFsConfig,
    pub sts: StsConfig,
    /// Federated subject -> OrangeFS identity.  uid/gid 0 are refused.
    #[serde(default)]
    pub identity: Vec<IdentityMap>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrangeFsConfig {
    /// Directory inside the OrangeFS file system that holds the buckets.
    #[serde(default = "default_root")]
    pub root: String,
    /// Host client private key used to sign per-user credentials
    /// (key-based security).  Must be mode 0600.
    pub client_key: Option<PathBuf>,
    /// Alias the servers' keystore has for this host ("C:<issuer_host>");
    /// defaults to the hostname.
    pub issuer_host: Option<String>,
    /// Lifetime of the signed OrangeFS credentials the gateway issues.
    #[serde(default = "default_cred_ttl")]
    pub credential_ttl_secs: u32,
    /// Size of the bounded blocking pool that runs libpvfs2 calls.
    #[serde(default = "default_threads")]
    pub blocking_threads: usize,
    /// I/O chunk size for PVFS_sys_io (1-4 MiB recommended).
    #[serde(default = "default_chunk")]
    pub io_chunk_bytes: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StsConfig {
    /// File holding the gateway master key (hex, >= 32 bytes).  Every
    /// gateway behind one load balancer uses the same key, so a session
    /// minted by one verifies on all of them.
    pub master_key_file: PathBuf,
    pub jwt_issuer: String,
    pub jwt_audience: String,
    /// PEM public key of the trusted token issuer (Ed25519 or RSA).
    pub jwt_public_key: PathBuf,
    /// Accepted JWT algorithms: "EdDSA" and/or "RS256".
    #[serde(default = "default_algs")]
    pub jwt_algorithms: Vec<String>,
    /// Newline-separated revoked subjects; re-read when it changes and
    /// checked on every STS call AND every S3 request.
    pub revoked_subjects_file: Option<PathBuf>,
    #[serde(default = "default_session")]
    pub default_session_secs: u64,
    #[serde(default = "default_session")]
    pub max_session_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityMap {
    pub subject: String,
    pub uid: u32,
    pub gid: u32,
}

fn default_region() -> String {
    "us-east-1".into()
}
fn default_root() -> String {
    "/".into()
}
fn default_cred_ttl() -> u32 {
    3600
}
fn default_threads() -> usize {
    8
}
fn default_chunk() -> usize {
    4 * 1024 * 1024
}
fn default_algs() -> Vec<String> {
    vec!["EdDSA".into()]
}
fn default_session() -> u64 {
    3600
}

impl Config {
    pub fn load(path: &str) -> anyhow::Result<Config> {
        let text = std::fs::read_to_string(path)?;
        let cfg: Config = toml::from_str(&text)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        for m in &self.identity {
            if m.uid == 0 || m.gid == 0 {
                anyhow::bail!("identity map for subject {:?} maps to uid/gid 0; refusing", m.subject);
            }
        }
        if !(64 * 1024..=64 * 1024 * 1024).contains(&self.orangefs.io_chunk_bytes) {
            anyhow::bail!("io_chunk_bytes must be between 64 KiB and 64 MiB");
        }
        if self.orangefs.blocking_threads == 0 || self.orangefs.blocking_threads > 256 {
            anyhow::bail!("blocking_threads must be 1..=256");
        }
        if self.sts.max_session_secs < 900 || self.sts.default_session_secs < 900 {
            anyhow::bail!("session lifetimes must be >= 900 s");
        }
        if !self.orangefs.root.starts_with('/') {
            anyhow::bail!("orangefs.root must be an absolute path inside the file system");
        }
        Ok(())
    }
}
