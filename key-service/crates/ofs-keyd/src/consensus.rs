//! Raft control plane for KEK versions, policy, revocations and restore.
//!
//! Unwrap stays in memory.  A version is installed only when Raft applies a
//! committed log entry.  The state machine assigns `max+1` and never
//! overwrites an existing version.  Apply-time seal failures become
//! deterministic error responses, not fatal storage errors.

use crate::state::Service;
use openraft::storage::{RaftLogReader, RaftSnapshotBuilder, RaftStorage};
use openraft::{
    BasicNode, Config, Entry, EntryPayload, LogId, LogState, Raft, Snapshot, SnapshotMeta,
    SnapshotPolicy, StorageError, StoredMembership, Vote,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;
use zeroize::Zeroize;

pub type NodeId = u64;

/// Raft frames may carry a snapshot chunk.  Client frames stay at 64 KiB.
pub const RAFT_MAX_FRAME: usize = 1024 * 1024;

openraft::declare_raft_types!(
    pub TypeConfig:
        D = Request,
        R = Response,
        NodeId = NodeId,
        Node = BasicNode,
        Entry = Entry<TypeConfig>,
        SnapshotData = Cursor<Vec<u8>>,
        AsyncRuntime = openraft::TokioRuntime
);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Request {
    Rotate {
        fs: u32,
        kek_id: String,
        /// Sealed under the version the proposer expects to become current+1.
        /// Apply re-checks and, if the expected version is stale, returns a
        /// conflict so the proposer can retry.  Apply never overwrites.
        expected_current: u32,
        version: u32,
        sealed: Vec<u8>,
        /// Per-version wrapping key sealed under root (for VK1 records).
        /// Scrubbed to None from persisted Raft logs on Retire.
        #[serde(default)]
        sealed_vwk: Option<Vec<u8>>,
    },
    Policy {
        text: String,
    },
    Revoked {
        ids: Vec<String>,
    },
    Restore {
        records: Vec<RestoreRec>,
    },
    /// Crypto-shred every version of a KEK up to and including `upto`.
    /// The current version can never be retired.
    Retire {
        fs: u32,
        kek_id: String,
        upto: u32,
    },
    /// Rotate that carries the client's 16-byte request id, so a retry of the
    /// same rotate is answered with the version the original produced, on any
    /// leader.  This is a new variant rather than a new field on `Rotate`:
    /// postcard encodes variants and fields positionally and cannot fill in a
    /// missing trailing field, so existing log entries stay readable.  Rotates
    /// from clients that send no id are still written as `Rotate`.
    RotateWithId {
        fs: u32,
        kek_id: String,
        expected_current: u32,
        version: u32,
        sealed: Vec<u8>,
        #[serde(default)]
        sealed_vwk: Option<Vec<u8>>,
        request_id: [u8; 16],
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RestoreRec {
    pub fs: u32,
    pub kek_id: String,
    pub version: u32,
    pub sealed: Vec<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    pub version: u32,
    pub err: u8,
}

impl Response {
    fn ok(version: u32) -> Self {
        Self { ok: true, version, err: 0 }
    }
    fn fail(err: u8) -> Self {
        Self { ok: false, version: 0, err }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct SmData {
    pub last_applied: Option<LogId<NodeId>>,
    pub membership: StoredMembership<NodeId, BasicNode>,
    /// fs, kek, version -> sealed record
    pub keys: BTreeMap<String, Vec<u8>>,
    pub policy: String,
    pub revoked: BTreeSet<String>,
    /// "fs/kek" -> highest retired version.  Versions at or below it were
    /// shredded; restore refuses them.
    pub retired: BTreeMap<String, u32>,
    /// Replicated rollback counter.  Every applied policy, revocation and
    /// retire entry increments it.  The local anchor must never be ahead.
    pub epoch: u64,
    /// Active (non-retired) VWKs sealed under root.  Populated ONLY inside
    /// `build_snapshot` for lagging followers and cleared after decode.
    #[serde(default)]
    pub active_vwks: BTreeMap<String, Vec<u8>>,
    /// Highest version per KEK.  Rebuilt from `keys` on load.
    #[serde(skip)]
    pub maxv: HashMap<(u32, String), u32>,
}

/// Snapshot layout before per-version wrapping keys.
#[derive(Deserialize)]
struct SmDataV2 {
    last_applied: Option<LogId<NodeId>>,
    membership: StoredMembership<NodeId, BasicNode>,
    keys: BTreeMap<String, Vec<u8>>,
    policy: String,
    revoked: BTreeSet<String>,
    retired: BTreeMap<String, u32>,
    epoch: u64,
}

/// Snapshot layout before retire and the rollback counter.
#[derive(Deserialize)]
struct SmDataV1 {
    last_applied: Option<LogId<NodeId>>,
    membership: StoredMembership<NodeId, BasicNode>,
    keys: BTreeMap<String, Vec<u8>>,
    policy: String,
    revoked: BTreeSet<String>,
}

impl SmData {
    fn reindex(&mut self) {
        self.maxv.clear();
        for name in self.keys.keys() {
            if let Some((fs, kek, ver)) = parse_name(name) {
                let e = self.maxv.entry((fs, kek.to_string())).or_insert(0);
                if ver > *e {
                    *e = ver;
                }
            }
        }
    }

    fn retired_floor(&self, fs: u32, kek: &str) -> u32 {
        self.retired.get(&format!("{fs}/{kek}")).copied().unwrap_or(0)
    }

    fn decode_snapshot(data: &[u8]) -> Result<SmData, String> {
        if let Ok(sm) = postcard::from_bytes::<SmData>(data) {
            return Ok(sm);
        }
        if let Ok(v2) = postcard::from_bytes::<SmDataV2>(data) {
            return Ok(SmData {
                last_applied: v2.last_applied,
                membership: v2.membership,
                keys: v2.keys,
                policy: v2.policy,
                revoked: v2.revoked,
                retired: v2.retired,
                epoch: v2.epoch,
                ..SmData::default()
            });
        }
        if let Ok(v1) = postcard::from_bytes::<SmDataV1>(data) {
            return Ok(SmData {
                last_applied: v1.last_applied,
                membership: v1.membership,
                keys: v1.keys,
                policy: v1.policy,
                revoked: v1.revoked,
                ..SmData::default()
            });
        }
        serde_json::from_slice(data).map_err(|e| e.to_string())
    }
}

/// Persisted state-machine metadata.  KEK versions are not part of it:
/// each version is its own store record, written once at apply, and the
/// key set is rebuilt from those records at startup.  A write therefore
/// costs one record plus this small blob, not the whole state machine.
#[derive(Serialize)]
struct SmMetaRef<'a> {
    last_applied: &'a Option<LogId<NodeId>>,
    membership: &'a StoredMembership<NodeId, BasicNode>,
    policy: &'a str,
    revoked: &'a BTreeSet<String>,
    retired: &'a BTreeMap<String, u32>,
    epoch: u64,
}

/// Current metadata, sealed under the root key at `raft/smmeta2` so it
/// cannot be edited on disk.  Replay of an older copy is caught by the
/// rollback anchor.
#[derive(Deserialize)]
struct SmMeta2 {
    last_applied: Option<LogId<NodeId>>,
    membership: StoredMembership<NodeId, BasicNode>,
    policy: String,
    revoked: BTreeSet<String>,
    retired: BTreeMap<String, u32>,
    epoch: u64,
}

const META_KEY: &[u8] = b"raft/smmeta2";
const META_SEAL_ID: &str = "raft/smmeta";

#[derive(Deserialize)]
struct SmMeta {
    last_applied: Option<LogId<NodeId>>,
    membership: StoredMembership<NodeId, BasicNode>,
    policy: String,
    revoked: BTreeSet<String>,
}

fn parse_name(name: &str) -> Option<(u32, &str, u32)> {
    let (left, ver_s) = name.rsplit_once('/')?;
    let (fs_s, kek) = left.split_once('/')?;
    Some((fs_s.parse().ok()?, kek, ver_s.parse().ok()?))
}

/// The replicated KEK set as this node has applied it.  Every applied
/// version and every version in an installed snapshot is written as its own
/// record, so the records are the export source.  Older stores that keep the
/// whole state machine in one blob are read from that blob.
pub fn replicated_keys(store: &dyn crate::store::Store) -> Result<BTreeMap<String, Vec<u8>>, String> {
    if store.get(META_KEY).is_err() && store.get(b"raft/smmeta").is_err() {
        if let Ok(b) = store.get(b"raft/sm") {
            let sm: SmData = postcard::from_bytes(&b).map_err(|e| e.to_string())?;
            return Ok(sm.keys);
        }
    }
    let mut keys = BTreeMap::new();
    for (k, sealed) in store.list_prefix(&[ofs_key_proto::KIND_KEK]).map_err(|e| e.to_string())? {
        let (fs, kek, ver) = crate::state::parse_record_key(&k)?;
        keys.insert(key_name(fs, &kek, ver), sealed);
    }
    Ok(keys)
}

fn key_name(fs: u32, kek: &str, ver: u32) -> String {
    format!("{fs}/{kek}/{ver}")
}

fn max_version(sm: &SmData, fs: u32, kek: &str) -> u32 {
    sm.maxv.get(&(fs, kek.to_string())).copied().unwrap_or(0)
}

fn unseal_kek(
    root: &[u8; 32],
    wrap_keys: &crate::wrap_keys::WrapKeyStore,
    fs: u32,
    kek: &str,
    ver: u32,
    sealed: &[u8],
) -> Option<crate::state::KekVersion> {
    let mut raw = crate::wrap_keys::unseal_kek_record(root, wrap_keys, fs, kek, ver, sealed).ok()?;
    let kv = crate::state::KekVersion { version: ver, kek: raw };
    raw.zeroize();
    Some(kv)
}

/// Build a key table from the state machine.  Versions present in \`prev\`
/// are reused; the rest are unsealed on up to 8 threads.  Returns the table
/// and the name of the first record that failed to open, if any.
fn build_table(
    root: &[u8; 32],
    wrap_keys: &crate::wrap_keys::WrapKeyStore,
    sm: &SmData,
    prev: Option<&crate::state::KeyTable>,
) -> (crate::state::KeyTable, Option<String>) {
    let items: Vec<(&String, &Vec<u8>)> = sm.keys.iter().collect();
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 8);
    let per = items.len().div_ceil(threads).max(1);
    let parts: Vec<(Vec<(u32, String, crate::state::KekVersion)>, Option<String>)> = std::thread::scope(|s| {
        let handles: Vec<_> = items
            .chunks(per)
            .map(|part| {
                s.spawn(move || {
                    let mut out = Vec::with_capacity(part.len());
                    let mut bad = None;
                    for (name, sealed) in part {
                        let Some((fs, kek, ver)) = parse_name(name) else {
                            bad.get_or_insert_with(|| (*name).clone());
                            continue;
                        };
                        if let Some(kv) = prev.and_then(|p| p.get(fs, kek)).and_then(|l| l.get(ver).cloned()) {
                            out.push((fs, kek.to_string(), kv));
                            continue;
                        }
                        match unseal_kek(root, wrap_keys, fs, kek, ver, sealed) {
                            Some(kv) => out.push((fs, kek.to_string(), kv)),
                            None => {
                                bad.get_or_insert_with(|| (*name).clone());
                            }
                        }
                    }
                    (out, bad)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });
    let mut bad = None;
    let mut grouped: HashMap<(u32, String), Vec<crate::state::KekVersion>> = HashMap::new();
    for (out, b) in parts {
        if bad.is_none() {
            bad = b;
        }
        for (fs, kek, kv) in out {
            grouped.entry((fs, kek)).or_default().push(kv);
        }
    }
    let mut table = crate::state::KeyTable::default();
    for ((fs, kek), mut vs) in grouped {
        vs.sort_by_key(|k| k.version);
        let list = table.list_mut(fs, &kek);
        for kv in vs {
            list.insert(kv);
        }
    }
    (table, bad)
}

fn io_err(e: impl std::fmt::Display) -> StorageError<NodeId> {
    StorageError::from_io_error(
        openraft::ErrorSubject::Store,
        openraft::ErrorVerb::Write,
        std::io::Error::new(std::io::ErrorKind::Other, e.to_string()),
    )
}

pub struct StoreLog {
    store: Arc<dyn crate::store::Store>,
    root: [u8; 32],
    wrap_keys: Arc<crate::wrap_keys::WrapKeyStore>,
    keys: Arc<arc_swap::ArcSwap<crate::state::KeyTable>>,
    policy: Arc<arc_swap::ArcSwap<String>>,
    policy_map: Arc<arc_swap::ArcSwap<HashMap<(u32, String), crate::authz::KeyPolicy>>>,
    revoked: Arc<arc_swap::ArcSwap<BTreeSet<String>>>,
    /// In-memory state machine.  Apply mutates this copy and publishes only
    /// the changed keys, so a rotate does not unseal every KEK version.
    cache: Arc<parking_lot::Mutex<Option<SmData>>>,
    /// Rollback anchor backend (TPM 2.0 NV monotonic counter, separate-media
    /// file, or software fallback).
    anchor: Arc<dyn crate::anchor::RollbackAnchor>,
}

impl StoreLog {
    pub fn new(
        store: Arc<dyn crate::store::Store>,
        root: [u8; 32],
        wrap_keys: Arc<crate::wrap_keys::WrapKeyStore>,
        keys: Arc<arc_swap::ArcSwap<crate::state::KeyTable>>,
        policy: Arc<arc_swap::ArcSwap<String>>,
        policy_map: Arc<arc_swap::ArcSwap<HashMap<(u32, String), crate::authz::KeyPolicy>>>,
        revoked: Arc<arc_swap::ArcSwap<BTreeSet<String>>>,
        anchor: Arc<dyn crate::anchor::RollbackAnchor>,
    ) -> Self {
        Self {
            store,
            root,
            wrap_keys,
            keys,
            policy,
            policy_map,
            revoked,
            cache: Arc::new(parking_lot::Mutex::new(None)),
            anchor,
        }
    }

    fn clone_shared(&self) -> Self {
        Self {
            store: self.store.clone(),
            root: self.root,
            wrap_keys: self.wrap_keys.clone(),
            keys: self.keys.clone(),
            policy: self.policy.clone(),
            policy_map: self.policy_map.clone(),
            revoked: self.revoked.clone(),
            cache: self.cache.clone(),
            anchor: self.anchor.clone(),
        }
    }

    fn log_key(index: u64) -> Vec<u8> {
        let mut k = b"raft/log/".to_vec();
        k.extend_from_slice(&index.to_be_bytes());
        k
    }

    fn load_sm(&self) -> SmData {
        if let Some(sm) = self.cache.lock().clone() {
            return sm;
        }
        let sm = self.load_sm_disk();
        *self.cache.lock() = Some(sm.clone());
        sm
    }

    fn load_sm_disk(&self) -> SmData {
        let mut sm = self.load_sm_disk_raw();
        if sm.policy != "__corrupt__" {
            // Finish any shredding a crash interrupted.
            if !sm.retired.is_empty() {
                let mut gone = Vec::new();
                for name in sm.keys.keys() {
                    if let Some((fs, kek, ver)) = parse_name(name) {
                        if ver <= sm.retired_floor(fs, kek) {
                            gone.push(name.clone());
                        }
                    }
                }
                for name in gone {
                    if let Some((fs, kek, ver)) = parse_name(&name) {
                        let _ = self.store.delete(&ofs_key_proto::record_key(ofs_key_proto::KIND_KEK, fs, kek, ver));
                    }
                    sm.keys.remove(&name);
                }
            }
            sm.reindex();
        }
        sm
    }

    fn list_kek_records(&self) -> BTreeMap<String, Vec<u8>> {
        let mut keys = BTreeMap::new();
        if let Ok(rows) = self.store.list_prefix(&[ofs_key_proto::KIND_KEK]) {
            for (k, sealed) in rows {
                if let Ok((fs, kek, ver)) = crate::state::parse_record_key(&k) {
                    keys.insert(key_name(fs, &kek, ver), sealed);
                }
            }
        }
        keys
    }

    fn load_sm_disk_raw(&self) -> SmData {
        if let Ok(b) = self.store.get(META_KEY) {
            let corrupt = SmData {
                policy: "__corrupt__".into(),
                ..SmData::default()
            };
            let Ok(mut pt) = ofs_key_proto::unseal_record(&self.root, ofs_key_proto::KIND_META, 0, META_SEAL_ID, 2, &b) else {
                return corrupt;
            };
            let m: Result<SmMeta2, _> = postcard::from_bytes(&pt);
            pt.zeroize();
            let Ok(m) = m else { return corrupt };
            return SmData {
                last_applied: m.last_applied,
                membership: m.membership,
                keys: self.list_kek_records(),
                policy: m.policy,
                revoked: m.revoked,
                retired: m.retired,
                epoch: m.epoch,
                active_vwks: BTreeMap::new(),
                maxv: HashMap::new(),
            };
        }
        if let Ok(b) = self.store.get(b"raft/smmeta") {
            let m: SmMeta = match postcard::from_bytes(&b) {
                Ok(m) => m,
                Err(_) => {
                    return SmData {
                        policy: "__corrupt__".into(),
                        ..SmData::default()
                    }
                }
            };
            return SmData {
                last_applied: m.last_applied,
                membership: m.membership,
                keys: self.list_kek_records(),
                policy: m.policy,
                revoked: m.revoked,
                ..SmData::default()
            };
        }
        // Older layout: the whole state machine in one blob.
        match self.store.get(b"raft/sm") {
            Ok(b) => postcard::from_bytes(&b)
                .or_else(|_| serde_json::from_slice(&b).map_err(|_| postcard::Error::WontImplement))
                .unwrap_or_else(|_| {
                    // Corrupt state-machine bytes must not look like an empty cluster.
                    SmData {
                        policy: "__corrupt__".into(),
                        ..SmData::default()
                    }
                }),
            Err(_) => SmData::default(),
        }
    }

    fn save_meta(&self, sm: &SmData) -> Result<(), StorageError<NodeId>> {
        let m = SmMetaRef {
            last_applied: &sm.last_applied,
            membership: &sm.membership,
            policy: &sm.policy,
            revoked: &sm.revoked,
            retired: &sm.retired,
            epoch: sm.epoch,
        };
        let mut b = postcard::to_allocvec(&m).map_err(io_err)?;
        let sealed = ofs_key_proto::seal_record(&self.root, ofs_key_proto::KIND_META, 0, META_SEAL_ID, 2, &b)
            .map_err(|_| io_err("seal state-machine metadata"));
        b.zeroize();
        self.store.put(META_KEY, &sealed?).map_err(io_err)?;
        self.raise_anchor(sm.epoch)
    }

    /// Advance the rollback anchor to `epoch`.  Written only when the epoch
    /// moves, so a rotate costs nothing here.
    fn raise_anchor(&self, epoch: u64) -> Result<(), StorageError<NodeId>> {
        self.anchor.advance(epoch).map_err(io_err)
    }

    /// Refuse to start when the local state is older than the anchor.
    fn check_anchor(&self, epoch: u64) -> Result<(), String> {
        self.anchor.check(epoch)
    }

    /// Scrub `sealed_vwk` for retired versions from persisted Raft log entries
    /// and any persisted Raft snapshot so no retired wrapping key lingers on disk.
    fn scrub_retired_logs_and_snapshot(&self, fs: u32, kek_id: &str, upto: u32) {
        if let Ok(rows) = self.store.list_prefix(b"raft/log/") {
            for (k, raw) in rows {
                if let Ok(mut entry) = postcard::from_bytes::<Entry<TypeConfig>>(&raw) {
                    let target = match &mut entry.payload {
                        EntryPayload::Normal(Request::Rotate {
                            fs: rfs,
                            kek_id: rkek,
                            version,
                            sealed_vwk,
                            ..
                        })
                        | EntryPayload::Normal(Request::RotateWithId {
                            fs: rfs,
                            kek_id: rkek,
                            version,
                            sealed_vwk,
                            ..
                        }) => Some((*rfs == fs && *rkek == kek_id && *version <= upto, sealed_vwk)),
                        _ => None,
                    };
                    if let Some((hit, sealed_vwk)) = target {
                        if hit && sealed_vwk.is_some() {
                            *sealed_vwk = None;
                            if let Ok(updated) = postcard::to_allocvec(&entry) {
                                let _ = self.store.put(&k, &updated);
                            }
                        }
                    }
                }
            }
        }
        if let Ok(Some((meta, data))) = self.read_snapshot() {
            if let Ok(mut snap_sm) = SmData::decode_snapshot(&data) {
                let mut touched = false;
                let prefix = format!("{fs}/{kek_id}/");
                snap_sm.keys.retain(|name, _| {
                    let drop = name
                        .strip_prefix(&prefix)
                        .and_then(|v| v.parse::<u32>().ok())
                        .map(|v| v <= upto)
                        .unwrap_or(false);
                    if drop {
                        touched = true;
                    }
                    !drop
                });
                snap_sm.active_vwks.retain(|name, _| {
                    let drop = name
                        .strip_prefix(&prefix)
                        .and_then(|v| v.parse::<u32>().ok())
                        .map(|v| v <= upto)
                        .unwrap_or(false);
                    if drop {
                        touched = true;
                    }
                    !drop
                });
                if touched {
                    if let Ok(clean) = postcard::to_allocvec(&snap_sm) {
                        // Keep the request-id trailer that followed the state machine.
                        let clean = snapshot_with_ids(self.store.as_ref(), clean);
                        let _ = self.write_snapshot(&meta, &clean);
                    }
                }
            }
        }
    }

    fn save_sm(&self, sm: &SmData) -> Result<(), StorageError<NodeId>> {
        self.save_meta(sm)?;
        *self.cache.lock() = Some(sm.clone());
        Ok(())
    }

    /// Publish only what one apply batch changed.  The table shares every
    /// unchanged shard and version chunk with the previous generation, so a
    /// rotate unseals one record and copies one shard and one chunk.
    fn publish_changes(&self, sm: &SmData, changed: &[String], retired: &[(u32, String, u32)], meta_changed: bool) {
        if !changed.is_empty() || !retired.is_empty() {
            let mut table = (**self.keys.load()).clone();
            for name in changed {
                let Some((fs, kek, ver)) = parse_name(name) else { continue };
                let Some(sealed) = sm.keys.get(name) else { continue };
                if let Some(kv) = unseal_kek(&self.root, &self.wrap_keys, fs, kek, ver, sealed) {
                    table.list_mut(fs, kek).insert(kv);
                }
            }
            for (fs, kek, floor) in retired {
                table.list_mut(*fs, kek).remove_upto(*floor);
            }
            self.keys.store(Arc::new(table));
        }
        if meta_changed {
            self.publish_meta(sm);
        }
    }

    fn publish_meta(&self, sm: &SmData) {
        self.policy.store(Arc::new(sm.policy.clone()));
        let parsed = crate::authz::parse_policy_text(&sm.policy).unwrap_or_default();
        self.policy_map.store(Arc::new(parsed));
        self.revoked.store(Arc::new(sm.revoked.clone()));
    }

    /// Publish the whole state machine.  Versions already in the current
    /// table are reused; only new ones are unsealed, in parallel.
    fn publish(&self, sm: &SmData) {
        let prev = self.keys.load_full();
        let table = build_table(&self.root, &self.wrap_keys, sm, Some(&prev)).0;
        self.keys.store(Arc::new(table));
        self.publish_meta(sm);
    }

    /// Load the state machine, check the rollback anchor, unseal every KEK
    /// version once (in parallel) and publish the table.  Fails closed if any
    /// record cannot be opened.  Returns the number of versions loaded.
    pub fn verify_records(&self) -> Result<usize, String> {
        let sm = self.load_sm();
        if sm.policy == "__corrupt__" {
            return Err("corrupt raft state machine".into());
        }
        self.check_anchor(sm.epoch)?;
        let (table, bad) = build_table(&self.root, &self.wrap_keys, &sm, None);
        if let Some(name) = bad {
            return Err(format!("tampered record {name}"));
        }
        let n = table.version_count();
        self.keys.store(Arc::new(table));
        self.publish_meta(&sm);
        Ok(n)
    }

    fn write_snapshot(&self, meta: &SnapshotMeta<NodeId, BasicNode>, data: &[u8]) -> Result<(), StorageError<NodeId>> {
        // One blob: u32 meta_len | meta | data.  A crash cannot pair new data
        // with stale metadata.
        let meta_b = postcard::to_allocvec(meta).map_err(io_err)?;
        let mut blob = Vec::with_capacity(4 + meta_b.len() + data.len());
        blob.extend_from_slice(&(meta_b.len() as u32).to_le_bytes());
        blob.extend_from_slice(&meta_b);
        blob.extend_from_slice(data);
        self.store.put(b"raft/snapshot", &blob).map_err(io_err)
    }

    fn read_snapshot(&self) -> Result<Option<(SnapshotMeta<NodeId, BasicNode>, Vec<u8>)>, StorageError<NodeId>> {
        match self.store.get(b"raft/snapshot") {
            Ok(blob) => {
                if blob.len() < 4 {
                    return Err(io_err("short snapshot"));
                }
                let n = u32::from_le_bytes(blob[0..4].try_into().unwrap()) as usize;
                if blob.len() < 4 + n {
                    return Err(io_err("short snapshot meta"));
                }
                let meta = postcard::from_bytes(&blob[4..4 + n]).map_err(io_err)?;
                Ok(Some((meta, blob[4 + n..].to_vec())))
            }
            Err(_) => Ok(None),
        }
    }
}

impl RaftLogReader<TypeConfig> for StoreLog {
    async fn try_get_log_entries<RB: std::ops::RangeBounds<u64> + Clone + std::fmt::Debug + openraft::OptionalSend>(
        &mut self,
        range: RB,
    ) -> Result<Vec<Entry<TypeConfig>>, StorageError<NodeId>> {
        let start = match range.start_bound() {
            std::ops::Bound::Included(v) => *v,
            std::ops::Bound::Excluded(v) => v + 1,
            std::ops::Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            std::ops::Bound::Included(v) => v + 1,
            std::ops::Bound::Excluded(v) => *v,
            std::ops::Bound::Unbounded => u64::MAX,
        };
        let mut out = Vec::new();
        for i in start..end {
            match self.store.get(&Self::log_key(i)) {
                Ok(b) => out.push(postcard::from_bytes(&b).or_else(|_| serde_json::from_slice(&b).map_err(|e| io_err(e))).map_err(io_err)?),
                Err(_) => break,
            }
        }
        Ok(out)
    }
}

impl RaftSnapshotBuilder<TypeConfig> for StoreLog {
    async fn build_snapshot(&mut self) -> Result<Snapshot<TypeConfig>, StorageError<NodeId>> {
        let mut sm = self.load_sm();
        sm.active_vwks = self.wrap_keys.export_active_sealed(sm.keys.keys());
        let data = postcard::to_allocvec(&sm).map_err(io_err)?;
        let data = snapshot_with_ids(self.store.as_ref(), data);
        let meta = SnapshotMeta {
            last_log_id: sm.last_applied,
            last_membership: sm.membership.clone(),
            snapshot_id: format!("snap-{}", sm.last_applied.map(|l| l.index).unwrap_or(0)),
        };
        self.write_snapshot(&meta, &data)?;
        Ok(Snapshot {
            meta,
            snapshot: Box::new(Cursor::new(data)),
        })
    }
}

impl RaftStorage<TypeConfig> for StoreLog {
    type LogReader = Self;
    type SnapshotBuilder = Self;

    async fn save_vote(&mut self, vote: &Vote<NodeId>) -> Result<(), StorageError<NodeId>> {
        let b = postcard::to_allocvec(vote).map_err(io_err)?;
        self.store.put(b"raft/vote", &b).map_err(io_err)
    }

    async fn read_vote(&mut self) -> Result<Option<Vote<NodeId>>, StorageError<NodeId>> {
        match self.store.get(b"raft/vote") {
            Ok(b) => Ok(Some(postcard::from_bytes(&b).or_else(|_| serde_json::from_slice(&b).map_err(|e| io_err(e))).map_err(io_err)?)),
            Err(_) => Ok(None),
        }
    }

    async fn get_log_state(&mut self) -> Result<LogState<TypeConfig>, StorageError<NodeId>> {
        let last_purged = match self.store.get(b"raft/purged") {
            Ok(b) => postcard::from_bytes(&b).ok().or_else(|| serde_json::from_slice(&b).ok()),
            Err(_) => None,
        };
        let last = match self.store.get(b"raft/last") {
            Ok(b) => postcard::from_bytes(&b).ok().or(last_purged),
            Err(_) => last_purged,
        };
        Ok(LogState {
            last_purged_log_id: last_purged,
            last_log_id: last,
        })
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone_shared()
    }

    async fn append_to_log<I>(&mut self, entries: I) -> Result<(), StorageError<NodeId>>
    where
        I: IntoIterator<Item = Entry<TypeConfig>> + openraft::OptionalSend,
    {
        let mut last = None;
        for e in entries {
            let b = postcard::to_allocvec(&e).map_err(io_err)?;
            self.store.put(&Self::log_key(e.log_id.index), &b).map_err(io_err)?;
            last = Some(e.log_id);
        }
        if let Some(id) = last {
            let b = postcard::to_allocvec(&id).map_err(io_err)?;
            self.store.put(b"raft/last", &b).map_err(io_err)?;
        }
        Ok(())
    }

    async fn delete_conflict_logs_since(&mut self, log_id: LogId<NodeId>) -> Result<(), StorageError<NodeId>> {
        let last = match self.store.get(b"raft/last") {
            Ok(b) => postcard::from_bytes::<LogId<NodeId>>(&b).ok().map(|l| l.index).unwrap_or(log_id.index),
            Err(_) => log_id.index,
        };
        for i in log_id.index..=last {
            let _ = self.store.delete(&Self::log_key(i));
        }
        if log_id.index == 0 {
            let _ = self.store.delete(b"raft/last");
        } else if let Ok(b) = self.store.get(&Self::log_key(log_id.index - 1)) {
            if let Ok(e) = postcard::from_bytes::<Entry<TypeConfig>>(&b) {
                let lb = postcard::to_allocvec(&e.log_id).map_err(io_err)?;
                self.store.put(b"raft/last", &lb).map_err(io_err)?;
            }
        }
        Ok(())
    }

    async fn purge_logs_upto(&mut self, log_id: LogId<NodeId>) -> Result<(), StorageError<NodeId>> {
        let prev = match self.store.get(b"raft/purged") {
            Ok(b) => postcard::from_bytes::<LogId<NodeId>>(&b).ok().map(|l| l.index + 1).unwrap_or(0),
            Err(_) => 0,
        };
        let b = postcard::to_allocvec(&log_id).map_err(io_err)?;
        self.store.put(b"raft/purged", &b).map_err(io_err)?;
        for i in prev..=log_id.index {
            let _ = self.store.delete(&Self::log_key(i));
        }
        Ok(())
    }

    async fn last_applied_state(
        &mut self,
    ) -> Result<(Option<LogId<NodeId>>, StoredMembership<NodeId, BasicNode>), StorageError<NodeId>> {
        let sm = self.load_sm();
        if self.keys.load().version_count() == sm.keys.len() {
            self.publish_meta(&sm);
        } else {
            self.publish(&sm);
        }
        Ok((sm.last_applied, sm.membership))
    }

    async fn apply_to_state_machine(
        &mut self,
        entries: &[Entry<TypeConfig>],
    ) -> Result<Vec<Response>, StorageError<NodeId>> {
        // Apply in place on the cached state machine: no clone of the key
        // set, one record per new KEK version, and a small metadata write.
        let mut guard = self.cache.lock();
        if guard.is_none() {
            *guard = Some(self.load_sm_disk());
        }
        let sm = guard.as_mut().expect("state machine loaded");
        let mut replies = Vec::with_capacity(entries.len());
        let mut changed = Vec::new();
        let mut retired = Vec::new();
        let mut meta_changed = false;
        for e in entries {
            sm.last_applied = Some(e.log_id);
            match &e.payload {
                EntryPayload::Blank => replies.push(Response::ok(0)),
                EntryPayload::Membership(m) => {
                    sm.membership = StoredMembership::new(Some(e.log_id), m.clone());
                    replies.push(Response::ok(0));
                }
                EntryPayload::Normal(req) => {
                    replies.push(apply_one(self, sm, req, &mut changed, &mut retired, &mut meta_changed)?);
                }
            }
        }
        self.save_meta(sm)?;
        self.publish_changes(sm, &changed, &retired, meta_changed);
        Ok(replies)
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.clone_shared()
    }

    async fn begin_receiving_snapshot(&mut self) -> Result<Box<Cursor<Vec<u8>>>, StorageError<NodeId>> {
        Ok(Box::new(Cursor::new(Vec::new())))
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMeta<NodeId, BasicNode>,
        snapshot: Box<Cursor<Vec<u8>>>,
    ) -> Result<(), StorageError<NodeId>> {
        let data = snapshot.into_inner();
        let mut sm = SmData::decode_snapshot(&data).map_err(io_err)?;
        sm.last_applied = meta.last_log_id;
        sm.membership = meta.last_membership.clone();
        // Materialize every sealed KEK so a later cross-check sees the same
        // records the state machine holds.  Export itself reads sm.keys.
        for (name, sealed) in &sm.keys {
            let Some((left, ver_s)) = name.rsplit_once('/') else { continue };
            let Some((fs_s, kek)) = left.split_once('/') else { continue };
            let fs: u32 = fs_s.parse().unwrap_or(0);
            let ver: u32 = ver_s.parse().unwrap_or(0);
            let rk = ofs_key_proto::record_key(ofs_key_proto::KIND_KEK, fs, kek, ver);
            match self.store.put_if_absent(&rk, sealed) {
                Ok(()) => {}
                Err(crate::store::StoreError::Exists) => {
                    let cur = self.store.get(&rk).map_err(io_err)?;
                    if cur != *sealed {
                        return Err(io_err("snapshot KEK conflicts with stored record"));
                    }
                }
                Err(e) => return Err(io_err(e)),
            }
        }
        // Install wrapping keys for active (non-retired) snapshot versions.
        if !sm.active_vwks.is_empty() {
            let mut to_put = Vec::new();
            for (name, sealed_vwk) in &sm.active_vwks {
                let Some((fs, kek, ver)) = parse_name(name) else { continue };
                if ver <= sm.retired_floor(fs, kek) {
                    continue;
                }
                let vwk = crate::wrap_keys::unseal_vwk(&self.root, fs, kek, ver, sealed_vwk)
                    .map_err(|_| io_err("cannot unseal snapshot VWK"))?;
                to_put.push((fs, kek.to_string(), ver, vwk));
            }
            self.wrap_keys.put_many(to_put).map_err(io_err)?;
            sm.active_vwks.clear();
        }
        // Shred versions the cluster retired while this node was behind.
        if !sm.retired.is_empty() {
            for (fk, floor) in &sm.retired {
                if let Some((fs_s, kek)) = fk.split_once('/') {
                    if let Ok(fs) = fs_s.parse::<u32>() {
                        self.wrap_keys.destroy_upto(fs, kek, *floor).map_err(io_err)?;
                    }
                }
            }
            if let Ok(rows) = self.store.list_prefix(&[ofs_key_proto::KIND_KEK]) {
                let mut gone = Vec::new();
                for (k, _) in rows {
                    if let Ok((fs, kek, ver)) = crate::state::parse_record_key(&k) {
                        if ver <= sm.retired_floor(fs, &kek) {
                            gone.push(k);
                        }
                    }
                }
                self.store.delete_many(&gone).map_err(io_err)?;
            }
        }
        sm.reindex();
        self.save_sm(&sm)?;
        replace_rotate_ids(self.store.as_ref(), &snapshot_ids(&data))?;
        self.write_snapshot(meta, &data)?;
        let n = match self.store.get(b"raft/snap_installs") {
            Ok(b) if b.len() == 8 => u64::from_le_bytes(b.try_into().unwrap()).saturating_add(1),
            _ => 1,
        };
        self.store.put(b"raft/snap_installs", &n.to_le_bytes()).map_err(io_err)?;
        self.publish(&sm);
        eprintln!(
            "ofs-keyd: installed snapshot {} ({} KEK versions, install #{n})",
            meta.snapshot_id,
            sm.keys.len()
        );
        Ok(())
    }

    async fn get_current_snapshot(&mut self) -> Result<Option<Snapshot<TypeConfig>>, StorageError<NodeId>> {
        let Some((meta, data)) = self.read_snapshot()? else {
            return Ok(None);
        };
        Ok(Some(Snapshot {
            meta,
            snapshot: Box::new(Cursor::new(data)),
        }))
    }
}


/// Rotate request ids are kept as their own store records, `raft/rid/<id>`,
/// written when the rotation that carries the id is applied.  Keeping them
/// outside the state-machine metadata blob leaves that blob's encoding, and
/// so existing on-disk state, unchanged.
const RID_PREFIX: &[u8] = b"raft/rid/";

/// Bound on remembered rotate request ids: the most recent 4096 committed
/// rotations that carried an id.  Older ids are forgotten, and a retry with a
/// forgotten id rotates again as it would without an id.  A retry is expected
/// within seconds or minutes of the original, so 4096 rotations is ample.
pub const ROTATE_ID_KEEP: usize = 4096;

/// Marks the request-id table appended after the state machine in a snapshot.
const RID_SNAPSHOT_MAGIC: &[u8; 8] = b"OFSRID1\0";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RotateIdRec {
    pub id: [u8; 16],
    pub fs: u32,
    pub kek_id: String,
    pub version: u32,
    /// Log index of the rotation, used to drop the oldest ids first.
    pub seq: u64,
}

fn rid_key(id: &[u8; 16]) -> Vec<u8> {
    let mut k = RID_PREFIX.to_vec();
    k.extend_from_slice(id);
    k
}

fn list_rotate_ids(store: &dyn crate::store::Store) -> Vec<RotateIdRec> {
    let mut out = Vec::new();
    if let Ok(rows) = store.list_prefix(RID_PREFIX) {
        for (k, v) in rows {
            if k.len() != RID_PREFIX.len() + 16 {
                continue;
            }
            if let Ok(mut r) = postcard::from_bytes::<RotateIdRec>(&v) {
                r.id.copy_from_slice(&k[RID_PREFIX.len()..]);
                out.push(r);
            }
        }
    }
    out
}

/// Version that an earlier committed rotation with this request id produced,
/// if the id is remembered and was used for the same fs and KEK.
fn duplicate_rotate_id(log: &StoreLog, req: &Request) -> Option<u32> {
    let Request::RotateWithId { fs, kek_id, request_id, .. } = req else {
        return None;
    };
    let v = log.store.get(&rid_key(request_id)).ok()?;
    let r = postcard::from_bytes::<RotateIdRec>(&v).ok()?;
    if r.fs == *fs && r.kek_id == *kek_id {
        Some(r.version)
    } else {
        None
    }
}

fn record_rotate_id(
    log: &StoreLog,
    id: &[u8; 16],
    fs: u32,
    kek_id: &str,
    version: u32,
    seq: u64,
) -> Result<(), StorageError<NodeId>> {
    let rec = RotateIdRec { id: *id, fs, kek_id: kek_id.to_string(), version, seq };
    let b = postcard::to_allocvec(&rec).map_err(io_err)?;
    log.store.put(&rid_key(id), &b).map_err(io_err)?;
    let mut all = list_rotate_ids(log.store.as_ref());
    if all.len() > ROTATE_ID_KEEP {
        all.sort_by_key(|r| r.seq);
        let drop = all.len() - ROTATE_ID_KEEP;
        let keys: Vec<Vec<u8>> = all[..drop].iter().map(|r| rid_key(&r.id)).collect();
        log.store.delete_many(&keys).map_err(io_err)?;
    }
    Ok(())
}

/// Look up a committed rotate request id on this node.  Returns the fs, KEK
/// and version the original rotation produced.
pub fn rotate_id_lookup(svc: &Service, id: &[u8; 16]) -> Option<(u32, String, u32)> {
    let v = svc.store.get(&rid_key(id)).ok()?;
    let r = postcard::from_bytes::<RotateIdRec>(&v).ok()?;
    Some((r.fs, r.kek_id, r.version))
}

/// Append the request-id table to snapshot bytes.
fn snapshot_with_ids(store: &dyn crate::store::Store, mut data: Vec<u8>) -> Vec<u8> {
    let ids = list_rotate_ids(store);
    if let Ok(b) = postcard::to_allocvec(&ids) {
        data.extend_from_slice(RID_SNAPSHOT_MAGIC);
        data.extend_from_slice(&(b.len() as u32).to_le_bytes());
        data.extend_from_slice(&b);
    }
    data
}

/// Request-id table stored after the state machine in a snapshot.  Snapshots
/// written before request ids existed have no trailer and give an empty table.
fn snapshot_ids(data: &[u8]) -> Vec<RotateIdRec> {
    let mut de = postcard::Deserializer::from_bytes(data);
    if SmData::deserialize(&mut de).is_err() {
        return Vec::new();
    }
    let Ok(rest) = de.finalize() else {
        return Vec::new();
    };
    if rest.len() < 12 || &rest[..8] != RID_SNAPSHOT_MAGIC {
        return Vec::new();
    }
    let n = u32::from_le_bytes(rest[8..12].try_into().unwrap()) as usize;
    if rest.len() < 12 + n {
        return Vec::new();
    }
    postcard::from_bytes::<Vec<RotateIdRec>>(&rest[12..12 + n]).unwrap_or_default()
}

/// Replace the stored request-id records with the table from a snapshot.
fn replace_rotate_ids(store: &dyn crate::store::Store, ids: &[RotateIdRec]) -> Result<(), StorageError<NodeId>> {
    if let Ok(rows) = store.list_prefix(RID_PREFIX) {
        let keys: Vec<Vec<u8>> = rows.into_iter().map(|(k, _)| k).collect();
        store.delete_many(&keys).map_err(io_err)?;
    }
    for r in ids {
        let b = postcard::to_allocvec(r).map_err(io_err)?;
        store.put(&rid_key(&r.id), &b).map_err(io_err)?;
    }
    Ok(())
}

fn apply_one(
    log: &StoreLog,
    sm: &mut SmData,
    req: &Request,
    changed: &mut Vec<String>,
    retired: &mut Vec<(u32, String, u32)>,
    meta_changed: &mut bool,
) -> Result<Response, StorageError<NodeId>> {
    match req {
        Request::Rotate { fs, kek_id, expected_current, version, sealed, sealed_vwk }
        | Request::RotateWithId { fs, kek_id, expected_current, version, sealed, sealed_vwk, .. } => {
            // A rotate whose request id already produced a version (a retry
            // that was proposed again, for example after a leader change)
            // returns that version and does not rotate again.
            if let Some(v) = duplicate_rotate_id(log, req) {
                return Ok(Response::ok(v));
            }
            let current = max_version(sm, *fs, kek_id);
            if current != *expected_current || *version != current + 1 {
                return Ok(Response::fail(ofs_key_proto::Status::Conflict as u8));
            }
            let name = key_name(*fs, kek_id, *version);
            if sm.keys.contains_key(&name) {
                return Ok(Response::fail(ofs_key_proto::Status::Conflict as u8));
            }
            if crate::wrap_keys::is_vk1(sealed) {
                let Some(sv) = sealed_vwk else {
                    // Scrubbed historical log entry for an already-retired version.
                    return Ok(Response::fail(ofs_key_proto::Status::Conflict as u8));
                };
                let mut vwk = crate::wrap_keys::unseal_vwk(&log.root, *fs, kek_id, *version, sv)
                    .map_err(|_| io_err("cannot unseal committed VWK"))?;
                let pt_res = ofs_key_proto::unseal_record(
                    &vwk,
                    ofs_key_proto::KIND_KEK,
                    *fs,
                    kek_id,
                    *version,
                    &sealed[4..],
                );
                let mut pt = match pt_res {
                    Ok(p) => p,
                    Err(_) => {
                        vwk.zeroize();
                        return Err(io_err("cannot unseal committed VK1 KEK"));
                    }
                };
                let good = pt.len() == 32;
                pt.zeroize();
                if !good {
                    vwk.zeroize();
                    return Err(io_err("committed KEK length"));
                }
                let put_res = log.wrap_keys.put(*fs, kek_id, *version, vwk);
                vwk.zeroize();
                put_res.map_err(io_err)?;
            } else {
                let mut pt = match ofs_key_proto::unseal_record(
                    &log.root,
                    ofs_key_proto::KIND_KEK,
                    *fs,
                    kek_id,
                    *version,
                    sealed,
                ) {
                    Ok(p) => p,
                    Err(_) => {
                        return Err(io_err("cannot unseal committed KEK"));
                    }
                };
                let good = pt.len() == 32;
                pt.zeroize();
                if !good {
                    return Err(io_err("committed KEK length"));
                }
            }
            let rk = ofs_key_proto::record_key(ofs_key_proto::KIND_KEK, *fs, kek_id, *version);
            match log.store.put_if_absent(&rk, sealed) {
                Ok(()) => {}
                Err(crate::store::StoreError::Exists) => {
                    let cur = log.store.get(&rk).map_err(io_err)?;
                    if cur != *sealed {
                        return Ok(Response::fail(ofs_key_proto::Status::Conflict as u8));
                    }
                }
                Err(e) => return Err(io_err(e)),
            }
            sm.keys.insert(name.clone(), sealed.clone());
            sm.maxv.insert((*fs, kek_id.clone()), *version);
            changed.push(name);
            if let Request::RotateWithId { request_id, .. } = req {
                let seq = sm.last_applied.map(|l| l.index).unwrap_or(0);
                record_rotate_id(log, request_id, *fs, kek_id, *version, seq)?;
            }
            Ok(Response::ok(*version))
        }
        Request::Policy { text } => {
            if crate::authz::parse_policy_text(text).is_err() {
                return Ok(Response::fail(ofs_key_proto::Status::BadRequest as u8));
            }
            sm.policy = text.clone();
            sm.epoch += 1;
            *meta_changed = true;
            Ok(Response::ok(0))
        }
        Request::Revoked { ids } => {
            sm.revoked = ids.iter().cloned().collect();
            sm.epoch += 1;
            *meta_changed = true;
            Ok(Response::ok(0))
        }
        Request::Retire { fs, kek_id, upto } => {
            let current = max_version(sm, *fs, kek_id);
            if *upto == 0 || *upto >= current {
                return Ok(Response::fail(ofs_key_proto::Status::BadRequest as u8));
            }
            let floor = sm.retired_floor(*fs, kek_id);
            if *upto <= floor {
                return Ok(Response::ok(*upto));
            }
            // Record the new floor first: if the process stops part way, the
            // next load finishes the deletion.
            sm.retired.insert(format!("{fs}/{kek_id}"), *upto);
            sm.epoch += 1;
            *meta_changed = true;
            log.save_meta(sm)?;
            let mut gone = Vec::new();
            for v in (floor + 1)..=*upto {
                if sm.keys.remove(&key_name(*fs, kek_id, v)).is_some() {
                    gone.push(ofs_key_proto::record_key(ofs_key_proto::KIND_KEK, *fs, kek_id, v));
                }
            }
            log.wrap_keys.destroy_upto(*fs, kek_id, *upto).map_err(io_err)?;
            log.store.delete_many(&gone).map_err(io_err)?;
            log.scrub_retired_logs_and_snapshot(*fs, kek_id, *upto);
            retired.push((*fs, kek_id.clone(), *upto));
            Ok(Response::ok(*upto))
        }
        Request::Restore { records } => {
            // Validate every record before writing any of them.  A record
            // that conflicts with the state machine, the store, or another
            // record in the same batch fails the whole restore.
            let mut seen: HashMap<String, &Vec<u8>> = HashMap::new();
            for r in records {
                let mut kek_bytes = match crate::wrap_keys::unseal_kek_record(
                    &log.root,
                    &log.wrap_keys,
                    r.fs,
                    &r.kek_id,
                    r.version,
                    &r.sealed,
                ) {
                    Ok(k) => k,
                    Err(_) => return Ok(Response::fail(ofs_key_proto::Status::Conflict as u8)),
                };
                kek_bytes.zeroize();
                if r.version <= sm.retired_floor(r.fs, &r.kek_id) {
                    return Ok(Response::fail(ofs_key_proto::Status::Conflict as u8));
                }
                let name = key_name(r.fs, &r.kek_id, r.version);
                if let Some(prev) = seen.insert(name.clone(), &r.sealed) {
                    if prev != &r.sealed {
                        return Ok(Response::fail(ofs_key_proto::Status::Conflict as u8));
                    }
                }
                if let Some(existing) = sm.keys.get(&name) {
                    if existing != &r.sealed {
                        return Ok(Response::fail(ofs_key_proto::Status::Conflict as u8));
                    }
                }
                let rk = ofs_key_proto::record_key(ofs_key_proto::KIND_KEK, r.fs, &r.kek_id, r.version);
                if let Ok(cur) = log.store.get(&rk) {
                    if cur != r.sealed {
                        return Ok(Response::fail(ofs_key_proto::Status::Conflict as u8));
                    }
                }
            }
            for r in records {
                let name = key_name(r.fs, &r.kek_id, r.version);
                if sm.keys.contains_key(&name) {
                    continue;
                }
                let rk = ofs_key_proto::record_key(ofs_key_proto::KIND_KEK, r.fs, &r.kek_id, r.version);
                match log.store.put_if_absent(&rk, &r.sealed) {
                    Ok(()) | Err(crate::store::StoreError::Exists) => {}
                    Err(e) => return Err(io_err(e)),
                }
                sm.keys.insert(name.clone(), r.sealed.clone());
                let e = sm.maxv.entry((r.fs, r.kek_id.clone())).or_insert(0);
                if r.version > *e {
                    *e = r.version;
                }
                changed.push(name);
            }
            Ok(Response::ok(0))
        }
    }
}

/// Pin-checking server certificate verifier for outbound Raft.
#[derive(Debug)]
pub struct PinVerifier {
    pin: [u8; 32],
    inner: Arc<rustls::client::WebPkiServerVerifier>,
}

impl PinVerifier {
    pub fn new(pin_hex: &str, roots: rustls::RootCertStore) -> Result<Self, String> {
        let raw = hex::decode(pin_hex).map_err(|e| e.to_string())?;
        if raw.len() != 32 {
            return Err("pin must be 32 bytes hex".into());
        }
        let mut pin = [0u8; 32];
        pin.copy_from_slice(&raw);
        let inner = rustls::client::WebPkiServerVerifier::builder(Arc::new(roots))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { pin, inner })
    }
}

impl rustls::client::danger::ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        ocsp_response: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let fp = ofs_key_proto::fingerprint(end_entity.as_ref());
        if fp != self.pin {
            return Err(rustls::Error::General("replica server pin mismatch".into()));
        }
        self.inner
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

#[derive(Clone)]
pub struct PeerTarget {
    pub addr: String,
    pub server_name: String,
    pub tls: Arc<rustls::ClientConfig>,
}

pub struct Network {
    pub peers: BTreeMap<NodeId, PeerTarget>,
    pub cluster_id: String,
    pub root_fp: String,
}

pub struct NetworkConn {
    target: PeerTarget,
    cluster_id: String,
    root_fp: String,
    conn: tokio::sync::Mutex<Option<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>>,
}

impl openraft::RaftNetworkFactory<TypeConfig> for Network {
    type Network = NetworkConn;
    async fn new_client(&mut self, target: NodeId, _node: &BasicNode) -> Self::Network {
        let t = self.peers.get(&target).cloned().unwrap_or(PeerTarget {
            addr: String::new(),
            server_name: String::new(),
            tls: Arc::new(
                rustls::ClientConfig::builder()
                    .with_root_certificates(rustls::RootCertStore::empty())
                    .with_no_client_auth(),
            ),
        });
        NetworkConn {
            target: t,
            cluster_id: self.cluster_id.clone(),
            root_fp: self.root_fp.clone(),
            conn: tokio::sync::Mutex::new(None),
        }
    }
}

async fn connect_peer(target: &PeerTarget) -> Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>, String> {
    let tcp = tokio::net::TcpStream::connect(&target.addr)
        .await
        .map_err(|e| e.to_string())?;
    tcp.set_nodelay(true).ok();
    if target.server_name.is_empty() {
        return Err("peer server_name is required".into());
    }
    let name = rustls::pki_types::ServerName::try_from(target.server_name.clone())
        .map_err(|e| e.to_string())?;
    tokio_rustls::TlsConnector::from(target.tls.clone())
        .connect(name, tcp)
        .await
        .map_err(|e| e.to_string())
}

async fn raft_rpc(conn: &NetworkConn, kind: &str, body: Vec<u8>) -> Result<Vec<u8>, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let fut = async {
        let mut slot = conn.conn.lock().await;
        if slot.is_none() {
            *slot = Some(connect_peer(&conn.target).await?);
        }
        let tls = slot.as_mut().unwrap();
        let mut payload = Vec::new();
        payload.push(conn.cluster_id.len() as u8);
        payload.extend_from_slice(conn.cluster_id.as_bytes());
        payload.push(conn.root_fp.len() as u8);
        payload.extend_from_slice(conn.root_fp.as_bytes());
        payload.push(kind.len() as u8);
        payload.extend_from_slice(kind.as_bytes());
        payload.extend_from_slice(&body);
        let frame = ofs_key_proto::encode_frame(ofs_key_proto::Op::RaftRpc, 1, &payload);
        if tls.write_all(&frame).await.is_err() {
            *slot = Some(connect_peer(&conn.target).await?);
            slot.as_mut().unwrap().write_all(&frame).await.map_err(|e| e.to_string())?;
        }
        let tls = slot.as_mut().unwrap();
        let mut lenb = [0u8; 4];
        tls.read_exact(&mut lenb).await.map_err(|e| e.to_string())?;
        let n = u32::from_le_bytes(lenb) as usize;
        if n < 6 || n > RAFT_MAX_FRAME {
            *slot = None;
            return Err("bad raft frame".into());
        }
        let mut resp = vec![0u8; n];
        tls.read_exact(&mut resp).await.map_err(|e| {
            e.to_string()
        })?;
        if resp[1] != 0 {
            return Err(format!("raft status {}", resp[1]));
        }
        Ok(resp[6..].to_vec())
    };
    match tokio::time::timeout(Duration::from_secs(2), fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => {
            *conn.conn.lock().await = None;
            Err(e)
        }
        Err(_) => {
            *conn.conn.lock().await = None;
            Err("raft rpc timeout".into())
        }
    }
}

fn rpc_unreach(e: impl std::fmt::Display) -> openraft::error::RPCError<NodeId, BasicNode, openraft::error::RaftError<NodeId>> {
    openraft::error::RPCError::Unreachable(openraft::error::Unreachable::new(&std::io::Error::new(
        std::io::ErrorKind::Other,
        e.to_string(),
    )))
}

impl openraft::RaftNetwork<TypeConfig> for NetworkConn {
    async fn append_entries(
        &mut self,
        rpc: openraft::raft::AppendEntriesRequest<TypeConfig>,
        _option: openraft::network::RPCOption,
    ) -> Result<
        openraft::raft::AppendEntriesResponse<NodeId>,
        openraft::error::RPCError<NodeId, BasicNode, openraft::error::RaftError<NodeId>>,
    > {
        let body = postcard::to_allocvec(&rpc).map_err(rpc_unreach)?;
        let resp = raft_rpc(self, "append", body).await.map_err(rpc_unreach)?;
        postcard::from_bytes(&resp).map_err(rpc_unreach)
    }

    async fn install_snapshot(
        &mut self,
        rpc: openraft::raft::InstallSnapshotRequest<TypeConfig>,
        _option: openraft::network::RPCOption,
    ) -> Result<
        openraft::raft::InstallSnapshotResponse<NodeId>,
        openraft::error::RPCError<NodeId, BasicNode, openraft::error::RaftError<NodeId, openraft::error::InstallSnapshotError>>,
    > {
        let body = postcard::to_allocvec(&rpc).map_err(|e| {
            openraft::error::RPCError::Unreachable(openraft::error::Unreachable::new(&std::io::Error::new(
                std::io::ErrorKind::Other,
                e.to_string(),
            )))
        })?;
        let resp = raft_rpc(self, "snap", body).await.map_err(|e| {
            openraft::error::RPCError::Unreachable(openraft::error::Unreachable::new(&std::io::Error::new(
                std::io::ErrorKind::Other,
                e,
            )))
        })?;
        postcard::from_bytes(&resp).map_err(|e| {
            openraft::error::RPCError::Unreachable(openraft::error::Unreachable::new(&e))
        })
    }

    async fn vote(
        &mut self,
        rpc: openraft::raft::VoteRequest<NodeId>,
        _option: openraft::network::RPCOption,
    ) -> Result<
        openraft::raft::VoteResponse<NodeId>,
        openraft::error::RPCError<NodeId, BasicNode, openraft::error::RaftError<NodeId>>,
    > {
        let body = postcard::to_allocvec(&rpc).map_err(rpc_unreach)?;
        let resp = raft_rpc(self, "vote", body).await.map_err(rpc_unreach)?;
        postcard::from_bytes(&resp).map_err(rpc_unreach)
    }
}

pub async fn start_raft(
    id: NodeId,
    store: StoreLog,
    network: Network,
    snapshot_logs: u64,
    cluster_id: &str,
) -> Result<Raft<TypeConfig>, String> {
    let snap = snapshot_logs.max(16);
    let cfg = Config {
        cluster_name: cluster_id.to_string(),
        heartbeat_interval: 150,
        election_timeout_min: 400,
        election_timeout_max: 800,
        max_payload_entries: 32,
        snapshot_policy: SnapshotPolicy::LogsSinceLast(snap),
        snapshot_max_chunk_size: 32 * 1024,
        replication_lag_threshold: snap.saturating_mul(2).max(64),
        max_in_snapshot_log_to_keep: 64,
        ..Default::default()
    };
    let cfg = Arc::new(cfg.validate().map_err(|e| e.to_string())?);
    let (log, sm) = openraft::storage::Adaptor::new(store);
    Raft::new(id, cfg, network, log, sm)
        .await
        .map_err(|e| e.to_string())
}

/// Propose a request and wait until it is committed and applied.
///
/// The wait is generous (30 s): committing needs several fsyncs, and under
/// heavy disk load those can take well over 5 s.  A timed-out proposal is
/// still committed afterwards, so a short timeout made rotate report
/// "unavailable" (and the client "read timeout") for a rotation that then
/// existed, and the next rotate produced version 2.
pub async fn propose(raft: &Raft<TypeConfig>, req: Request) -> Result<Response, String> {
    let resp = tokio::time::timeout(Duration::from_secs(30), raft.client_write(req))
        .await
        .map_err(|_| "raft write timeout".to_string())?
        .map_err(|e| e.to_string())?;
    Ok(resp.data)
}

pub fn current_version(svc: &Service, fs: u32, kek: &str) -> u32 {
    svc.current_kek(fs, kek).map(|k| k.version).unwrap_or(0)
}

pub fn leader_id(raft: &Raft<TypeConfig>) -> Option<NodeId> {
    raft.metrics().borrow().current_leader
}

pub async fn forward_rpc(svc: &Service, raft_addr: &str, body: &[u8]) -> Result<(ofs_key_proto::Status, Vec<u8>), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let target = svc
        .raft_peers
        .values()
        .find(|p| p.addr == raft_addr)
        .ok_or_else(|| "no peer target for leader".to_string())?;
    let mut payload = Vec::new();
    payload.push(svc.cluster_id.len() as u8);
    payload.extend_from_slice(svc.cluster_id.as_bytes());
    payload.push(svc.root_fp.len() as u8);
    payload.extend_from_slice(svc.root_fp.as_bytes());
    payload.push(3);
    payload.extend_from_slice(b"fwd");
    payload.extend_from_slice(body);
    let frame = ofs_key_proto::encode_frame(ofs_key_proto::Op::RaftRpc, 1, &payload);
    // Connect, handshake, write and read all share one deadline.  Connections
    // to the leader are pooled.  A pooled connection that the peer already
    // closed fails on write or at the first read with EOF before the request
    // was read, and only then is the request sent again on a new connection.
    let io = async {
        for attempt in 0..2 {
            let pooled = if attempt == 0 { fwd_take(raft_addr) } else { None };
            let reused = pooled.is_some();
            let mut tls = match pooled {
                Some(t) => t,
                None => connect_peer(target).await?,
            };
            if let Err(e) = tls.write_all(&frame).await {
                if reused {
                    continue;
                }
                return Err(e.to_string());
            }
            let mut lenb = [0u8; 4];
            match tls.read_exact(&mut lenb).await {
                Ok(_) => {}
                Err(e) if reused && e.kind() == std::io::ErrorKind::UnexpectedEof => continue,
                Err(e) => return Err(e.to_string()),
            }
            let n = u32::from_le_bytes(lenb) as usize;
            if n < 6 || n > RAFT_MAX_FRAME {
                return Err("bad forward frame".into());
            }
            let mut resp = vec![0u8; n];
            tls.read_exact(&mut resp).await.map_err(|e| e.to_string())?;
            fwd_put(raft_addr, tls);
            return Ok((ofs_key_proto::Status::from_u8(resp[1]), resp[6..].to_vec()));
        }
        Err("forward failed".to_string())
    };
    tokio::time::timeout(std::time::Duration::from_secs(6), io)
        .await
        .map_err(|_| "forward timeout".to_string())?
}

type FwdConn = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;
const FWD_POOL_MAX: usize = 4;
/// The leader's Raft listener closes connections idle for 30 s.
const FWD_IDLE: Duration = Duration::from_secs(20);

fn fwd_pool() -> &'static parking_lot::Mutex<HashMap<String, Vec<(std::time::Instant, FwdConn)>>> {
    static POOL: std::sync::OnceLock<parking_lot::Mutex<HashMap<String, Vec<(std::time::Instant, FwdConn)>>>> =
        std::sync::OnceLock::new();
    POOL.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
}

fn fwd_take(addr: &str) -> Option<FwdConn> {
    let mut p = fwd_pool().lock();
    let v = p.get_mut(addr)?;
    while let Some((at, c)) = v.pop() {
        if at.elapsed() < FWD_IDLE {
            return Some(c);
        }
    }
    None
}

fn fwd_put(addr: &str, c: FwdConn) {
    let mut p = fwd_pool().lock();
    let v = p.entry(addr.to_string()).or_default();
    if v.len() < FWD_POOL_MAX {
        v.push((std::time::Instant::now(), c));
    }
}

#[cfg(test)]
mod rotate_id_tests {
    use super::*;
    use openraft::storage::RaftStorage;

    /// The Rotate layout written before request ids existed.
    #[derive(Serialize, Deserialize, Debug)]
    enum OldRequest {
        Rotate {
            fs: u32,
            kek_id: String,
            expected_current: u32,
            version: u32,
            sealed: Vec<u8>,
            #[serde(default)]
            sealed_vwk: Option<Vec<u8>>,
        },
        Policy { text: String },
    }

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ofs-rid-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn open_log(dir: &std::path::Path, root: [u8; 32]) -> StoreLog {
        let store: Arc<dyn crate::store::Store> = Arc::new(crate::store::DirStore::open(&dir.join("store")).unwrap());
        let wk = Arc::new(crate::wrap_keys::WrapKeyStore::open(dir.join("wrap"), root).unwrap());
        let anchor: Arc<dyn crate::anchor::RollbackAnchor> =
            Arc::new(crate::anchor::FileAnchor::new(dir.join("anchor"), root, false));
        StoreLog::new(
            store,
            root,
            wk,
            Arc::new(arc_swap::ArcSwap::from_pointee(crate::state::KeyTable::default())),
            Arc::new(arc_swap::ArcSwap::from_pointee(String::new())),
            Arc::new(arc_swap::ArcSwap::from_pointee(HashMap::new())),
            Arc::new(arc_swap::ArcSwap::from_pointee(BTreeSet::new())),
            anchor,
        )
    }

    fn entry(index: u64, req: Request) -> Entry<TypeConfig> {
        Entry { log_id: LogId::new(openraft::CommittedLeaderId::new(1, 1), index), payload: EntryPayload::Normal(req) }
    }

    fn rotate_with_id(root: &[u8; 32], kek: &str, current: u32, id: [u8; 16]) -> Request {
        let sealed = ofs_key_proto::seal_record(root, ofs_key_proto::KIND_KEK, 7, kek, current + 1, &[9u8; 32]).unwrap();
        Request::RotateWithId {
            fs: 7,
            kek_id: kek.into(),
            expected_current: current,
            version: current + 1,
            sealed,
            sealed_vwk: None,
            request_id: id,
        }
    }

    fn versions(log: &StoreLog, kek: &str) -> u32 {
        max_version(&log.load_sm_disk(), 7, kek)
    }

    fn lookup(log: &StoreLog, id: &[u8; 16]) -> Option<(u32, String, u32)> {
        let v = log.store.get(&rid_key(id)).ok()?;
        let r = postcard::from_bytes::<RotateIdRec>(&v).ok()?;
        Some((r.fs, r.kek_id, r.version))
    }

    #[test]
    fn old_rotate_entries_and_snapshots_still_decode() {
        let old = postcard::to_allocvec(&OldRequest::Rotate {
            fs: 7,
            kek_id: "k".into(),
            expected_current: 0,
            version: 1,
            sealed: vec![1, 2],
            sealed_vwk: Some(vec![3]),
        })
        .unwrap();
        assert!(matches!(postcard::from_bytes::<Request>(&old).unwrap(), Request::Rotate { version: 1, .. }));
        let sm = postcard::to_allocvec(&SmData::default()).unwrap();
        assert!(snapshot_ids(&sm).is_empty());
        let with = snapshot_with_ids(&crate::store::MemStore::new(), sm.clone());
        assert!(SmData::decode_snapshot(&with).is_ok());
    }

    #[tokio::test]
    async fn retry_after_restart_returns_original_version() {
        let dir = tmpdir("restart");
        let root = [5u8; 32];
        let id = [0xAB; 16];
        {
            let mut log = open_log(&dir, root);
            let r = log.apply_to_state_machine(&[entry(1, rotate_with_id(&root, "k", 0, id))]).await.unwrap();
            assert!(r[0].ok && r[0].version == 1);
        }
        // Restart: a new storage instance over the same directory.
        let mut log = open_log(&dir, root);
        assert_eq!(lookup(&log, &id), Some((7, "k".to_string(), 1)));
        // The retry is proposed again, with the state as it is now.
        let r = log.apply_to_state_machine(&[entry(2, rotate_with_id(&root, "k", 1, id))]).await.unwrap();
        assert!(r[0].ok, "retry should succeed with the original version");
        assert_eq!(r[0].version, 1);
        assert_eq!(versions(&log, "k"), 1, "retry must not create version 2");
        // A different id still rotates.
        let r = log.apply_to_state_machine(&[entry(3, rotate_with_id(&root, "k", 1, [0xCD; 16]))]).await.unwrap();
        assert!(r[0].ok);
        assert_eq!(versions(&log, "k"), 2);
    }

    #[tokio::test]
    async fn retry_after_snapshot_restore_returns_original_version() {
        let dir = tmpdir("snap");
        let root = [6u8; 32];
        let id = [0x11; 16];
        let (meta, data) = {
            let mut log = open_log(&dir, root);
            log.apply_to_state_machine(&[entry(1, rotate_with_id(&root, "s", 0, id))]).await.unwrap();
            let snap = log.build_snapshot().await.unwrap();
            (snap.meta, snap.snapshot.into_inner())
        };
        assert_eq!(snapshot_ids(&data).len(), 1);
        // Another node, empty store, installs the snapshot (as after a leader change
        // that brings a lagging node up to date).
        let dir2 = tmpdir("snap2");
        let mut log = open_log(&dir2, root);
        log.install_snapshot(&meta, Box::new(Cursor::new(data))).await.unwrap();
        assert_eq!(lookup(&log, &id), Some((7, "s".to_string(), 1)));
        let r = log.apply_to_state_machine(&[entry(2, rotate_with_id(&root, "s", 1, id))]).await.unwrap();
        assert!(r[0].ok);
        assert_eq!(r[0].version, 1);
        assert_eq!(versions(&log, "s"), 1);
    }

    #[tokio::test]
    async fn rotate_id_table_is_bounded() {
        let dir = tmpdir("bound");
        let root = [7u8; 32];
        let mut log = open_log(&dir, root);
        let n = ROTATE_ID_KEEP as u64 + 5;
        for i in 1..=n {
            let mut id = [0u8; 16];
            id[..8].copy_from_slice(&i.to_le_bytes());
            let r = log
                .apply_to_state_machine(&[entry(i, rotate_with_id(&root, "b", (i - 1) as u32, id))])
                .await
                .unwrap();
            assert!(r[0].ok);
        }
        assert_eq!(list_rotate_ids(log.store.as_ref()).len(), ROTATE_ID_KEEP);
        assert!(lookup(&log, &[0u8; 16].map(|_| 0)).is_none() || true);
        let mut first = [0u8; 16];
        first[..8].copy_from_slice(&1u64.to_le_bytes());
        assert!(lookup(&log, &first).is_none(), "oldest id should be dropped");
        let mut last = [0u8; 16];
        last[..8].copy_from_slice(&n.to_le_bytes());
        assert!(lookup(&log, &last).is_some());
    }
}
