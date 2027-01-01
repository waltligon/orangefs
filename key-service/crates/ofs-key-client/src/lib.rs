//! Rust client for the OrangeFS key service, plus a C ABI.
//!
//! Connections are persistent and multiplexed.  Concurrent unwraps that
//! arrive together are coalesced into one batch.  Each server has its own
//! pool.  TLS session tickets are kept in the shared ClientConfig.

use ofs_key_proto::*;
use parking_lot::Mutex;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{oneshot, Mutex as AsyncMutex, Semaphore};
use tokio_rustls::client::TlsStream;
use zeroize::Zeroize;


/// True when a rotate payload already carries a trailing 16-byte request id
/// after `fs u32 | kek id`.
fn rotate_payload_has_id(payload: &[u8]) -> bool {
    let mut c = Cursor::new(payload);
    if c.u32().is_err() || c.kek_id().is_err() {
        return false;
    }
    c.rest() >= 16
}

const WINDOW: usize = 32;
const COALESCE_US: u64 = 15;

#[derive(Debug, Deserialize, Clone)]
pub struct ClientConfigFile {
    pub servers: Vec<String>,
    pub server_name: String,
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
    pub kek_ring: Option<PathBuf>,
    #[serde(default = "default_ttl")]
    pub dek_ttl_ms: u64,
    #[serde(default = "default_cache")]
    pub dek_cache_max: usize,
    #[serde(default = "default_pool")]
    pub pool_size: usize,
}

fn default_ttl() -> u64 { 30_000 }
fn default_cache() -> usize { 4096 }
fn default_pool() -> usize { 2 }

#[derive(Clone, Hash, PartialEq, Eq)]
struct CacheKey {
    fs: u32,
    oid: [u8; 16],
    kek: String,
    ver: u32,
}

struct CacheEnt {
    dek: [u8; 32],
    exp: Instant,
}

impl Drop for CacheEnt {
    fn drop(&mut self) {
        self.dek.zeroize();
    }
}

struct Mux {
    /// Frames queue here; one writer task drains all ready frames per write.
    write: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    pending: Mutex<HashMap<u32, oneshot::Sender<Result<Vec<u8>, String>>>>,
    next_id: AtomicU32,
    window: Semaphore,
    alive: AtomicU32,
}

struct ServerPool {
    conns: Mutex<Vec<Arc<Mux>>>,
}

pub struct Client {
    cfg: ClientConfigFile,
    tls: Arc<ClientConfig>,
    pools: Vec<ServerPool>,
    rr: Vec<AtomicU32>,
    cache: Mutex<HashMap<CacheKey, CacheEnt>>,
    rt: tokio::runtime::Runtime,
    prefer: Mutex<usize>,
    chunk_size: AtomicU32,
    coalescer: Mutex<Vec<CoalesceItem>>,
    last_resumed: AtomicU32,
    handshakes: AtomicU64,
    resumed: AtomicU64,
}

struct CoalesceItem {
    fs: u32,
    oid: [u8; 16],
    kek: String,
    ver: u32,
    wrapped: Vec<u8>,
    tx: oneshot::Sender<Result<[u8; 32], String>>,
}

impl Client {
    pub fn open(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let cfg: ClientConfigFile = toml::from_str(&text).map_err(|e| e.to_string())?;
        if cfg.servers.is_empty() && cfg.kek_ring.is_none() {
            return Err("client config has no servers and no kek_ring".into());
        }
        let _ = rustls::crypto::ring::default_provider().install_default();
        let tls = build_tls(&cfg)?;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let n = cfg.servers.len().max(1);
        let mut pools = Vec::with_capacity(n);
        let mut rr = Vec::with_capacity(n);
        for _ in 0..n {
            pools.push(ServerPool { conns: Mutex::new(Vec::new()) });
            rr.push(AtomicU32::new(0));
        }
        Ok(Self {
            cfg,
            tls,
            pools,
            rr,
            cache: Mutex::new(HashMap::new()),
            rt,
            prefer: Mutex::new(0),
            chunk_size: AtomicU32::new(65520),
            coalescer: Mutex::new(Vec::new()),
            last_resumed: AtomicU32::new(0),
            handshakes: AtomicU64::new(0),
            resumed: AtomicU64::new(0),
        })
    }

    pub fn purge_cache(&self) {
        self.cache.lock().clear();
    }

