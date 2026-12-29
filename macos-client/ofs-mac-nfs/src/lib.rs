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
    Ok(MultiExport::new(exports, cfg.read_only))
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
