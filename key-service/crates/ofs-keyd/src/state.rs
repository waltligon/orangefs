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

/// Versions of one KEK, sorted by version, in shared chunks.  Publishing a
/// new version copies at most one chunk and the chunk pointers, so the cost
/// of a rotate does not grow with the number of versions.
#[derive(Clone, Default)]
pub struct KekList {
    chunks: Vec<Arc<Vec<KekVersion>>>,
    len: usize,
}

const KEK_CHUNK: usize = 256;

impl KekList {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn last(&self) -> Option<&KekVersion> {
        self.chunks.last().and_then(|c| c.last())
    }

    fn chunk_for(&self, version: u32) -> usize {
        // Index of the last chunk whose first version is <= version.
        let i = self
            .chunks
            .partition_point(|c| c.first().map(|k| k.version <= version).unwrap_or(false));
        i.saturating_sub(1)
    }

    pub fn get(&self, version: u32) -> Option<&KekVersion> {
        let c = self.chunks.get(self.chunk_for(version))?;
        c.binary_search_by_key(&version, |k| k.version).ok().map(|j| &c[j])
    }

    /// Insert a version.  Returns false when it is already present.
    pub fn insert(&mut self, kv: KekVersion) -> bool {
        let ver = kv.version;
        let append = self.last().map(|l| ver > l.version).unwrap_or(true);
        if append && self.chunks.last().map(|c| c.len() >= KEK_CHUNK).unwrap_or(true) {
            self.chunks.push(Arc::new(vec![kv]));
            self.len += 1;
            return true;
        }
        let i = self.chunk_for(ver);
        let c = Arc::make_mut(&mut self.chunks[i]);
        match c.binary_search_by_key(&ver, |k| k.version) {
            Ok(_) => return false,
            Err(p) => c.insert(p, kv),
        }
        if c.len() > 2 * KEK_CHUNK {
            let tail = c.split_off(KEK_CHUNK);
            self.chunks.insert(i + 1, Arc::new(tail));
        }
        self.len += 1;
        true
    }

    /// Drop every version <= floor.  Returns how many were dropped.
    pub fn remove_upto(&mut self, floor: u32) -> usize {
        let before = self.len;
        let mut kept = Vec::with_capacity(self.chunks.len());
        for c in self.chunks.drain(..) {
            match (c.first(), c.last()) {
                (Some(_), Some(l)) if l.version <= floor => {}
                (Some(f), Some(_)) if f.version > floor => kept.push(c),
                (Some(_), Some(_)) => {
                    let mut c = c;
                    Arc::make_mut(&mut c).retain(|k| k.version > floor);
                    kept.push(c);
                }
                _ => {}
            }
        }
        self.chunks = kept;
        self.len = self.chunks.iter().map(|c| c.len()).sum();
        before - self.len
    }

    pub fn iter(&self) -> impl Iterator<Item = &KekVersion> {
        self.chunks.iter().flat_map(|c| c.iter())
    }
}

pub const KEY_SHARDS: usize = 64;

/// (fs_id, kek_id) -> versions.  The map is split into shards that are
/// shared between table generations, so publishing a change copies one
/// shard and one version chunk, not the whole table.  KekVersion zeroizes
/// itself on drop.
#[derive(Clone)]
pub struct KeyTable {
    shards: Vec<Arc<HashMap<(u32, String), Arc<KekList>>>>,
}

impl Default for KeyTable {
    fn default() -> Self {
        Self {
            shards: (0..KEY_SHARDS).map(|_| Arc::new(HashMap::new())).collect(),
        }
    }
}

impl KeyTable {
    fn shard_of(fs_id: u32, kek_id: &str) -> usize {
        let mut h = 0xcbf2_9ce4_8422_2325u64 ^ fs_id as u64;
        for b in kek_id.as_bytes() {
            h = (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3);
        }
        (h as usize) % KEY_SHARDS
    }

