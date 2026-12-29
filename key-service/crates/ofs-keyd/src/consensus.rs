//! Raft control plane for KEK versions, policy and revocations.
//!
//! Unwrap stays in memory.  A version is installed only when Raft applies a
//! committed log entry, which happens only after a majority has stored it.

use crate::state::{KekVersion, Service};
use openraft::storage::{RaftLogReader, RaftSnapshotBuilder, RaftStorage};
use openraft::{
    BasicNode, Config, Entry, EntryPayload, LogId, LogState, Raft, Snapshot, SnapshotMeta,
    StorageError, StoredMembership, Vote,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

pub type NodeId = u64;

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
        version: u32,
        sealed: Vec<u8>,
    },
    Policy {
        text: String,
    },
    Revoked {
        ids: Vec<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct SmData {
    pub last_applied: Option<LogId<NodeId>>,
    pub membership: StoredMembership<NodeId, BasicNode>,
    /// fs, kek, version -> sealed record
    pub keys: BTreeMap<String, Vec<u8>>,
    pub policy: String,
    pub revoked: BTreeSet<String>,
}

fn key_name(fs: u32, kek: &str, ver: u32) -> String {
    format!("{fs}/{kek}/{ver}")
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
    keys: Arc<arc_swap::ArcSwap<crate::state::KeyTable>>,
    policy: Arc<arc_swap::ArcSwap<String>>,
    revoked: Arc<arc_swap::ArcSwap<BTreeSet<String>>>,
}

impl StoreLog {
    pub fn new(
        store: Arc<dyn crate::store::Store>,
        root: [u8; 32],
        keys: Arc<arc_swap::ArcSwap<crate::state::KeyTable>>,
        policy: Arc<arc_swap::ArcSwap<String>>,
        revoked: Arc<arc_swap::ArcSwap<BTreeSet<String>>>,
    ) -> Self {
        Self {
            store,
            root,
            keys,
            policy,
            revoked,
        }
    }

    fn log_key(index: u64) -> Vec<u8> {
        let mut k = b"raft/log/".to_vec();
        k.extend_from_slice(&index.to_be_bytes());
        k
    }

    fn load_sm(&self) -> SmData {
        match self.store.get(b"raft/sm") {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
            Err(_) => SmData::default(),
        }
    }

    fn save_sm(&self, sm: &SmData) -> Result<(), StorageError<NodeId>> {
        let b = serde_json::to_vec(sm).map_err(io_err)?;
        self.store.put(b"raft/sm", &b).map_err(io_err)
    }

    fn publish(&self, sm: &SmData) {
        let mut table = crate::state::KeyTable::default();
        for (name, sealed) in &sm.keys {
            let mut parts = name.splitn(3, '/');
            let fs: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            let _ = parts.next();
            // kek ids may contain '/'; stored as fs/kek/version with version last
            let Some((left, ver_s)) = name.rsplit_once('/') else { continue };
            let Some((_, kek)) = left.split_once('/') else { continue };
            let ver: u32 = ver_s.parse().unwrap_or(0);
            let fs2: u32 = left.split_once('/').and_then(|(f, _)| f.parse().ok()).unwrap_or(fs);
            if let Ok(pt) = ofs_key_proto::unseal_record(&self.root, ofs_key_proto::KIND_KEK, fs2, kek, ver, sealed)
            {
                if pt.len() == 32 {
                    let mut raw = [0u8; 32];
                    raw.copy_from_slice(&pt);
                    table
                        .keys
                        .entry((fs2, kek.to_string()))
                        .or_default()
                        .push(KekVersion { version: ver, kek: raw });
                }
            }
        }
        for vs in table.keys.values_mut() {
            vs.sort_by_key(|k| k.version);
        }
        self.keys.store(Arc::new(table));
        self.policy.store(Arc::new(sm.policy.clone()));
        self.revoked.store(Arc::new(sm.revoked.clone()));
    }

    /// Fail closed if any sealed KEK record cannot be opened.
    pub fn verify_records(&self) -> Result<(), String> {
        let sm = self.load_sm();
        for (name, sealed) in &sm.keys {
            let Some((left, ver_s)) = name.rsplit_once('/') else {
                return Err("bad key name".into());
            };
            let Some((fs_s, kek)) = left.split_once('/') else {
                return Err("bad key name".into());
            };
            let fs: u32 = fs_s.parse().map_err(|_| "bad fs")?;
            let ver: u32 = ver_s.parse().map_err(|_| "bad version")?;
            ofs_key_proto::unseal_record(&self.root, ofs_key_proto::KIND_KEK, fs, kek, ver, sealed)
                .map_err(|_| format!("tampered record {name}"))?;
        }
        Ok(())
    }
}

impl StoreLog {
    fn publish_policy(&self, sm: &SmData) {
        self.policy.store(Arc::new(sm.policy.clone()));
        self.revoked.store(Arc::new(sm.revoked.clone()));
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
                Ok(b) => out.push(serde_json::from_slice(&b).map_err(io_err)?),
                Err(_) => break,
            }
        }
        Ok(out)
    }
}