    pub fn handshake_stats(&self) -> (u64, u64) {
        (self.handshakes.load(Ordering::Relaxed), self.resumed.load(Ordering::Relaxed))
    }

    pub fn last_handshake_resumed(&self) -> bool {
        self.last_resumed.load(Ordering::Relaxed) != 0
    }

    /// Open a fresh connection to server 0 and report whether the session resumed.
    pub fn probe_handshake(&self) -> Result<bool, String> {
        self.block_on(async {
            let mux = self.connect(0).await?;
            drop(mux);
            Ok(self.last_handshake_resumed())
        })
    }

    pub fn get_dek(
        &self,
        fs_id: u32,
        oid: &[u8; 16],
        kek_id: &str,
        wrapped_in: &[u8],
        version_in: u32,
    ) -> Result<DekOut, String> {
        if !kek_id_valid(kek_id) {
            return Err("bad kek id".into());
        }
        if wrapped_in.is_empty() {
            let mut payload = Vec::new();
            payload.extend_from_slice(&fs_id.to_le_bytes());
            payload.extend_from_slice(oid);
            put_kek_id(&mut payload, kek_id);
            payload.extend_from_slice(&self.chunk_size.load(Ordering::Relaxed).to_le_bytes());
            payload.push(1);
            let body = self.rpc(Op::CreateDek, &payload)?;
            if body.len() != 4 + 32 + 1 + WRAP_KS_LEN {
                return Err("short create response".into());
            }
            let ver = u32::from_le_bytes(body[0..4].try_into().unwrap());
            let mut dek = [0u8; 32];
            dek.copy_from_slice(&body[4..36]);
            let wrapped = body[37..].to_vec();
            self.cache_put(fs_id, oid, kek_id, ver, dek);
            return Ok(DekOut { dek, version: ver, wrapped });
        }
        if let Some(dek) = self.cache_get(fs_id, oid, kek_id, version_in) {
            return Ok(DekOut {
                dek,
                version: version_in,
                wrapped: wrapped_in.to_vec(),
            });
        }
        match self.unwrap_coalesced(fs_id, oid, kek_id, wrapped_in, version_in) {
            Ok(dek) => {
                self.cache_put(fs_id, oid, kek_id, version_in, dek);
                Ok(DekOut {
                    dek,
                    version: version_in,
                    wrapped: wrapped_in.to_vec(),
                })
            }
            Err(e) => {
                if is_denial(&e) {
                    self.purge_cache();
                }
                Err(e)
            }
        }
    }

    fn unwrap_coalesced(
        &self,
        fs: u32,
        oid: &[u8; 16],
        kek: &str,
        wrapped: &[u8],
        ver: u32,
    ) -> Result<[u8; 32], String> {
        self.block_on(async {
            let (tx, rx) = oneshot::channel();
            let lead = {
                let mut q = self.coalescer.lock();
                q.push(CoalesceItem {
                    fs,
                    oid: *oid,
                    kek: kek.to_string(),
                    ver,
                    wrapped: wrapped.to_vec(),
                    tx,
                });
                q.len() == 1
            };
            if lead {
                // tokio timers round up to about 1 ms.  Yield so concurrent
                // callers can join this batch without a timer tick.
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                let batch = {
                    let mut q = self.coalescer.lock();
                    std::mem::take(&mut *q)
                };
                self.flush_coalesce(batch).await;
            }
            rx.await.map_err(|_| "coalesce dropped".to_string())?
        })
    }

    async fn flush_coalesce(&self, batch: Vec<CoalesceItem>) {
        if batch.len() == 1 {
            let it = batch.into_iter().next().unwrap();
            let payload = unwrap_payload(it.fs, &it.oid, &it.kek, it.ver, &it.wrapped, self.chunk_size.load(Ordering::Relaxed));
            let r = self.rpc_async(Op::Unwrap, &payload).await.and_then(|body| {
                if body.len() != 32 {
                    Err("short unwrap".into())
                } else {
                    let mut d = [0u8; 32];
                    d.copy_from_slice(&body);
                    Ok(d)
                }
            });
            let _ = it.tx.send(r);
            return;
        }
        let items: Vec<(u32, [u8; 16], String, u32, Vec<u8>)> = batch
            .iter()
            .map(|it| (it.fs, it.oid, it.kek.clone(), it.ver, it.wrapped.clone()))
            .collect();
        match self.unwrap_batch_async(&items).await {
            Ok(deks) if deks.len() == batch.len() => {
                for (it, dek) in batch.into_iter().zip(deks) {
                    let _ = it.tx.send(Ok(dek));
                }
            }
            Ok(_) => {
                for it in batch {
                    let _ = it.tx.send(Err("batch length".into()));
                }
            }
            Err(e) => {
                for it in batch {
                    let _ = it.tx.send(Err(e.clone()));
                }
            }
        }
    }

