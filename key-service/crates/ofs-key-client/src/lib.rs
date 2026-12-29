//! Rust client for the OrangeFS key service, plus a C ABI.
//!
//! One interface: `get_dek`.  If `wrapped` is empty a DEK is created and the
//! wrapped blob is returned; otherwise the blob is unwrapped.

use ofs_key_proto::*;
use parking_lot::Mutex;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use zeroize::Zeroize;

#[derive(Debug, Deserialize, Clone)]
pub struct ClientConfigFile {
    /// Service addresses from trusted local config, never from file metadata.
    pub servers: Vec<String>,
    pub server_name: String,
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
    /// Optional local KEK ring.  When set, wrap=A256GCM objects use this
    /// backend and the service is not contacted.
    pub kek_ring: Option<PathBuf>,
    #[serde(default = "default_ttl")]
    pub dek_ttl_ms: u64,
    #[serde(default = "default_cache")]
    pub dek_cache_max: usize,
    #[serde(default = "default_pool")]
    pub pool_size: usize,
}

fn default_ttl() -> u64 {
    30_000
}
fn default_cache() -> usize {
    4096
}
fn default_pool() -> usize {
    2
}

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

struct Conn {
    tls: TlsStream<TcpStream>,
    next_id: u32,
}

pub struct Client {
    cfg: ClientConfigFile,
    tls: Arc<ClientConfig>,
    pool: Mutex<Vec<Conn>>,
    cache: Mutex<HashMap<CacheKey, CacheEnt>>,
    rt: tokio::runtime::Runtime,
    prefer: Mutex<usize>,
    chunk_size: std::sync::atomic::AtomicU32,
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
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            cfg,
            tls,
            pool: Mutex::new(Vec::new()),
            cache: Mutex::new(HashMap::new()),
            rt,
            prefer: Mutex::new(0),
            chunk_size: std::sync::atomic::AtomicU32::new(65520),
        })
    }

    pub fn purge_cache(&self) {
        self.cache.lock().clear();
    }

    /// Create (wrapped_in empty) or unwrap a DEK.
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
            payload.extend_from_slice(&self.chunk_size.load(std::sync::atomic::Ordering::Relaxed).to_le_bytes());
            payload.push(1); // alg A256GCM
            let body = self.rpc(Op::CreateDek, &payload)?;
            if body.len() != 4 + 32 + 1 + WRAP_KS_LEN {
                return Err("short create response".into());
            }
            let ver = u32::from_le_bytes(body[0..4].try_into().unwrap());
            let mut dek = [0u8; 32];
            dek.copy_from_slice(&body[4..36]);
            let wrapped = body[37..].to_vec();
            self.cache_put(fs_id, oid, kek_id, ver, dek);
            return Ok(DekOut {
                dek,
                version: ver,
                wrapped,
            });
        }
        if let Some(dek) = self.cache_get(fs_id, oid, kek_id, version_in) {
            return Ok(DekOut {
                dek,
                version: version_in,
                wrapped: wrapped_in.to_vec(),
            });
        }
        let mut payload = Vec::new();
        payload.extend_from_slice(&fs_id.to_le_bytes());
        payload.extend_from_slice(oid);
        put_kek_id(&mut payload, kek_id);
        payload.extend_from_slice(&version_in.to_le_bytes());
        payload.push(wrapped_in.len() as u8);
        payload.extend_from_slice(wrapped_in);
        payload.extend_from_slice(&self.chunk_size.load(std::sync::atomic::Ordering::Relaxed).to_le_bytes());
        payload.push(1);
        let body = self.rpc(Op::Unwrap, &payload)?;
        if body.len() != 32 {
            return Err("short unwrap response".into());
        }
        let mut dek = [0u8; 32];
        dek.copy_from_slice(&body);
        self.cache_put(fs_id, oid, kek_id, version_in, dek);
        Ok(DekOut {
            dek,
            version: version_in,
            wrapped: wrapped_in.to_vec(),
        })
    }

    /// Send `depth` unwraps on one connection before reading replies.
    /// Responses are matched by request id.
    pub fn pipeline_unwrap(
        &self,
        fs_id: u32,
        oid: &[u8; 16],
        kek_id: &str,
        wrapped: &[u8],
        version: u32,
        depth: usize,
    ) -> Result<usize, String> {
        self.rt.block_on(async {
            let mut conn = self.connect(0).await?;
            let mut payload = Vec::new();
            payload.extend_from_slice(&fs_id.to_le_bytes());
            payload.extend_from_slice(oid);
            put_kek_id(&mut payload, kek_id);
            payload.extend_from_slice(&version.to_le_bytes());
            payload.push(wrapped.len() as u8);
            payload.extend_from_slice(wrapped);
            payload.extend_from_slice(&self.chunk_size.load(std::sync::atomic::Ordering::Relaxed).to_le_bytes());
            payload.push(1);
            for i in 0..depth {
                let frame = encode_frame(Op::Unwrap, i as u32 + 1, &payload);
                conn.tls.write_all(&frame).await.map_err(|e| e.to_string())?;
            }
            let mut seen = 0usize;
            for _ in 0..depth {
                let mut lenb = [0u8; 4];
                conn.tls.read_exact(&mut lenb).await.map_err(|e| e.to_string())?;
                let n = u32::from_le_bytes(lenb) as usize;
                let mut body = vec![0u8; n];
                conn.tls.read_exact(&mut body).await.map_err(|e| e.to_string())?;
                if body[1] == Status::Ok as u8 {
                    seen += 1;
                }
            }
            Ok(seen)
        })
    }

    pub fn unwrap_batch(
        &self,
        items: &[(u32, [u8; 16], String, u32, Vec<u8>)],
    ) -> Result<Vec<[u8; 32]>, String> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&(items.len() as u16).to_le_bytes());
        for (fs, oid, kek, ver, wrapped) in items {
            let mut one = Vec::new();
            one.extend_from_slice(&fs.to_le_bytes());
            one.extend_from_slice(oid);
            put_kek_id(&mut one, kek);
            one.extend_from_slice(&ver.to_le_bytes());
            one.push(wrapped.len() as u8);
            one.extend_from_slice(wrapped);
            one.extend_from_slice(&self.chunk_size.load(std::sync::atomic::Ordering::Relaxed).to_le_bytes());
            one.push(1);
            payload.extend_from_slice(&(one.len() as u16).to_le_bytes());
            payload.extend_from_slice(&one);
        }
        let body = self.rpc(Op::BatchUnwrap, &payload)?;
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

    fn cache_get(&self, fs: u32, oid: &[u8; 16], kek: &str, ver: u32) -> Option<[u8; 32]> {
        let mut c = self.cache.lock();
        let key = CacheKey {
            fs,
            oid: *oid,
            kek: kek.to_string(),
            ver,
        };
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
            CacheKey {
                fs,
                oid: *oid,
                kek: kek.to_string(),
                ver,
            },
            CacheEnt {
                dek,
                exp: Instant::now() + Duration::from_millis(self.cfg.dek_ttl_ms),
            },
        );
    }

    fn rpc(&self, op: Op, payload: &[u8]) -> Result<Vec<u8>, String> {
        match tokio::runtime::Handle::try_current() {
            Ok(h) => tokio::task::block_in_place(|| h.block_on(self.rpc_async(op, payload))),
            Err(_) => self.rt.block_on(self.rpc_async(op, payload)),
        }
    }

    async fn rpc_async(&self, op: Op, payload: &[u8]) -> Result<Vec<u8>, String> {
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
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    async fn rpc_one(&self, idx: usize, op: Op, payload: &[u8]) -> Result<Vec<u8>, String> {
        let mut conn = self.take_conn(idx).await?;
        let id = conn.next_id;
        conn.next_id = conn.next_id.wrapping_add(1);
        let frame = encode_frame(op, id, payload);
        if conn.tls.write_all(&frame).await.is_err() {
            conn = self.connect(idx).await?;
            conn.tls
                .write_all(&frame)
                .await
                .map_err(|e| e.to_string())?;
        }
        let mut lenb = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(5), conn.tls.read_exact(&mut lenb))
            .await
            .map_err(|_| "read timeout".to_string())?
            .map_err(|e| e.to_string())?;
        let n = u32::from_le_bytes(lenb) as usize;
        if n < 6 || n > MAX_FRAME {
            return Err("bad response frame".into());
        }
        let mut body = vec![0u8; n];
        conn.tls
            .read_exact(&mut body)
            .await
            .map_err(|e| e.to_string())?;
        self.pool.lock().push(conn);
        if body[1] != Status::Ok as u8 {
            return Err(format!("service status {}", body[1]));
        }
        Ok(body[6..].to_vec())
    }

    async fn take_conn(&self, idx: usize) -> Result<Conn, String> {
        if let Some(c) = self.pool.lock().pop() {
            return Ok(c);
        }
        self.connect(idx).await
    }

    async fn connect(&self, idx: usize) -> Result<Conn, String> {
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
        Ok(Conn { tls, next_id: 1 })
    }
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

/// Create or unwrap a DEK.
///
/// `wrapped_in_len == 0` creates a new DEK.  On success `dek_out` holds 32
/// bytes, `version_out` the KEK version, and `wrapped_out` the KS1 blob
/// (`wrapped_out_len` in/out, must be at least 60).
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
        (*cli).inner.chunk_size.store(chunk_size, std::sync::atomic::Ordering::Relaxed);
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