impl RaftSnapshotBuilder<TypeConfig> for StoreLog {
    async fn build_snapshot(&mut self) -> Result<Snapshot<TypeConfig>, StorageError<NodeId>> {
        let sm = self.load_sm();
        let data = serde_json::to_vec(&sm).map_err(io_err)?;
        let meta = SnapshotMeta {
            last_log_id: sm.last_applied,
            last_membership: sm.membership.clone(),
            snapshot_id: format!("snap-{}", sm.last_applied.map(|l| l.index).unwrap_or(0)),
        };
        self.store.put(b"raft/snap", &data).map_err(io_err)?;
        self.store
            .put(b"raft/snapmeta", &serde_json::to_vec(&meta).map_err(io_err)?)
            .map_err(io_err)?;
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
        let b = serde_json::to_vec(vote).map_err(io_err)?;
        self.store.put(b"raft/vote", &b).map_err(io_err)
    }

    async fn read_vote(&mut self) -> Result<Option<Vote<NodeId>>, StorageError<NodeId>> {
        match self.store.get(b"raft/vote") {
            Ok(b) => Ok(Some(serde_json::from_slice(&b).map_err(io_err)?)),
            Err(_) => Ok(None),
        }
    }

    async fn get_log_state(&mut self) -> Result<LogState<TypeConfig>, StorageError<NodeId>> {
        let last_purged = match self.store.get(b"raft/purged") {
            Ok(b) => serde_json::from_slice(&b).ok(),
            Err(_) => None,
        };
        let mut last = last_purged;
        let mut i = last.map(|l: LogId<NodeId>| l.index + 1).unwrap_or(0);
        loop {
            match self.store.get(&Self::log_key(i)) {
                Ok(b) => {
                    let e: Entry<TypeConfig> = serde_json::from_slice(&b).map_err(io_err)?;
                    last = Some(e.log_id);
                    i += 1;
                }
                Err(_) => break,
            }
        }
        Ok(LogState {
            last_purged_log_id: last_purged,
            last_log_id: last,
        })
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        StoreLog::new(
            self.store.clone(),
            self.root,
            self.keys.clone(),
            self.policy.clone(),
            self.revoked.clone(),
        )
    }

    async fn append_to_log<I>(&mut self, entries: I) -> Result<(), StorageError<NodeId>>
    where
        I: IntoIterator<Item = Entry<TypeConfig>> + openraft::OptionalSend,
    {
        for e in entries {
            let b = serde_json::to_vec(&e).map_err(io_err)?;
            self.store.put(&Self::log_key(e.log_id.index), &b).map_err(io_err)?;
        }
        Ok(())
    }

    async fn delete_conflict_logs_since(&mut self, log_id: LogId<NodeId>) -> Result<(), StorageError<NodeId>> {
        let mut i = log_id.index;
        loop {
            let k = Self::log_key(i);
            if self.store.get(&k).is_err() {
                break;
            }
            self.store.delete(&k).map_err(io_err)?;
            i += 1;
        }
        Ok(())
    }

    async fn purge_logs_upto(&mut self, log_id: LogId<NodeId>) -> Result<(), StorageError<NodeId>> {
        let b = serde_json::to_vec(&log_id).map_err(io_err)?;
        self.store.put(b"raft/purged", &b).map_err(io_err)?;
        for i in 0..=log_id.index {
            let _ = self.store.delete(&Self::log_key(i));
        }
        Ok(())
    }

    async fn last_applied_state(
        &mut self,
    ) -> Result<(Option<LogId<NodeId>>, StoredMembership<NodeId, BasicNode>), StorageError<NodeId>> {
        let sm = self.load_sm();
        self.publish(&sm);
        Ok((sm.last_applied, sm.membership))
    }