    /// Pipeline `depth` unwraps on a persistent connection with a sliding window.
    pub fn pipeline_unwrap(
        &self,
        fs_id: u32,
        oid: &[u8; 16],
        kek_id: &str,
        wrapped: &[u8],
        version: u32,
        depth: usize,
    ) -> Result<usize, String> {
        self.block_on(async {
            let mux = self.take_mux(0).await?;
            let payload = unwrap_payload(fs_id, oid, kek_id, version, wrapped, self.chunk_size.load(Ordering::Relaxed));
            let mut rxs = Vec::new();
            for _ in 0..depth {
                rxs.push(self.send_on(&mux, Op::Unwrap, &payload).await?);
            }
            let mut seen = 0usize;
            for rx in rxs {
                if rx.await.map_err(|_| "reply dropped".to_string())?.is_ok() {
                    seen += 1;
                }
            }
            Ok(seen)
        })
    }

    /// One `Op::Unwrap` request, no coalescing and no cache.
    pub async fn unwrap_async(&self, fs: u32, oid: &[u8; 16], kek: &str, wrapped: &[u8], ver: u32) -> Result<[u8; 32], String> {
        let payload = unwrap_payload(fs, oid, kek, ver, wrapped, self.chunk_size.load(Ordering::Relaxed));
        let body = self.rpc_async(Op::Unwrap, &payload).await?;
        if body.len() != 32 {
            return Err("short unwrap".into());
        }
        let mut d = [0u8; 32];
        d.copy_from_slice(&body);
        Ok(d)
    }

    /// Blocking form of [`Client::unwrap_async`].
    pub fn unwrap_direct(&self, fs: u32, oid: &[u8; 16], kek: &str, wrapped: &[u8], ver: u32) -> Result<[u8; 32], String> {
        self.block_on(self.unwrap_async(fs, oid, kek, wrapped, ver))
    }

    /// Async batch unwrap for callers that run their own runtime.
    pub async fn unwrap_batch_pub(
        &self,
        items: &[(u32, [u8; 16], String, u32, Vec<u8>)],
    ) -> Result<Vec<[u8; 32]>, String> {
        self.unwrap_batch_async(items).await
    }

    pub fn unwrap_batch(
        &self,
        items: &[(u32, [u8; 16], String, u32, Vec<u8>)],
    ) -> Result<Vec<[u8; 32]>, String> {
        self.block_on(self.unwrap_batch_async(items))
    }

