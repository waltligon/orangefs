//! ofs-mac-nfs: a loopback NFSv3 server that exposes one or more OrangeFS
//! file systems (or local directories, for testing) to the NFS client built
//! into macOS. No kernel extension, no macFUSE, no root.
pub mod backend;
pub mod config;
pub mod export;
pub mod local;
pub mod pool;

#[cfg(feature = "orangefs")]
pub mod ffi;
#[cfg(feature = "orangefs")]
pub mod orangefs;

use std::net::SocketAddr;
use std::sync::Arc;

use crate::backend::FsBackend;
use crate::config::{Config, ExportSpec};
use crate::export::{Export, MultiExport};

/// Build the export table described by the configuration.
pub async fn build_exports(cfg: &Config) -> Result<MultiExport, String> {
    let mut exports = Vec::new();
    #[cfg(feature = "orangefs")]
    let pool = pool::BlockingPool::new(cfg.io_threads);
    #[cfg(feature = "orangefs")]
    let mut creds: Option<Arc<orangefs::CredSource>> = None;

    for e in &cfg.exports {
        let backend: Arc<dyn FsBackend> = match &e.spec {
            ExportSpec::Local { path } => Arc::new(
                local::LocalDirBackend::new(path)
                    .map_err(|err| format!("export {}: cannot open {}: {:?}", e.name, path.display(), err))?,
            ),
            ExportSpec::OrangeFs { tabfile, fs } => {
                #[cfg(feature = "orangefs")]
                {
                    if let Some(t) = tabfile {
                        std::env::set_var("PVFS2TAB_FILE", t);
                    }
                    ffi::enc_configure(
                        cfg.kek_ring.as_ref().and_then(|p| p.to_str()),
                        cfg.kek_file.as_ref().and_then(|p| p.to_str()),
                    );
                    if creds.is_none() {
                        let key = cfg.client_key.as_ref().map(|p| p.to_string_lossy().into_owned());
                        let cert = cfg.client_cert.as_ref().map(|p| p.to_string_lossy().into_owned());
                        creds = Some(Arc::new(orangefs::CredSource::new(
                            cfg.uid,
                            cfg.gid,
                            cfg.cred_ttl,
                            key,
                            cert,
                            cfg.issuer_host.clone(),
                            cfg.signing_alg.clone(),
                            cfg.cred_refresh,
                        )?));
                    }
                    let b = orangefs::OrangeFsBackend::open(
                        &e.name,
                        fs.as_deref(),
                        creds.as_ref().unwrap().clone(),
                        pool.clone(),
                    )
                    .await
                    .map_err(|err| format!("export {}: {err}", e.name))?;
                    Arc::new(b)
                }
                #[cfg(not(feature = "orangefs"))]
                {
                    let _ = (tabfile, fs);
                    return Err(format!(
                        "export {}: orangefs backend requires a build with --features orangefs",
                        e.name
                    ));
                }
            }
        };
        tracing::info!("export /{} -> {}", e.name, backend.describe());
        exports.push(Export { name: e.name.clone(), backend });
    }
    let key = load_handle_key(cfg.handle_key.as_deref())?;
    Ok(MultiExport::new(exports, cfg.read_only, key))
}

/// Default location of the per-install handle key.
pub fn default_handle_key_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    if cfg!(target_os = "macos") {
        return home.map(|h| h.join("Library/Application Support/OrangeFS/ofs-mac-nfs-handle.key"));
    }
    if let Some(s) = std::env::var_os("XDG_STATE_HOME") {
        return Some(std::path::PathBuf::from(s).join("ofs-mac-nfs/handle.key"));
    }
    home.map(|h| h.join(".local/state/ofs-mac-nfs/handle.key"))
}

/// Reads the 32-byte handle key, creating it (mode 0600) on first use. The
/// key must survive restarts, or clients' handles go stale.
pub fn load_handle_key(path: Option<&std::path::Path>) -> Result<[u8; 32], String> {
    use std::io::{Read, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let path = match path {
        Some(p) => p.to_path_buf(),
        None => default_handle_key_path().ok_or("no handle_key path and no HOME")?,
    };
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() && !dir.exists() {
            std::fs::create_dir_all(dir).map_err(|e| format!("handle key dir {}: {e}", dir.display()))?;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
        Ok(mut f) => {
            let mut k = [0u8; 32];
            std::fs::File::open("/dev/urandom")
                .and_then(|mut r| r.read_exact(&mut k))
                .map_err(|e| format!("handle key: random source: {e}"))?;
            f.write_all(&k).and_then(|_| f.sync_all()).map_err(|e| format!("handle key {}: {e}", path.display()))?;
            Ok(k)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = std::fs::metadata(&path).map_err(|e| format!("handle key {}: {e}", path.display()))?;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err(format!("handle key {} must not be readable by group or others", path.display()));
            }
            let mut k = [0u8; 32];
            let mut f = std::fs::File::open(&path).map_err(|e| format!("handle key {}: {e}", path.display()))?;
            f.read_exact(&mut k).map_err(|_| format!("handle key {} is not 32 bytes", path.display()))?;
            Ok(k)
        }
        Err(e) => Err(format!("handle key {}: {e}", path.display())),
    }
}

/// Bind strictly to the configured loopback address.
pub async fn bind(addr: SocketAddr, fs: MultiExport) -> std::io::Result<nfsserve::tcp::NFSTcpListener<MultiExport>> {
    if !addr.ip().is_loopback() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to bind a non-loopback address",
        ));
    }
    nfsserve::tcp::NFSTcpListener::bind(&addr.to_string(), fs).await
}

pub async fn bind_arc(
    addr: std::net::SocketAddr,
    fs: std::sync::Arc<export::MultiExport>,
) -> std::io::Result<nfsserve::tcp::NFSTcpListener<export::MultiExport>> {
    nfsserve::tcp::NFSTcpListener::bind_arc(&addr.to_string(), fs).await
}

#[cfg(unix)]
pub fn bind_unix(
    path: impl AsRef<std::path::Path>,
    fs: std::sync::Arc<export::MultiExport>,
) -> std::io::Result<nfsserve::tcp::NFSUnixListener<export::MultiExport>> {
    nfsserve::tcp::NFSUnixListener::bind(path, fs)
}