    async fn apply_to_state_machine(
        &mut self,
        entries: &[Entry<TypeConfig>],
    ) -> Result<Vec<Response>, StorageError<NodeId>> {
        let mut sm = self.load_sm();
        let mut replies = Vec::new();
        for e in entries {
            sm.last_applied = Some(e.log_id);
            match &e.payload {
                EntryPayload::Blank => replies.push(Response { ok: true }),
                EntryPayload::Membership(m) => {
                    sm.membership = StoredMembership::new(Some(e.log_id), m.clone());
                    replies.push(Response { ok: true });
                }
                EntryPayload::Normal(req) => {
                    match req {
                        Request::Rotate { fs, kek_id, version, sealed } => {
                            // verify seal before accepting into the state machine
                            let pt = ofs_key_proto::unseal_record(
                                &self.root,
                                ofs_key_proto::KIND_KEK,
                                *fs,
                                kek_id,
                                *version,
                                sealed,
                            )
                            .map_err(io_err)?;
                            if pt.len() != 32 {
                                return Err(io_err("bad kek length"));
                            }
                            sm.keys.insert(key_name(*fs, kek_id, *version), sealed.clone());
                            let rk = ofs_key_proto::record_key(ofs_key_proto::KIND_KEK, *fs, kek_id, *version);
                            match self.store.put_if_absent(&rk, sealed) {
                                Ok(()) => {}
                                Err(crate::store::StoreError::Exists) => {
                                    let cur = self.store.get(&rk).map_err(io_err)?;
                                    if cur != *sealed {
                                        // Replay must not replace an already sealed version.
                                        ofs_key_proto::unseal_record(
                                            &self.root,
                                            ofs_key_proto::KIND_KEK,
                                            *fs,
                                            kek_id,
                                            *version,
                                            &cur,
                                        )
                                        .map_err(io_err)?;
                                    }
                                }
                                Err(e) => return Err(io_err(e)),
                            }
                        }
                        Request::Policy { text } => sm.policy = text.clone(),
                        Request::Revoked { ids } => {
                            sm.revoked = ids.iter().cloned().collect();
                        }
                    }
                    replies.push(Response { ok: true });
                }
            }
        }
        self.save_sm(&sm)?;
        self.publish(&sm);
        Ok(replies)
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        StoreLog::new(
            self.store.clone(),
            self.root,
            self.keys.clone(),
            self.policy.clone(),
            self.revoked.clone(),
        )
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
        let mut sm: SmData = serde_json::from_slice(&data).map_err(io_err)?;
        sm.last_applied = meta.last_log_id;
        sm.membership = meta.last_membership.clone();
        self.save_sm(&sm)?;
        self.store.put(b"raft/snap", &data).map_err(io_err)?;
        self.publish(&sm);
        Ok(())
    }

    async fn get_current_snapshot(&mut self) -> Result<Option<Snapshot<TypeConfig>>, StorageError<NodeId>> {
        let meta = match self.store.get(b"raft/snapmeta") {
            Ok(b) => serde_json::from_slice(&b).map_err(io_err)?,
            Err(_) => return Ok(None),
        };
        let data = self.store.get(b"raft/snap").map_err(io_err)?;
        Ok(Some(Snapshot {
            meta,
            snapshot: Box::new(Cursor::new(data)),
        }))
    }
}

pub struct Network {
    pub peers: BTreeMap<NodeId, String>,
    pub tls: Arc<rustls::ClientConfig>,
    pub server_name: String,
}

pub struct NetworkConn {
    addr: String,
    tls: Arc<rustls::ClientConfig>,
    server_name: String,
}

impl openraft::RaftNetworkFactory<TypeConfig> for Network {
    type Network = NetworkConn;
    async fn new_client(&mut self, target: NodeId, _node: &BasicNode) -> Self::Network {
        NetworkConn {
            addr: self.peers.get(&target).cloned().unwrap_or_default(),
            tls: self.tls.clone(),
            server_name: self.server_name.clone(),
        }
    }
}

