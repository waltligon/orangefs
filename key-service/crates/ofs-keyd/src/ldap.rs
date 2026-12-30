//! LDAP identity lookup compatible with the server's pki mapping.
//!
//! Filters are RFC 4515 escaped.  Lookups never run on a tokio worker:
//! a cache miss uses spawn_blocking with a deadline.  One connection is
//! reused for background refresh.  Missing entries are negatively cached
//! and later evicted.  Entries older than max_staleness fail closed.

use crate::config::LdapConfig;
use ldap3::{LdapConn, LdapConnSettings, Scope, SearchEntry};
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone)]
struct Entry {
    uid: u32,
    groups: Vec<u32>,
    fetched: Instant,
    negative: bool,
}

pub struct LdapCache {
    cfg: LdapConfig,
    map: RwLock<HashMap<String, Entry>>,
    gen: std::sync::atomic::AtomicU64,
}

impl LdapCache {
    pub fn new(cfg: LdapConfig) -> Self {
        Self {
            cfg,
            map: RwLock::new(HashMap::new()),
            gen: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Bumped whenever an entry is added, changed, or removed.
    pub fn generation(&self) -> u64 {
        self.gen.load(std::sync::atomic::Ordering::Acquire)
    }

    fn bump(&self) {
        self.gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    pub fn lookup(&self, cn: &str) -> Option<(u32, Vec<u32>)> {
        let map = self.map.read();
        let e = map.get(cn)?;
        if e.fetched.elapsed() > Duration::from_millis(self.cfg.max_staleness_ms.max(1000)) {
            return None;
        }
        if e.negative {
            return None;
        }
        Some((e.uid, e.groups.clone()))
    }

    pub fn is_fresh_negative(&self, cn: &str) -> bool {
        let map = self.map.read();
        match map.get(cn) {
            Some(e) if e.negative && e.fetched.elapsed() <= Duration::from_millis(self.cfg.max_staleness_ms.max(1000)) => true,
            _ => false,
        }
    }

    pub fn refresh_cn(&self, cn: &str) -> Result<(), String> {
        match search_one(&self.cfg, cn) {
            Ok(Some((uid, groups))) => {
                self.map.write().insert(
                    cn.to_string(),
                    Entry {
                        uid,
                        groups,
                        fetched: Instant::now(),
                        negative: false,
                    },
                );
                self.bump();
                Ok(())
            }
            Ok(None) => {
                self.map.write().insert(
                    cn.to_string(),
                    Entry {
                        uid: 0,
                        groups: vec![],
                        fetched: Instant::now(),
                        negative: true,
                    },
                );
                self.bump();
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    pub fn refresh_all_known(&self) {
        let names: Vec<String> = self.map.read().keys().cloned().collect();
        let timeout = Duration::from_millis(self.cfg.timeout_ms.max(200));
        let settings = LdapConnSettings::new().set_conn_timeout(timeout);
        let mut conn = match LdapConn::with_settings(settings, &self.cfg.url) {
            Ok(c) => c,
            Err(_) => return,
        };
        if let (Some(dn), Some(pw)) = (&self.cfg.bind_dn, &self.cfg.bind_password) {
            if conn.simple_bind(dn, pw).and_then(|r| r.success()).is_err() {
                return;
            }
        }
        for cn in names {
            match search_on(&mut conn, &self.cfg, &cn) {
                Ok(Some((uid, groups))) => {
                    let changed = self.map.read().get(&cn).map(|e| e.negative || e.uid != uid || e.groups != groups).unwrap_or(true);
                    if changed {
                        self.bump();
                    }
                    self.map.write().insert(
                        cn,
                        Entry {
                            uid,
                            groups,
                            fetched: Instant::now(),
                            negative: false,
                        },
                    );
                }
                Ok(None) => {
                    // Deprovisioned: drop the positive entry.
                    self.map.write().remove(&cn);
                    self.bump();
                }
                Err(_) => {}
            }
        }
    }
}

/// RFC 4515 filter escaping.
pub fn escape_filter(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '*' => out.push_str("\\2a"),
            '(' => out.push_str("\\28"),
            ')' => out.push_str("\\29"),
            '\\' => out.push_str("\\5c"),
            '\0' => out.push_str("\\00"),
            _ => out.push(c),
        }
    }
    out
}

fn search_one(cfg: &LdapConfig, cn: &str) -> Result<Option<(u32, Vec<u32>)>, String> {
    let timeout = Duration::from_millis(cfg.timeout_ms.max(200));
    let settings = LdapConnSettings::new().set_conn_timeout(timeout);
    let mut ldap = LdapConn::with_settings(settings, &cfg.url).map_err(|e| e.to_string())?;
    ldap.with_timeout(timeout);
    if let (Some(dn), Some(pw)) = (&cfg.bind_dn, &cfg.bind_password) {
        ldap.simple_bind(dn, pw)
            .map_err(|e| e.to_string())?
            .success()
            .map_err(|e| e.to_string())?;
    }
    search_on(&mut ldap, cfg, cn)
}

fn search_on(ldap: &mut LdapConn, cfg: &LdapConfig, cn: &str) -> Result<Option<(u32, Vec<u32>)>, String> {
    let filter = format!(
        "(&(objectClass={})({}={}))",
        escape_filter(&cfg.search_class),
        cfg.search_attr,
        escape_filter(cn)
    );
    let (entries, _) = ldap
        .search(
            &cfg.search_root,
            Scope::Subtree,
            &filter,
            vec![cfg.uid_attr.as_str(), cfg.gid_attr.as_str()],
        )
        .map_err(|e| e.to_string())?
        .success()
        .map_err(|e| e.to_string())?;
    let Some(entry) = entries.into_iter().next() else {
        return Ok(None);
    };
    let entry = SearchEntry::construct(entry);
    let uid = entry
        .attrs
        .get(&cfg.uid_attr)
        .and_then(|v| v.first())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "missing uid".to_string())?;
    let mut groups = Vec::new();
    if let Some(vals) = entry.attrs.get(&cfg.gid_attr) {
        for g in vals {
            if let Ok(n) = g.parse() {
                groups.push(n);
            }
        }
    }
    if groups.is_empty() {
        return Err("missing gid".into());
    }
    Ok(Some((uid, groups)))
}

pub fn spawn_refresh(cache: Arc<LdapCache>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(2));
        let c = cache.clone();
        let _ = std::thread::spawn(move || c.refresh_all_known()).join();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filter_escape() {
        assert_eq!(escape_filter("a*b(c)d\\e"), "a\\2ab\\28c\\29d\\5ce");
    }
}