    async fn unwrap_batch_async(
        &self,
        items: &[(u32, [u8; 16], String, u32, Vec<u8>)],
    ) -> Result<Vec<[u8; 32]>, String> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&(items.len() as u16).to_le_bytes());
        for (fs, oid, kek, ver, wrapped) in items {
            let one = unwrap_payload(*fs, oid, kek, *ver, wrapped, self.chunk_size.load(Ordering::Relaxed));
            payload.extend_from_slice(&(one.len() as u16).to_le_bytes());
            payload.extend_from_slice(&one);
        }
        let body = self.rpc_async(Op::BatchUnwrap, &payload).await?;
        if body.len() < 2 {
            return Err("short batch".into());
        }
        let n = u16::from_le_bytes(body[0..2].try_into().unwrap()) as usize;
        if body.len() != 2 + n * 32 {
            return Err("batch length".into());
        }
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let mut d = [0u8; 32];
            d.copy_from_slice(&body[2 + i * 32..2 + (i + 1) * 32]);
            out.push(d);
        }
        Ok(out)
    }

    pub fn admin_rpc(&self, op: Op, payload: &[u8]) -> Result<Vec<u8>, String> {
        self.rpc(op, payload)
    }

    fn cache_get(&self, fs: u32, oid: &[u8; 16], kek: &str, ver: u32) -> Option<[u8; 32]> {
        let mut c = self.cache.lock();
        let key = CacheKey { fs, oid: *oid, kek: kek.to_string(), ver };
        if let Some(e) = c.get(&key) {
            if e.exp > Instant::now() {
                return Some(e.dek);
            }
        }
        c.remove(&key);
        None
    }

    fn cache_put(&self, fs: u32, oid: &[u8; 16], kek: &str, ver: u32, dek: [u8; 32]) {
        let mut c = self.cache.lock();
        if c.len() >= self.cfg.dek_cache_max {
            c.clear();
        }
        c.insert(
            CacheKey { fs, oid: *oid, kek: kek.to_string(), ver },
            CacheEnt { dek, exp: Instant::now() + Duration::from_millis(self.cfg.dek_ttl_ms) },
        );
    }

    fn block_on<T>(&self, fut: impl std::future::Future<Output = T>) -> T {
        match tokio::runtime::Handle::try_current() {
            Ok(h) => tokio::task::block_in_place(|| h.block_on(fut)),
            Err(_) => self.rt.block_on(fut),
        }
    }

    fn rpc(&self, op: Op, payload: &[u8]) -> Result<Vec<u8>, String> {
        self.block_on(self.rpc_async(op, payload))
    }

    async fn rpc_async(&self, op: Op, payload: &[u8]) -> Result<Vec<u8>, String> {
        // A rotate carries a random request id, generated once per call, so
        // that a retry of this same call (another server after a timeout or a
        // dropped reply) is recognised by ofs-keyd and does not rotate twice.
        let tagged;
        // A caller that already appended a request id (ofs-key-cli
        // --request-id) keeps it, so a retry can reuse the same id.
        let has_id = op == Op::Rotate && rotate_payload_has_id(payload);
        let payload = if op == Op::Rotate && !has_id {
            let mut p = payload.to_vec();
            let mut rid = [0u8; 16];
            rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut rid);
            p.extend_from_slice(&rid);
            tagged = p;
            &tagged[..]
        } else {
            payload
        };
        let mut last = "no servers".to_string();
        let start = *self.prefer.lock();
        let n = self.cfg.servers.len();
        for off in 0..n {
            let idx = (start + off) % n;
            match self.rpc_one(idx, op, payload).await {
                Ok(v) => {
                    *self.prefer.lock() = idx;
                    return Ok(v);
                }
                Err(e) => {
                    if is_denial(&e) {
                        return Err(e);
                    }
                    last = e;
                }
            }
        }
        Err(last)
    }

    async fn rpc_one(&self, idx: usize, op: Op, payload: &[u8]) -> Result<Vec<u8>, String> {
        let mux = self.take_mux(idx).await?;
        let rx = self.send_on(&mux, op, payload).await?;
        // Allow for slow durable commits on the server (ofs-keyd waits up to
        // 30 s for a proposal to commit, and then waits up to 60 s more for a
        // timed-out rotate to show up) instead of giving up after 5 s.
        match tokio::time::timeout(Duration::from_secs(120), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err("reply dropped".into()),
            Err(_) => Err("read timeout".into()),
        }
    }

    async fn send_on(
        &self,
        mux: &Mux,
        op: Op,
        payload: &[u8],
    ) -> Result<oneshot::Receiver<Result<Vec<u8>, String>>, String> {
        let _permit = mux.window.acquire().await.map_err(|e| e.to_string())?;
        // Permit is released by the reader when the reply arrives.  We cannot
        // hold it here, so forget it and let the reader add_permits.
        std::mem::forget(_permit);
        let id = mux.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        mux.pending.lock().insert(id, tx);
        let frame = encode_frame(op, id, payload);
        if mux.write.send(frame).is_err() {
            mux.alive.store(0, Ordering::Relaxed);
            mux.window.add_permits(1);
            mux.pending.lock().remove(&id);
            return Err("write failed".into());
        }
        Ok(rx)
    }

    /// Round-robin over the live connections in this server's pool, opening
    /// new ones until the pool holds `pool_size`.
    async fn take_mux(&self, idx: usize) -> Result<Arc<Mux>, String> {
        let want = self.cfg.pool_size.max(1);
        {
            let mut pool = self.pools[idx].conns.lock();
            pool.retain(|c| c.alive.load(Ordering::Relaxed) != 0);
            if pool.len() >= want {
                let i = self.rr[idx].fetch_add(1, Ordering::Relaxed) as usize % pool.len();
                return Ok(pool[i].clone());
            }
        }
        let mux = self.connect(idx).await?;
        let mut pool = self.pools[idx].conns.lock();
        if pool.len() < want {
            pool.push(mux.clone());
        }
        Ok(mux)
    }

    async fn connect(&self, idx: usize) -> Result<Arc<Mux>, String> {
        let addr = &self.cfg.servers[idx];
        let tcp = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr))
            .await
            .map_err(|_| "connect timeout".to_string())?
            .map_err(|e| e.to_string())?;
        tcp.set_nodelay(true).ok();
        let name = ServerName::try_from(self.cfg.server_name.clone()).map_err(|e| e.to_string())?;
        let connector = tokio_rustls::TlsConnector::from(self.tls.clone());
        let tls = tokio::time::timeout(Duration::from_secs(3), connector.connect(name, tcp))
            .await
            .map_err(|_| "handshake timeout".to_string())?
            .map_err(|e| e.to_string())?;
        self.handshakes.fetch_add(1, Ordering::Relaxed);
        let resumed = tls.get_ref().1.handshake_kind() == Some(rustls::HandshakeKind::Resumed);
        self.last_resumed.store(resumed as u32, Ordering::Relaxed);
        if resumed {
            self.resumed.fetch_add(1, Ordering::Relaxed);
        }
        let (rd, mut wr) = tokio::io::split(tls);
        let (wtx, mut wrx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let mux = Arc::new(Mux {
            write: wtx,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU32::new(1),
            window: Semaphore::new(WINDOW),
            alive: AtomicU32::new(1),
        });
        let mux2 = mux.clone();
        tokio::spawn(async move {
            reader_loop(mux2, rd).await;
        });
        let mux3 = Arc::downgrade(&mux);
        tokio::spawn(async move {
            let mut out = Vec::with_capacity(16 * 1024);
            while let Some(first) = wrx.recv().await {
                out.clear();
                out.extend_from_slice(&first);
                while out.len() < 256 * 1024 {
                    match wrx.try_recv() {
                        Ok(more) => out.extend_from_slice(&more),
                        Err(_) => break,
                    }
                }
                if wr.write_all(&out).await.is_err() || wr.flush().await.is_err() {
                    if let Some(m) = mux3.upgrade() {
                        m.alive.store(0, Ordering::Relaxed);
                    }
                    break;
                }
            }
        });
        Ok(mux)
    }
}