async fn raft_rpc(conn: &NetworkConn, kind: &str, body: Vec<u8>) -> Result<Vec<u8>, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let fut = async {
        let tcp = tokio::net::TcpStream::connect(&conn.addr)
            .await
            .map_err(|e| e.to_string())?;
        tcp.set_nodelay(true).ok();
        let name = rustls::pki_types::ServerName::try_from(conn.server_name.clone())
            .map_err(|e| e.to_string())?;
        let mut tls = tokio_rustls::TlsConnector::from(conn.tls.clone())
            .connect(name, tcp)
            .await
            .map_err(|e| e.to_string())?;
        let mut payload = Vec::new();
        payload.push(kind.len() as u8);
        payload.extend_from_slice(kind.as_bytes());
        payload.extend_from_slice(&body);
        let frame = ofs_key_proto::encode_frame(ofs_key_proto::Op::RaftRpc, 1, &payload);
        tls.write_all(&frame).await.map_err(|e| e.to_string())?;
        let mut lenb = [0u8; 4];
        tls.read_exact(&mut lenb).await.map_err(|e| e.to_string())?;
        let n = u32::from_le_bytes(lenb) as usize;
        if n < 6 || n > ofs_key_proto::MAX_FRAME {
            return Err("bad raft frame".into());
        }
        let mut resp = vec![0u8; n];
        tls.read_exact(&mut resp).await.map_err(|e| e.to_string())?;
        if resp[1] != 0 {
            return Err(format!("raft status {}", resp[1]));
        }
        Ok(resp[6..].to_vec())
    };
    tokio::time::timeout(Duration::from_secs(2), fut)
        .await
        .map_err(|_| "raft rpc timeout".to_string())?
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
        let body = serde_json::to_vec(&rpc).unwrap();
        let resp = raft_rpc(self, "append", body).await.map_err(|e| {
            openraft::error::RPCError::Unreachable(openraft::error::Unreachable::new(&std::io::Error::new(
                std::io::ErrorKind::Other,
                e,
            )))
        })?;
        serde_json::from_slice(&resp).map_err(|e| {
            openraft::error::RPCError::Unreachable(openraft::error::Unreachable::new(&e))
        })
    }

    async fn install_snapshot(
        &mut self,
        rpc: openraft::raft::InstallSnapshotRequest<TypeConfig>,
        _option: openraft::network::RPCOption,
    ) -> Result<
        openraft::raft::InstallSnapshotResponse<NodeId>,
        openraft::error::RPCError<NodeId, BasicNode, openraft::error::RaftError<NodeId, openraft::error::InstallSnapshotError>>,
    > {
        let body = serde_json::to_vec(&rpc).unwrap();
        let resp = raft_rpc(self, "snap", body).await.map_err(|e| {
            openraft::error::RPCError::Unreachable(openraft::error::Unreachable::new(&std::io::Error::new(
                std::io::ErrorKind::Other,
                e,
            )))
        })?;
        serde_json::from_slice(&resp).map_err(|e| {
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
        let body = serde_json::to_vec(&rpc).unwrap();
        let resp = raft_rpc(self, "vote", body).await.map_err(|e| {
            openraft::error::RPCError::Unreachable(openraft::error::Unreachable::new(&std::io::Error::new(
                std::io::ErrorKind::Other,
                e,
            )))
        })?;
        serde_json::from_slice(&resp).map_err(|e| {
            openraft::error::RPCError::Unreachable(openraft::error::Unreachable::new(&e))
        })
    }
}

pub async fn start_raft(
    id: NodeId,
    store: StoreLog,
    network: Network,
) -> Result<Raft<TypeConfig>, String> {
    let cfg = Config {
        heartbeat_interval: 150,
        election_timeout_min: 400,
        election_timeout_max: 800,
        ..Default::default()
    };
    let cfg = Arc::new(cfg.validate().map_err(|e| e.to_string())?);
    let (log, sm) = openraft::storage::Adaptor::new(store);
    Raft::new(id, cfg, network, log, sm)
        .await
        .map_err(|e| e.to_string())
}

impl StoreLog {
    fn clone_for_raft(&self) -> Self {
        StoreLog::new(
            self.store.clone(),
            self.root,
            self.keys.clone(),
            self.policy.clone(),
            self.revoked.clone(),
        )
    }
}

/// Propose a request and wait until it is committed and applied.
pub async fn propose(raft: &Raft<TypeConfig>, req: Request) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(5), raft.client_write(req))
        .await
        .map_err(|_| "raft write timeout".to_string())?
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn current_version(svc: &Service, fs: u32, kek: &str) -> u32 {
    svc.current_kek(fs, kek).map(|k| k.version).unwrap_or(0)
}
