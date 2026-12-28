//! Sidecar configuration (TOML).

use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Legacy mode: OrangeFS server fs.conf, whose RevokedKeyIDs line is rewritten.
    /// Set exactly one of `orangefs_config` or `revoked_key_ids_file`.
    #[serde(default)]
    pub orangefs_config: Option<PathBuf>,
    /// Recommended multi-node mode: dedicated revoked-kid list outside fs.conf,
    /// named by `RevokedKeyIDsFile` in the server's fs.conf. fs.conf is never touched.
    #[serde(default)]
    pub revoked_key_ids_file: Option<PathBuf>,
    /// pvfs2-server PID file (written by `pvfs2-server -p`).
    pub server_pid_file: PathBuf,
    /// JSON or TOML map of federated subject -> OrangeFS kid(s).
    pub subject_kid_map: PathBuf,
    /// Keep revoked kids already present in the target (fs.conf RevokedKeyIDs or
    /// the revoked_key_ids_file), including static/manual entries. Default true.
    #[serde(default = "default_true")]
    pub preserve_existing_revoked: bool,
    /// Default poll interval for feeds (seconds).
    #[serde(default = "default_poll")]
    pub poll_interval_secs: u64,
    /// Allowed clock skew when checking iat/exp (seconds).
    #[serde(default = "default_leeway")]
    pub clock_skew_secs: u64,
    /// Optional state file remembering subjects revoked by SSF push, so they
    /// survive a sidecar restart.
    #[serde(default)]
    pub state_file: Option<PathBuf>,
    /// Optional local HTTP bind address for SSF push delivery (POST /ssf/events).
    #[serde(default)]
    pub ssf_listen: Option<String>,
    /// Trusted keys for SSF/CAEP SET verification (PEM or JWK files).
    #[serde(default)]
    pub ssf_trusted_keys: Vec<PathBuf>,
    /// Optional expected issuer for SETs.
    #[serde(default)]
    pub ssf_issuer: Option<String>,
    /// Optional expected audience for SETs.
    #[serde(default)]
    pub ssf_audience: Option<String>,
    /// Send SIGHUP even when the pid file's process does not look like pvfs2-server.
    #[serde(default)]
    pub allow_any_pid_process: bool,
    #[serde(default)]
    pub feeds: Vec<FeedConfig>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct FeedConfig {
    pub url: String,
    /// Trusted public keys (PEM or JWK) for this feed's signatures.
    #[serde(default, alias = "trusted_keys")]
    pub trusted_key_files: Vec<PathBuf>,
    /// Expected `iss` of the feed. Strongly recommended.
    #[serde(default)]
    pub issuer: Option<String>,
    #[serde(default)]
    pub poll_interval_secs: Option<u64>,
}

fn default_true() -> bool {
    true
}
fn default_poll() -> u64 {
    30
}
fn default_leeway() -> u64 {
    60
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read config {}: {e}", path.display()))?;
        let mut c: Config = toml::from_str(&text).map_err(|e| format!("invalid config: {e}"))?;
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        let fix = |p: &mut PathBuf| {
            if p.is_relative() {
                *p = base.join(&*p);
            }
        };
        if let Some(p) = c.orangefs_config.as_mut() {
            fix(p);
        }
        if let Some(p) = c.revoked_key_ids_file.as_mut() {
            fix(p);
        }
        match (c.orangefs_config.is_some(), c.revoked_key_ids_file.is_some()) {
            (true, false) | (false, true) => {}
            (false, false) => {
                return Err("configure exactly one of revoked_key_ids_file (recommended for multi-node clusters) or orangefs_config (legacy)".into())
            }
            (true, true) => {
                return Err("configure only one of revoked_key_ids_file or orangefs_config, not both".into())
            }
        }
        fix(&mut c.server_pid_file);
        fix(&mut c.subject_kid_map);
        if let Some(s) = c.state_file.as_mut() {
            fix(s);
        }
        for f in c.feeds.iter_mut() {
            for k in f.trusted_key_files.iter_mut() {
                fix(k);
            }
            if f.trusted_key_files.is_empty() {
                return Err(format!("feed {} has no trusted_key_files", f.url));
            }
        }
        for k in c.ssf_trusted_keys.iter_mut() {
            fix(k);
        }
        if c.ssf_listen.is_some() && c.ssf_trusted_keys.is_empty() {
            return Err("ssf_listen is set but ssf_trusted_keys is empty".into());
        }
        if c.feeds.is_empty() && c.ssf_listen.is_none() {
            return Err("nothing to do: configure at least one feed or ssf_listen".into());
        }
        Ok(c)
    }
}