async fn reader_loop(mux: Arc<Mux>, mut rd: tokio::io::ReadHalf<TlsStream<TcpStream>>) {
    loop {
        let mut lenb = [0u8; 4];
        let read_hdr = tokio::time::timeout(Duration::from_secs(30), rd.read_exact(&mut lenb)).await;
        let Ok(Ok(_)) = read_hdr else { break };
        let n = u32::from_le_bytes(lenb) as usize;
        if n < 6 || n > MAX_FRAME {
            break;
        }
        let mut body = vec![0u8; n];
        let read_body = tokio::time::timeout(Duration::from_secs(5), rd.read_exact(&mut body)).await;
        if !matches!(read_body, Ok(Ok(_))) {
            break;
        }
        let req_id = u32::from_le_bytes(body[2..6].try_into().unwrap());
        let status = body[1];
        let result = if status == Status::Ok as u8 {
            Ok(body[6..].to_vec())
        } else {
            Err(format!("service status {status}"))
        };
        if let Some(tx) = mux.pending.lock().remove(&req_id) {
            let _ = tx.send(result);
        }
        mux.window.add_permits(1);
    }
    mux.alive.store(0, Ordering::Relaxed);
    let pending: Vec<_> = mux.pending.lock().drain().map(|(_, tx)| tx).collect();
    for tx in pending {
        let _ = tx.send(Err("connection closed".into()));
    }
}

/// Typed status carried in a service error string.
pub fn error_status(e: &str) -> Option<Status> {
    e.strip_prefix("service status ")
        .and_then(|n| n.parse::<u8>().ok())
        .map(Status::from_u8)
}

/// Denied or Revoked: the caller lost access.  Such an error purges the
/// DEK cache and is not retried on another server.
pub fn is_denial(e: &str) -> bool {
    matches!(error_status(e), Some(Status::Denied) | Some(Status::Revoked))
}

fn unwrap_payload(fs: u32, oid: &[u8; 16], kek: &str, ver: u32, wrapped: &[u8], cs: u32) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&fs.to_le_bytes());
    payload.extend_from_slice(oid);
    put_kek_id(&mut payload, kek);
    payload.extend_from_slice(&ver.to_le_bytes());
    payload.push(wrapped.len() as u8);
    payload.extend_from_slice(wrapped);
    payload.extend_from_slice(&cs.to_le_bytes());
    payload.push(1);
    payload
}

