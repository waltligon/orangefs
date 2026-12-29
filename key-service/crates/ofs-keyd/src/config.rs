use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    pub listen: String,
    pub cert: PathBuf,
    pub key: PathBuf,
    pub client_ca: PathBuf,
    /// DEV-ONLY file holding the 32-byte root key.  Production must use an
    /// HSM/TPM unseal backend.
    pub root_key_file: PathBuf,
    pub storage: StorageConfig,
    pub identity_map: PathBuf,
    pub policy_file: PathBuf,
    pub revocation_file: Option<PathBuf>,
    pub audit_log: PathBuf,
    #[serde(default = "default_workers")]
    pub workers: usize,
    #[serde(default = "default_rate")]
    pub rate_per_sec: u32,
    #[serde(default = "default_burst")]
    pub rate_burst: u32,
    #[serde(default = "default_audit_queue")]
    pub audit_queue: usize,
    #[serde(default = "default_revoke_poll")]
    pub revocation_poll_ms: u64,
    #[serde(default)]
    pub replica_id: u32,
    #[serde(default = "default_quorum")]
    pub quorum: usize,
    #[serde(default)]
    pub peers: Vec<Peer>,
    /// Replica client certificate used for peer mTLS.  Defaults to `cert`.
    pub replica_cert: Option<PathBuf>,
    pub replica_key: Option<PathBuf>,
    #[serde(default)]
    pub admin_ids: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Peer {
    pub id: u32,
    pub addr: String,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(tag = "kind")]
pub enum StorageConfig {
    /// Directory of sealed records.  Used when another organization hosts
    /// the service and OrangeFS trove is not available.
    #[serde(rename = "standalone")]
    Standalone { path: PathBuf },
    /// Unix socket of pvfs2-keydb.  The socket peer must be this process.
    #[serde(rename = "trove")]
    Trove { socket: PathBuf, fs_id: u32 },
}

fn default_workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
}
fn default_rate() -> u32 {
    50_000
}
fn default_burst() -> u32 {
    100_000
}
fn default_audit_queue() -> usize {
    262_144
}
fn default_revoke_poll() -> u64 {
    1000
}
fn default_quorum() -> usize {
    1
}

impl Config {
    pub fn load(path: &std::path::Path) -> Result<Self, String> {
        let s = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        toml::from_str(&s).map_err(|e| e.to_string())
    }
}