    pub fn get(&self, fs_id: u32, kek_id: &str) -> Option<&Arc<KekList>> {
        self.shards[Self::shard_of(fs_id, kek_id)].get(&(fs_id, kek_id.to_string()))
    }

    pub fn list_mut(&mut self, fs_id: u32, kek_id: &str) -> &mut KekList {
        let shard = Arc::make_mut(&mut self.shards[Self::shard_of(fs_id, kek_id)]);
        Arc::make_mut(shard.entry((fs_id, kek_id.to_string())).or_default())
    }

    pub fn remove(&mut self, fs_id: u32, kek_id: &str) {
        let shard = Arc::make_mut(&mut self.shards[Self::shard_of(fs_id, kek_id)]);
        shard.remove(&(fs_id, kek_id.to_string()));
    }

    pub fn version_count(&self) -> usize {
        self.shards.iter().flat_map(|s| s.values()).map(|l| l.len()).sum()
    }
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
        t.get(fs_id, kek_id).and_then(|v| v.last().cloned())
    }

    pub fn kek_at(&self, fs_id: u32, kek_id: &str, version: u32) -> Option<[u8; 32]> {
        let t = self.keys.load();
        t.get(fs_id, kek_id).and_then(|vs| vs.get(version).map(|k| k.kek))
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
            table.list_mut(fs_id, &kek_id).insert(KekVersion { version, kek });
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

#[cfg(test)]
mod tests {
    use super::*;

    fn kv(v: u32) -> KekVersion {
        KekVersion { version: v, kek: [v as u8; 32] }
    }

    #[test]
    fn kek_list_append_lookup_and_retire() {
        let mut l = KekList::default();
        for v in 1..=2000 {
            assert!(l.insert(kv(v)));
        }
        assert!(!l.insert(kv(7)));
        assert_eq!(l.len(), 2000);
        assert_eq!(l.last().unwrap().version, 2000);
        for v in [1, 255, 256, 257, 1024, 2000] {
            assert_eq!(l.get(v).unwrap().kek[0], v as u8);
        }
        assert!(l.get(0).is_none());
        assert!(l.get(2001).is_none());
        let snapshot = l.clone();
        assert!(l.insert(kv(2001)));
        assert_eq!(snapshot.len(), 2000);
        assert!(snapshot.get(2001).is_none());
        assert_eq!(l.remove_upto(700), 700);
        assert!(l.get(700).is_none());
        assert_eq!(l.get(701).unwrap().version, 701);
        assert_eq!(l.len(), 1301);
        assert_eq!(snapshot.get(5).unwrap().version, 5);
    }

    #[test]
    fn kek_list_out_of_order_inserts_split_chunks() {
        let mut l = KekList::default();
        let mut vs: Vec<u32> = (1..=3000).collect();
        // Deterministic shuffle.
        let mut x = 12345u64;
        for i in (1..vs.len()).rev() {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            vs.swap(i, (x >> 33) as usize % (i + 1));
        }
        for v in vs {
            assert!(l.insert(kv(v)));
        }
        let all: Vec<u32> = l.iter().map(|k| k.version).collect();
        assert_eq!(all, (1..=3000).collect::<Vec<_>>());
        for v in 1..=3000 {
            assert_eq!(l.get(v).unwrap().version, v);
        }
    }

    #[test]
    fn key_table_shares_unchanged_shards() {
        let mut a = KeyTable::default();
        a.list_mut(7, "org/a").insert(kv(1));
        a.list_mut(7, "org/b").insert(kv(1));
        let mut b = a.clone();
        b.list_mut(7, "org/a").insert(kv(2));
        assert_eq!(a.get(7, "org/a").unwrap().len(), 1);
        assert_eq!(b.get(7, "org/a").unwrap().len(), 2);
        assert_eq!(b.get(7, "org/b").unwrap().len(), 1);
        assert_eq!(b.version_count(), 3);
    }
}
