//! Authorization.  The trait is the plug-in point for TrustEdge AuthZEN.

use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct Identity {
    /// Certificate subject CN, the same name pki mode feeds to LDAP.
    pub cn: String,
    pub uid: u32,
    pub groups: Vec<u32>,
    pub fingerprint: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Read,
    Write,
    Admin,
}

pub trait Authorizer: Send + Sync {
    fn allow(&self, id: &Identity, fs_id: u32, kek_id: &str, action: Action) -> bool;
}

#[derive(Clone, Debug, Default)]
pub struct KeyPolicy {
    pub readers: HashSet<u32>,
    pub writers: HashSet<u32>,
}

/// Group policy loaded from a file that mirrors the LDAP groups the OrangeFS
/// server already uses for pki mapping.
///
/// identity map lines:  `<cn> <uid> <gid>[,<gid>...]`
/// policy lines:        `<fs_id> <kek_id> readers=<gid>,... writers=<gid>,...`
pub struct GroupAuthorizer {
    policies: RwLock<HashMap<(u32, String), KeyPolicy>>,
    admins: HashSet<String>,
}

impl GroupAuthorizer {
    pub fn load(policy_file: &Path, admins: &[String]) -> Result<Self, String> {
        let policies = parse_policy(policy_file)?;
        Ok(Self {
            policies: RwLock::new(policies),
            admins: admins.iter().cloned().collect(),
        })
    }

    pub fn reload(&self, policy_file: &Path) -> Result<(), String> {
        let policies = parse_policy(policy_file)?;
        *self.policies.write() = policies;
        Ok(())
    }
}

impl Authorizer for GroupAuthorizer {
    fn allow(&self, id: &Identity, fs_id: u32, kek_id: &str, action: Action) -> bool {
        if action == Action::Admin {
            return self.admins.contains(&id.cn);
        }
        let pols = self.policies.read();
        let Some(p) = pols.get(&(fs_id, kek_id.to_string())) else {
            return false;
        };
        let writer = id.groups.iter().any(|g| p.writers.contains(g));
        match action {
            Action::Write => writer,
            Action::Read => writer || id.groups.iter().any(|g| p.readers.contains(g)),
            Action::Admin => false,
        }
    }
}

pub fn parse_policy_text(text: &str) -> Result<HashMap<(u32, String), KeyPolicy>, String> {
    let mut map = HashMap::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let fs: u32 = parts
            .next()
            .ok_or_else(|| format!("policy line {n}"))?
            .parse()
            .map_err(|_| format!("policy line {n}: fs"))?;
        let kek = parts
            .next()
            .ok_or_else(|| format!("policy line {n}: kek"))?
            .to_string();
        let mut pol = KeyPolicy::default();
        for p in parts {
            if let Some(r) = p.strip_prefix("readers=") {
                for g in r.split(',').filter(|s| !s.is_empty()) {
                    pol.readers
                        .insert(g.parse().map_err(|_| format!("policy line {n}: gid"))?);
                }
            } else if let Some(w) = p.strip_prefix("writers=") {
                for g in w.split(',').filter(|s| !s.is_empty()) {
                    pol.writers
                        .insert(g.parse().map_err(|_| format!("policy line {n}: gid"))?);
                }
            } else {
                return Err(format!("policy line {n}: unknown field"));
            }
        }
        map.insert((fs, kek), pol);
    }
    Ok(map)
}

fn parse_policy(path: &Path) -> Result<HashMap<(u32, String), KeyPolicy>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    parse_policy_text(&text)
}

pub struct IdentityMap {
    path: PathBuf,
    inner: RwLock<HashMap<String, (u32, Vec<u32>)>>,
    gen: std::sync::atomic::AtomicU64,
}

impl IdentityMap {
    pub fn load(path: &Path) -> Result<Self, String> {
        let m = Self {
            path: path.to_path_buf(),
            inner: RwLock::new(HashMap::new()),
            gen: std::sync::atomic::AtomicU64::new(0),
        };
        m.reload()?;
        Ok(m)
    }

    pub fn generation(&self) -> u64 {
        self.gen.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn reload(&self) -> Result<(), String> {
        let r = self.reload_inner();
        self.gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        r
    }

    fn reload_inner(&self) -> Result<(), String> {
        let text = std::fs::read_to_string(&self.path).map_err(|e| e.to_string())?;
        let mut map = HashMap::new();
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut p = line.split_whitespace();
            let cn = p.next().ok_or_else(|| format!("map line {n}"))?.to_string();
            let uid: u32 = p
                .next()
                .ok_or_else(|| format!("map line {n}"))?
                .parse()
                .map_err(|_| format!("map line {n}"))?;
            let gids = p.next().unwrap_or("");
            let mut groups = Vec::new();
            for g in gids.split(',').filter(|s| !s.is_empty()) {
                groups.push(g.parse().map_err(|_| format!("map line {n}"))?);
            }
            map.insert(cn, (uid, groups));
        }
        *self.inner.write() = map;
        Ok(())
    }

    pub fn lookup(&self, cn: &str) -> Option<(u32, Vec<u32>)> {
        self.inner.read().get(cn).cloned()
    }
}

pub struct Revocation {
    path: Option<PathBuf>,
    /// CN or hex fingerprint
    set: RwLock<HashSet<String>>,
    pub poll: Duration,
    last: RwLock<Instant>,
    failed: std::sync::atomic::AtomicBool,
}

impl Revocation {
    pub fn new(path: Option<PathBuf>, poll_ms: u64) -> Self {
        let r = Self {
            path,
            set: RwLock::new(HashSet::new()),
            poll: Duration::from_millis(poll_ms.max(100)),
            last: RwLock::new(Instant::now() - Duration::from_secs(3600)),
            failed: std::sync::atomic::AtomicBool::new(false),
        };
        let _ = r.reload();
        r
    }

    pub fn reload(&self) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.failed.store(true, std::sync::atomic::Ordering::Release);
                return Err("revocation file missing".into());
            }
            Err(e) => {
                self.failed.store(true, std::sync::atomic::Ordering::Release);
                return Err(e.to_string());
            }
        };
        let mut set = HashSet::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            set.insert(line.to_string());
        }
        *self.set.write() = set;
        *self.last.write() = Instant::now();
        self.failed.store(false, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    pub fn maybe_reload(&self) {
        if self.last.read().elapsed() >= self.poll {
            let _ = self.reload();
        }
    }

    pub fn is_revoked(&self, id: &Identity) -> bool {
        // Reload happens on a background task, never on the request path.
        // A configured file that cannot be read fails closed.
        if self.path.is_some() && self.failed.load(std::sync::atomic::Ordering::Acquire) {
            return true;
        }
        let set = self.set.read();
        if set.contains(&id.cn) {
            return true;
        }
        let _ = id;
        let fp = hex::encode(id.fingerprint);
        set.contains(&fp)
    }
}

/// Placeholder that records the AuthZEN shape.  Not wired in v1.
#[allow(dead_code)]
pub struct AuthZenAuthorizer {
    pub endpoint: String,
}

impl Authorizer for AuthZenAuthorizer {
    fn allow(&self, _id: &Identity, _fs_id: u32, _kek_id: &str, _action: Action) -> bool {
        false
    }
}

pub type SharedAuthz = Arc<dyn Authorizer>;
