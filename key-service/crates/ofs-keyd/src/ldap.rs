//! LDAP identity lookup compatible with the server's pki mapping.
//!
//! The OrangeFS server searches `(&(objectClass=<class>)(<attr>=<cn>))` and
//! reads uidNumber and one gidNumber.  This module does the same search.
//! Results are refreshed in the background and never fetched on the request path.

use crate::config::LdapConfig;
use ldap3::{LdapConn, Scope, SearchEntry};
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

pub struct LdapCache {
    cfg: LdapConfig,
    map: RwLock<HashMap<String, (u32, Vec<u32>)>>,
}

impl LdapCache {
    pub fn new(cfg: LdapConfig) -> Self {
        Self {
            cfg,
            map: RwLock::new(HashMap::new()),
        }
    }

    pub fn lookup(&self, cn: &str) -> Option<(u32, Vec<u32>)> {
        self.map.read().get(cn).cloned()
    }

    pub fn refresh_cn(&self, cn: &str) -> Result<(), String> {
        let found = search(&self.cfg, cn)?;
        if let Some(v) = found {
            self.map.write().insert(cn.to_string(), v);
        }
        Ok(())
    }

    pub fn refresh_all_known(&self) {
        let names: Vec<String> = self.map.read().keys().cloned().collect();
        for cn in names {
            let _ = self.refresh_cn(&cn);
        }
    }
}

fn search(cfg: &LdapConfig, cn: &str) -> Result<Option<(u32, Vec<u32>)>, String> {
    let mut ldap = LdapConn::new(&cfg.url).map_err(|e| e.to_string())?;
    if let (Some(dn), Some(pw)) = (&cfg.bind_dn, &cfg.bind_password) {
        ldap.simple_bind(dn, pw).map_err(|e| e.to_string())?.success().map_err(|e| e.to_string())?;
    }
    let filter = format!("(&(objectClass={})({}={}))", cfg.search_class, cfg.search_attr, cn);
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
        // ldap3 sync starts its own runtime; keep it off tokio workers.
        let c = cache.clone();
        let _ = std::thread::spawn(move || c.refresh_all_known()).join();
    });
}
