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
    #[serde(default)]
    pub audit_strict: bool,
    /// SHA-256 fingerprints of replica certificates, hex.  CN prefixes are not used.
    #[serde(default)]
    pub replica_pins: Vec<String>,
    /// SHA-256 fingerprints of admin certificates, hex.
    #[serde(default)]
    pub admin_pins: Vec<String>,
    #[serde(default = "default_cluster")]
    pub cluster_id: String,
    /// Ignored.  Bootstrap is the one-time `--bootstrap` command.
    #[serde(default)]
    pub bootstrap: bool,
    pub ldap: Option<LdapConfig>,
    /// Separate Raft listen address.  Defaults to the client port plus 1000.
    pub raft_listen: Option<String>,
    #[serde(default = "default_max_conn")]
    pub max_connections: usize,
    #[serde(default = "default_handshake_ms")]
    pub handshake_timeout_ms: u64,
    /// Snapshot after this many log entries.  Tests lower it to force install.
    #[serde(default = "default_snap_logs")]
    pub snapshot_logs: u64,
    /// Per-peer certificate pins and names for outbound Raft.
    #[serde(default)]
    pub peer_pins: Vec<PeerPin>,
    /// Rollback anchor file.  Keep it on different media from the store.
    /// Defaults to "<store path>.anchor" for the standalone store and
    /// "<audit_log>.anchor" otherwise.  Set to "" to disable.
    pub rollback_anchor: Option<PathBuf>,
    /// Root-key unseal backend: "file" (DEV-ONLY default), "separate_media",
    /// "tpm2" (fail-closed), or "tpm2_or_file" (tries TPM 2.0, falls back to file with warning).
    #[serde(default)]
    pub unseal_backend: Option<String>,
    /// Rollback anchor backend: "file" (default), "separate_media" (verifies st_dev != store),
    /// "tpm2" (TPM 2.0 NV monotonic counter, fail-closed), "tpm2_or_file", or "disabled".
    #[serde(default)]
    pub anchor_backend: Option<String>,
    /// Path to the separate per-version wrapping-key store (VWK).
    /// Defaults to "<store path>.wrapkeys" (outside the store directory).
    #[serde(default)]
    pub wrap_keys_path: Option<PathBuf>,
    /// TPM 2.0 TCTI string (e.g. "device:/dev/tpmrm0" or "swtpm:host=127.0.0.1,port=2321").
    #[serde(default)]
    pub tpm_tcti: Option<String>,
    /// Paths to TPM 2.0 sealed root key blobs (.pub and .priv) for unseal_backend = "tpm2".
    #[serde(default)]
    pub tpm_seal_pub: Option<PathBuf>,
    #[serde(default)]
    pub tpm_seal_priv: Option<PathBuf>,
    /// Optional PCR selection for TPM 2.0 root-key sealing (e.g. "sha256:0,7").
    #[serde(default)]
    pub tpm_pcr_list: Option<String>,
    /// TPM 2.0 NV index for the monotonic-counter rollback anchor (default "0x01500001").
    #[serde(default)]
    pub tpm_nv_index: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct PeerPin {
    pub id: u32,
    pub pin: String,
    /// TLS server name that must appear on the peer certificate.
    pub server_name: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct LdapConfig {
    pub url: String,
    pub bind_dn: Option<String>,
    pub bind_password: Option<String>,
    pub search_root: String,
    #[serde(default = "default_class")]
    pub search_class: String,
    #[serde(default = "default_attr")]
    pub search_attr: String,
    #[serde(default = "default_uid")]
    pub uid_attr: String,
    #[serde(default = "default_gid")]
    pub gid_attr: String,
    #[serde(default = "default_ldap_timeout")]
    pub timeout_ms: u64,
    #[serde(default = "default_ldap_stale")]
    pub max_staleness_ms: u64,
}

fn default_ldap_timeout() -> u64 {
    2000
}
fn default_ldap_stale() -> u64 {
    30_000
}

fn default_cluster() -> String { "ofs-key".into() }
fn default_class() -> String { "posixAccount".into() }
fn default_attr() -> String { "cn".into() }
fn default_uid() -> String { "uidNumber".into() }
fn default_gid() -> String { "gidNumber".into() }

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
fn default_max_conn() -> usize {
    4096
}
fn default_handshake_ms() -> u64 {
    5000
}
fn default_snap_logs() -> u64 {
    5000
}

impl Config {
    pub fn load(path: &std::path::Path) -> Result<Self, String> {
        let s = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        toml::from_str(&s).map_err(|e| e.to_string())
    }
}
