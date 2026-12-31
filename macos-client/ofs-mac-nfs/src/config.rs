//! Configuration file for ofs-mac-nfs.
//!
//! A tiny "key = value" format (no external parser dependency):
//!
//!   listen = 127.0.0.1:20490      # must be a loopback address
//!   read_only = false
//!   uid = 1000                    # OrangeFS credential uid (default: daemon user)
//!   gid = 1000
//!   client_key = /path/to/client-key.pem
//!   issuer_host = client-host     # "C:<host>" alias in the server keystore
//!   cred_ttl = 3600
//!   io_threads = 1                # bounded blocking pool for libpvfs2 calls
//!
//!   [export fs1]
//!   backend = local
//!   path = /Users/user/ofs-test/fs1
//!
//!   [export fs2]
//!   backend = orangefs
//!   tabfile = /etc/pvfs2tab       # optional; sets PVFS2TAB_FILE
//!   fs = /mnt/orangefs2           # local mount path from the tabfile, or numeric fs id
//!
//! Each export name becomes /<name> in the mount path and ~/OrangeFS/<name>.
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub enum ExportSpec {
    Local { path: PathBuf },
    OrangeFs { tabfile: Option<PathBuf>, fs: Option<String> },
}

#[derive(Debug, Clone)]
pub struct ExportCfg {
    pub name: String,
    pub spec: ExportSpec,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    pub read_only: bool,
    pub uid: u32,
    pub gid: u32,
    pub client_key: Option<PathBuf>,
    pub client_cert: Option<PathBuf>,
    pub issuer_host: Option<String>,
    pub signing_alg: Option<String>,
    pub cred_ttl: u32,
    pub cred_refresh: bool,
    pub kek_ring: Option<PathBuf>,
    pub kek_file: Option<PathBuf>,
    pub io_threads: usize,
    /// File holding the per-install handle key (created on first start).
    pub handle_key: Option<PathBuf>,
    /// Local uid allowed to use the loopback listener, besides root.
    /// Default: the uid running the daemon.
    pub allow_uid: u32,
    /// Refuse loopback clients owned by other local users (default true).
    pub caller_check: bool,
    /// Optional per-user Unix domain socket path (mode 0600, kernel-verified
    /// getpeereid / SO_PEERCRED).
    pub unix_socket: Option<PathBuf>,
    /// Optional path where a per-session 128-bit random mount capability token
    /// is written (mode 0600).  When set, MOUNTPROC3_MNT requires /<token>/<export>
    /// and MOUNTPROC3_EXPORT hides exports.
    pub mount_token_file: Option<PathBuf>,
    pub exports: Vec<ExportCfg>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            listen: "127.0.0.1:20490".parse().unwrap(),
            read_only: false,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            client_key: None,
            client_cert: None,
            issuer_host: None,
            signing_alg: None,
            cred_ttl: 3600,
            cred_refresh: true,
            kek_ring: None,
            kek_file: None,
            io_threads: 1,
            handle_key: None,
            allow_uid: unsafe { libc::getuid() },
            caller_check: true,
            unix_socket: None,
            mount_token_file: None,
            exports: Vec::new(),
        }
    }
}

pub fn valid_export_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n != "."
        && n != ".."
        && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

fn parse_bool(v: &str) -> Result<bool, String> {
    match v {
        "true" | "yes" | "1" | "on" => Ok(true),
        "false" | "no" | "0" | "off" => Ok(false),
        _ => Err(format!("invalid boolean '{v}'")),
    }
}

