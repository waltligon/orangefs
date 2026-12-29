use crate::authz::{Authorizer, Identity, IdentityMap, Revocation};
use crate::audit::Audit;
use crate::store::Store;
use crate::unseal::Unseal;
use arc_swap::ArcSwap;
use ofs_key_proto::{unseal_record, KIND_KEK};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use zeroize::Zeroize;

#[derive(Clone)]
pub struct KekVersion {
    pub version: u32,
    pub kek: [u8; 32],
}

impl Drop for KekVersion {
    fn drop(&mut self) {
        self.kek.zeroize();
    }
}

#[derive(Default)]
pub struct KeyTable {
    /// (fs_id, kek_id) -> versions sorted by version, last is current
    /// Each version list is shared between table generations, so publishing
    /// one new version copies only that KEK's list, not the whole table.
    /// KekVersion zeroizes itself on drop.
    pub keys: HashMap<(u32, String), Arc<Vec<KekVersion>>>,
}

pub struct RateBucket {
    pub tokens: f64,
    pub last: Instant,
}

pub struct Service {
    pub store: Arc<dyn Store>,
    pub unseal: Arc<dyn Unseal>,
    pub root: [u8; 32],
    pub keys: Arc<ArcSwap<KeyTable>>,
    pub authz: Arc<dyn Authorizer>,
    pub ids: Arc<IdentityMap>,
    pub revocation: Arc<Revocation>,
    pub audit: Audit,
    pub rate_per_sec: f64,
    pub rate_burst: f64,
    pub rates: Vec<Mutex<HashMap<String, RateBucket>>>,
    pub admin_ids: Vec<String>,
    pub replica_id: u32,
    pub quorum: usize,
    pub peers: Vec<crate::config::Peer>,
    pub replica_tls: Option<Arc<rustls::ClientConfig>>,
    pub fs_hint: u32,
    pub inflight: AtomicU64,
    pub unwraps: AtomicU64,
    pub raft: tokio::sync::OnceCell<openraft::Raft<crate::consensus::TypeConfig>>,
    pub replica_pins: Vec<String>,
    pub admin_pins: Vec<String>,
    pub cluster_id: String,
    pub root_fp: String,
    pub policy_text: Arc<arc_swap::ArcSwap<String>>,
    pub policy_map: Arc<arc_swap::ArcSwap<HashMap<(u32, String), crate::authz::KeyPolicy>>>,
    pub revoked_set: Arc<arc_swap::ArcSwap<std::collections::BTreeSet<String>>>,
    pub ldap: Option<Arc<crate::ldap::LdapCache>>,
    pub cluster_peers: Vec<(u64, String)>,
    pub raft_peers: HashMap<u64, crate::consensus::PeerTarget>,
}

impl Service {
    pub fn shard(&self, cn: &str) -> &Mutex<HashMap<String, RateBucket>> {
        let mut h = 0u64;
        for b in cn.as_bytes() {
            h = h.wrapping_mul(16777619) ^ (*b as u64);
        }
        &self.rates[(h as usize) % self.rates.len()]
    }

    pub fn allow_rate(&self, cn: &str) -> bool {
        self.allow_rate_n(cn, 1.0)
    }

    /// Charge `n` tokens.  A batch of `n` items costs `n` tokens.
    ///
    /// A request is admitted when the bucket holds `min(n, burst)` tokens
    /// and is then charged all `n`, so the balance can go negative.  A
    /// batch larger than the burst therefore passes from a full bucket, and
    /// the debt is repaid at `rate_per_sec` before the caller is admitted
    /// again.  The long-run rate never exceeds `rate_per_sec`.
    pub fn allow_rate_n(&self, cn: &str, n: f64) -> bool {
        let shard = self.shard(cn);
        let mut map = shard.lock();
        let now = Instant::now();
        if !map.contains_key(cn) {
            map.insert(cn.to_string(), RateBucket { tokens: self.rate_burst, last: now });
        }
        let b = map.get_mut(cn).expect("bucket present");
        let dt = now.duration_since(b.last).as_secs_f64();
        b.last = now;
        b.tokens = (b.tokens + dt * self.rate_per_sec).min(self.rate_burst);
        if b.tokens >= n.min(self.rate_burst) {
            b.tokens -= n;
            true
        } else {
            false
        }
    }