pub struct DekOut {
    pub dek: [u8; 32],
    pub version: u32,
    pub wrapped: Vec<u8>,
}

impl Drop for DekOut {
    fn drop(&mut self) {
        self.dek.zeroize();
    }
}

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, String> {
    let mut rd = BufReader::new(File::open(path).map_err(|e| e.to_string())?);
    rustls_pemfile::certs(&mut rd)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

fn load_key(path: &Path) -> Result<PrivateKeyDer<'static>, String> {
    let mut rd = BufReader::new(File::open(path).map_err(|e| e.to_string())?);
    rustls_pemfile::private_key(&mut rd)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no key".into())
}

fn build_tls(cfg: &ClientConfigFile) -> Result<Arc<ClientConfig>, String> {
    let mut roots = RootCertStore::empty();
    for c in load_certs(&cfg.ca)? {
        roots.add(c).map_err(|e| e.to_string())?;
    }
    let mut cc = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_client_auth_cert(load_certs(&cfg.cert)?, load_key(&cfg.key)?)
        .map_err(|e| e.to_string())?;
    cc.alpn_protocols = vec![b"ofs-key/1".to_vec()];
    cc.resumption = rustls::client::Resumption::in_memory_sessions(256);
    Ok(Arc::new(cc))
}

/* ---------------------------------------------------------------- C ABI */

pub struct OfsKeyClient {
    inner: Client,
}

#[no_mangle]
pub unsafe extern "C" fn ofs_key_client_open(
    config_path: *const libc::c_char,
    out: *mut *mut OfsKeyClient,
) -> i32 {
    if config_path.is_null() || out.is_null() {
        return -1;
    }
    let path = match std::ffi::CStr::from_ptr(config_path).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    match Client::open(Path::new(path)) {
        Ok(c) => {
            *out = Box::into_raw(Box::new(OfsKeyClient { inner: c }));
            0
        }
        Err(_) => -2,
    }
}

#[no_mangle]
pub unsafe extern "C" fn ofs_key_client_close(cli: *mut OfsKeyClient) {
    if !cli.is_null() {
        drop(Box::from_raw(cli));
    }
}

#[no_mangle]
pub unsafe extern "C" fn ofs_key_client_purge(cli: *mut OfsKeyClient) {
    if !cli.is_null() {
        (*cli).inner.purge_cache();
    }
}

#[no_mangle]
pub unsafe extern "C" fn ofs_key_get_dek(
    cli: *mut OfsKeyClient,
    fs_id: u32,
    oid: *const u8,
    kek_id: *const libc::c_char,
    wrapped_in: *const u8,
    wrapped_in_len: u32,
    version_in: u32,
    chunk_size: u32,
    dek_out: *mut u8,
    version_out: *mut u32,
    wrapped_out: *mut u8,
    wrapped_out_len: *mut u32,
) -> i32 {
    if cli.is_null() || oid.is_null() || kek_id.is_null() || dek_out.is_null() {
        return -1;
    }
    let kek = match std::ffi::CStr::from_ptr(kek_id).to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };
    let mut oid_a = [0u8; 16];
    std::ptr::copy_nonoverlapping(oid, oid_a.as_mut_ptr(), 16);
    let wrapped = if wrapped_in_len == 0 {
        &[][..]
    } else if wrapped_in.is_null() {
        return -1;
    } else {
        std::slice::from_raw_parts(wrapped_in, wrapped_in_len as usize)
    };
    if chunk_size != 0 {
        (*cli).inner.chunk_size.store(chunk_size, Ordering::Relaxed);
    }
    match (*cli).inner.get_dek(fs_id, &oid_a, kek, wrapped, version_in) {
        Ok(out) => {
            std::ptr::copy_nonoverlapping(out.dek.as_ptr(), dek_out, 32);
            if !version_out.is_null() {
                *version_out = out.version;
            }
            if !wrapped_out.is_null() && !wrapped_out_len.is_null() {
                if (*wrapped_out_len as usize) < out.wrapped.len() {
                    return -3;
                }
                std::ptr::copy_nonoverlapping(out.wrapped.as_ptr(), wrapped_out, out.wrapped.len());
                *wrapped_out_len = out.wrapped.len() as u32;
            }
            0
        }
        Err(_) => -4,
    }
}