pub fn parse(text: &str) -> Result<Config, String> {
    let mut cfg = Config::default();
    let mut section: Option<(String, BTreeMap<String, String>)> = None;
    let mut sections: Vec<(String, BTreeMap<String, String>)> = Vec::new();
    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if let Some(s) = section.take() {
                sections.push(s);
            }
            let inner = line
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .ok_or_else(|| format!("line {}: malformed section", lineno + 1))?
                .trim();
            let name = inner
                .strip_prefix("export ")
                .or_else(|| inner.strip_prefix("export\t"))
                .ok_or_else(|| format!("line {}: expected [export <name>]", lineno + 1))?
                .trim()
                .trim_matches('"')
                .to_string();
            section = Some((name, BTreeMap::new()));
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| format!("line {}: expected key = value", lineno + 1))?;
        let k = k.trim().to_string();
        let v = v.trim().trim_matches('"').to_string();
        if let Some((_, map)) = section.as_mut() {
            map.insert(k, v);
            continue;
        }
        match k.as_str() {
            "listen" => cfg.listen = v.parse().map_err(|_| format!("line {}: invalid listen address", lineno + 1))?,
            "read_only" => cfg.read_only = parse_bool(&v)?,
            "uid" => cfg.uid = v.parse().map_err(|_| format!("line {}: invalid uid", lineno + 1))?,
            "gid" => cfg.gid = v.parse().map_err(|_| format!("line {}: invalid gid", lineno + 1))?,
            "client_key" => cfg.client_key = Some(PathBuf::from(v)),
            "client_cert" => cfg.client_cert = Some(PathBuf::from(v)),
            "issuer_host" => cfg.issuer_host = Some(v),
            "signing_alg" => cfg.signing_alg = Some(v),
            "cred_ttl" => cfg.cred_ttl = v.parse().map_err(|_| format!("line {}: invalid cred_ttl", lineno + 1))?,
            "cred_refresh" => cfg.cred_refresh = parse_bool(&v)?,
            "kek_ring" => cfg.kek_ring = Some(PathBuf::from(v)),
            "kek_file" => cfg.kek_file = Some(PathBuf::from(v)),
            "handle_key" => cfg.handle_key = Some(PathBuf::from(v)),
            "allow_uid" => cfg.allow_uid = v.parse().map_err(|_| format!("line {}: invalid allow_uid", lineno + 1))?,
            "caller_check" => cfg.caller_check = parse_bool(&v)?,
            "unix_socket" => cfg.unix_socket = Some(PathBuf::from(v)),
            "mount_token_file" => cfg.mount_token_file = Some(PathBuf::from(v)),
            "io_threads" => cfg.io_threads = v.parse().map_err(|_| format!("line {}: invalid io_threads", lineno + 1))?,
            "security" => {
                if !matches!(v.as_str(), "none" | "key" | "pki") {
                    return Err(format!("line {}: security must be none, key, or pki", lineno + 1));
                }
            }
            // Read by ofs-mount.sh; the daemon itself does not mount.
            "mount_base" => {}
            _ => return Err(format!("line {}: unknown key '{k}'", lineno + 1)),
        }
    }
    if let Some(s) = section.take() {
        sections.push(s);
    }
    for (name, map) in sections {
        let backend = map.get("backend").map(|s| s.as_str()).unwrap_or("local");
        let spec = match backend {
            "local" => ExportSpec::Local {
                path: PathBuf::from(map.get("path").ok_or_else(|| format!("export {name}: local backend needs path"))?),
            },
            "orangefs" => ExportSpec::OrangeFs {
                tabfile: map.get("tabfile").map(PathBuf::from),
                fs: map.get("fs").cloned(),
            },
            other => return Err(format!("export {name}: unknown backend '{other}'")),
        };
        for k in map.keys() {
            if !matches!(k.as_str(), "backend" | "path" | "tabfile" | "fs") {
                return Err(format!("export {name}: unknown key '{k}'"));
            }
        }
        cfg.exports.push(ExportCfg { name, spec });
    }
    cfg.validate()?;
    Ok(cfg)
}

impl Config {
    pub fn validate(&self) -> Result<(), String> {
        if !self.listen.ip().is_loopback() {
            return Err(format!(
                "listen address {} is not loopback; ofs-mac-nfs only serves 127.0.0.1/::1",
                self.listen
            ));
        }
        if self.exports.is_empty() {
            return Err("no exports configured".into());
        }
        let mut seen = std::collections::HashSet::new();
        for e in &self.exports {
            if !valid_export_name(&e.name) {
                return Err(format!("invalid export name '{}'", e.name));
            }
            if !seen.insert(e.name.clone()) {
                return Err(format!("duplicate export name '{}'", e.name));
            }
        }
        if self.io_threads != 1 {
            return Err("io_threads must be 1; concurrent libpvfs2 calls are unsafe on Darwin".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multi_export_config() {
        let c = parse(
            "listen = 127.0.0.1:0
mount_base = /tmp/OrangeFS
[export fs1]
backend = local
path = /tmp/a
[export fs2]
backend = orangefs
fs = 1234
",
        )
        .unwrap();
        assert_eq!(c.exports.len(), 2);
        assert_eq!(c.exports[0].name, "fs1");
        assert!(matches!(c.exports[1].spec, ExportSpec::OrangeFs { .. }));
    }

    #[test]
    fn rejects_non_loopback_listen() {
        let e = parse("listen = 0.0.0.0:2049
[export fs1]
path = /tmp/a
").unwrap_err();
        assert!(e.contains("loopback"), "{e}");
    }

    #[test]
    fn rejects_bad_and_duplicate_names() {
        assert!(parse("[export ../x]
path = /tmp
").is_err());
        assert!(parse("[export a/b]
path = /tmp
").is_err());
        assert!(parse("[export a]
path = /tmp
[export a]
path = /tmp
").is_err());
    }
}
