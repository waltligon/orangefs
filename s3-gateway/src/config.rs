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
    /// Serve HTTPS natively (rustls).  Omit for plain HTTP (local/internal dev).
    #[serde(default)]
    pub tls: Option<TlsConfig>,
    /// Signed /.well-known/revoked-subjects feed polled in the background.
    #[serde(default)]
    pub revocation: Option<RevocationFeedConfig>,
    /// Optional 64 KiB-chunk AES-256-GCM encrypted objects (OFS-ENC-v1).
    #[serde(default)]
    pub encryption: Option<EncryptionConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    /// PEM certificate chain (leaf first).
    pub cert_file: PathBuf,
    /// PEM private key (PKCS#8, PKCS#1 or SEC1).  Must be mode 0600.
    pub key_file: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JwksConfig {
    /// http(s) URL of the issuer's JWKS (or OpenID Federation signed_jwks_uri).
    pub url: String,
    /// PEM CA bundle for an https URL (default: public web PKI roots).
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
    #[serde(default = "default_jwks_refresh")]
    pub refresh_secs: u64,
    /// The response is a JWS (typ jwk-set+jwt) signed by `signing_keys`.
    #[serde(default)]
    pub signed: bool,
    #[serde(default)]
    pub signing_keys: Vec<PathBuf>,
    /// Expected `iss` of a signed JWKS.
    #[serde(default)]
    pub issuer: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevocationFeedConfig {
    /// URL of the signed revoked-subjects feed (typ trustedge-revoked-subjects+jwt).
    pub feed_url: String,
    /// Expected feed `iss` (when omitted any issuer signed by a trusted key is accepted).
    #[serde(default)]
    pub issuer: Option<String>,
    /// PEM or JWK public keys allowed to sign the feed.
    pub trusted_keys: Vec<PathBuf>,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
    #[serde(default = "default_poll")]
    pub poll_secs: u64,
    #[serde(default = "default_leeway")]
    pub leeway_secs: u64,
    /// Refuse to start when the first feed fetch does not verify.
    #[serde(default = "default_true")]
    pub require_initial: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncryptionConfig {
    /// File with the active 32-byte KEK (64 hex chars), mode 0600.
    pub kek_file: PathBuf,
    pub kek_id: String,
    /// Older KEKs still accepted for reading (rotation).
    #[serde(default)]
    pub previous: Vec<PreviousKek>,
    /// Buckets whose new objects are always encrypted.
    #[serde(default)]
    pub buckets: Vec<String>,
    /// Encrypt a single object when the request carries
    /// `x-amz-server-side-encryption: AES256`.
    #[serde(default = "default_true")]
    pub allow_request_header: bool,
    /// Plaintext chunk size for bucket/request encryption.  Omit (default)
    /// to derive it from the directory stripe: cs = strip_size - 16
    /// (65520 for the 64 KiB OrangeFS default).
    #[serde(default)]
    pub chunk_size: Option<usize>,
    /// Largest on-disk chunk (cs + 16) used when deriving cs from a stripe;
    /// larger stripes are split into equal sub-chunks.  Default 1 MiB,
    /// allowed 4 KiB ..= 16 MiB.
    #[serde(default = "default_max_chunk")]
    pub max_chunk_size: u64,
}

fn default_max_chunk() -> u64 {
    crate::enc::DEFAULT_MAX_ON_DISK_CHUNK
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviousKek {
    pub kek_id: String,
    pub kek_file: PathBuf,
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
    /// PEM (or JWK) public key of the trusted token issuer (Ed25519, P-256 or RSA).
    #[serde(default)]
    pub jwt_public_key: Option<PathBuf>,
    /// Issuer keys fetched (and refreshed) from a JWKS URL.
    #[serde(default)]
    pub jwks: Option<JwksConfig>,
    /// Accepted JWT algorithms: "EdDSA", "ES256" and/or "RS256".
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
fn default_jwks_refresh() -> u64 {
    300
}
fn default_poll() -> u64 {
    30
}
fn default_leeway() -> u64 {
    60
}
fn default_true() -> bool {
    true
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
        if self.sts.jwt_public_key.is_none() && self.sts.jwks.is_none() {
            anyhow::bail!("sts: configure jwt_public_key and/or [sts.jwks]");
        }
        if let Some(j) = &self.sts.jwks {
            if j.refresh_secs == 0 {
                anyhow::bail!("sts.jwks.refresh_secs must be >= 1");
            }
        }
        if let Some(r) = &self.revocation {
            if r.poll_secs == 0 || r.trusted_keys.is_empty() {
                anyhow::bail!("revocation: poll_secs must be >= 1 and trusted_keys must not be empty");
            }
        }
        if let Some(e) = &self.encryption {
            use crate::enc;
            if !(enc::MIN_ON_DISK_CHUNK..=enc::MAX_ON_DISK_CEILING).contains(&e.max_chunk_size) {
                anyhow::bail!(
                    "encryption.max_chunk_size must be {}..={} bytes",
                    enc::MIN_ON_DISK_CHUNK,
                    enc::MAX_ON_DISK_CEILING
                );
            }
            if let Some(cs) = e.chunk_size {
                if !enc::valid_cs(cs) {
                    anyhow::bail!("encryption.chunk_size must be {}..={}", enc::MIN_CS, enc::MAX_CS);
                }
            }
            if e.buckets.iter().any(|b| b.is_empty() || b.contains('/')) {
                anyhow::bail!("encryption.buckets must be plain bucket names");
            }
        }
        if !self.orangefs.root.starts_with('/') {
            anyhow::bail!("orangefs.root must be an absolute path inside the file system");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn example_config_parses() {
        let c: super::Config = toml::from_str(include_str!("../gateway.example.toml")).unwrap();
        assert!(c.tls.is_some() && c.sts.jwks.is_some() && c.revocation.is_some() && c.encryption.is_some());
        c.validate().unwrap();
    }
}