    /// Changes whenever an identity source may have changed.  Connections
    /// cache their resolved identity and re-resolve when this moves.
    pub fn identity_gen(&self) -> u64 {
        let mut g = self.ids.generation();
        if let Some(l) = &self.ldap {
            g = g.wrapping_add(l.generation().wrapping_mul(0x9e37_79b9));
        }
        g
    }

    pub fn current_kek(&self, fs_id: u32, kek_id: &str) -> Option<KekVersion> {
        let t = self.keys.load();
        t.keys
            .get(&(fs_id, kek_id.to_string()))
            .and_then(|v| v.last().cloned())
    }

    pub fn kek_at(&self, fs_id: u32, kek_id: &str, version: u32) -> Option<[u8; 32]> {
        let t = self.keys.load();
        t.keys.get(&(fs_id, kek_id.to_string())).and_then(|vs| {
            vs.binary_search_by_key(&version, |k| k.version)
                .ok()
                .map(|i| vs[i].kek)
        })
    }

    pub fn load_keys_from_store(&self) -> Result<(), String> {
        let mut prefix = vec![KIND_KEK];
        // list all KEK records; fs filter happens after unseal
        let rows = self
            .store
            .list_prefix(&prefix)
            .map_err(|e| e.to_string())?;
        prefix.clear();
        let mut table = KeyTable::default();
        for (key, sealed) in rows {
            let (fs_id, kek_id, version) = parse_record_key(&key)?;
            let mut pt = unseal_record(&self.root, KIND_KEK, fs_id, &kek_id, version, &sealed)
                .map_err(|_| format!("tampered or unreadable KEK record {kek_id} v{version}"))?;
            if pt.len() != 32 {
                pt.zeroize();
                return Err("KEK record length".into());
            }
            let mut kek = [0u8; 32];
            kek.copy_from_slice(&pt);
            pt.zeroize();
            Arc::make_mut(table.keys.entry((fs_id, kek_id)).or_default())
                .push(KekVersion { version, kek });
        }
        for vs in table.keys.values_mut() {
            Arc::make_mut(vs).sort_by_key(|k| k.version);
        }
        self.keys.store(Arc::new(table));
        Ok(())
    }

    pub fn identity_from_cn(&self, cn: &str, fingerprint: [u8; 32]) -> Option<Identity> {
        // When LDAP is configured it is the only identity source.  A stale or
        // missing directory entry does not fall back to the static map.
        let (uid, groups) = if let Some(ldap) = &self.ldap {
            ldap.lookup(cn)?
        } else {
            self.ids.lookup(cn)?
        };
        Some(Identity {
            cn: cn.to_string(),
            uid,
            groups,
            fingerprint,
        })
    }
}

pub fn parse_record_key(key: &[u8]) -> Result<(u32, String, u32), String> {
    if key.len() < 1 + 4 + 1 + 4 {
        return Err("short record key".into());
    }
    let fs_id = u32::from_le_bytes(key[1..5].try_into().unwrap());
    let n = key[5] as usize;
    if key.len() != 1 + 4 + 1 + n + 4 {
        return Err("bad record key".into());
    }
    let kek_id = std::str::from_utf8(&key[6..6 + n])
        .map_err(|_| "kek id")?
        .to_string();
    let version = u32::from_le_bytes(key[6 + n..].try_into().unwrap());
    Ok((fs_id, kek_id, version))
}

impl Drop for Service {
    fn drop(&mut self) {
        self.root.zeroize();
    }
}

// silence unused import if Authorizer is only used as trait object via field
#[allow(dead_code)]
fn _keep(_: &dyn Authorizer) {}

pub fn bump(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}
