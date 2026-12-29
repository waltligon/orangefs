mod audit;
mod authz;
mod config;
mod handler;
mod replica;
mod state;
mod store;
mod unseal;

use authz::{GroupAuthorizer, IdentityMap, Revocation};
use clap::Parser;
use config::{Config, StorageConfig};
use handler::handle;
use ofs_key_proto::*;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{RootCertStore, ServerConfig};
use state::{KeyTable, Service};
use std::fs::File;
use std::io::BufReader;
use std::sync::Arc;
use store::{DirStore, Store, TroveStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use unseal::{FileUnseal, Unseal};
use x509_parser::prelude::*;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    config: std::path::PathBuf,
}

fn load_certs(path: &std::path::Path) -> Result<Vec<CertificateDer<'static>>, String> {
    let mut rd = BufReader::new(File::open(path).map_err(|e| e.to_string())?);
    rustls_pemfile::certs(&mut rd)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

fn load_key(path: &std::path::Path) -> Result<PrivateKeyDer<'static>, String> {
    let mut rd = BufReader::new(File::open(path).map_err(|e| e.to_string())?);
    rustls_pemfile::private_key(&mut rd)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no private key".into())
}

fn roots_from(path: &std::path::Path) -> Result<RootCertStore, String> {
    let mut roots = RootCertStore::empty();
    for c in load_certs(path)? {
        roots.add(c).map_err(|e| e.to_string())?;
    }
    Ok(roots)
}

fn cn_from_cert(der: &[u8]) -> Option<String> {
    let (_, cert) = X509Certificate::from_der(der).ok()?;
    for rdn in cert.subject().iter_common_name() {
        if let Ok(s) = rdn.as_str() {
            return Some(s.to_string());
        }
    }
    None
}

fn build_server_tls(cfg: &Config) -> Result<Arc<ServerConfig>, String> {
    let roots = roots_from(&cfg.client_ca)?;
    let verifier = WebPkiClientVerifier::builder(Arc::new(roots))
        .build()
        .map_err(|e| e.to_string())?;
    let mut sc = ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(load_certs(&cfg.cert)?, load_key(&cfg.key)?)
        .map_err(|e| e.to_string())?;
    sc.alpn_protocols = vec![b"ofs-key/1".to_vec()];
    Ok(Arc::new(sc))
}

fn build_replica_tls(cfg: &Config) -> Result<Arc<rustls::ClientConfig>, String> {
    let roots = roots_from(&cfg.client_ca)?;
    let cert = cfg.replica_cert.as_ref().unwrap_or(&cfg.cert);
    let key = cfg.replica_key.as_ref().unwrap_or(&cfg.key);
    let mut cc = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_client_auth_cert(load_certs(cert)?, load_key(key)?)
        .map_err(|e| e.to_string())?;
    cc.alpn_protocols = vec![b"ofs-key/1".to_vec()];
    Ok(Arc::new(cc))
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("ofs_keyd=info".parse().unwrap()),
        )
        .init();
    let args = Args::parse();
    if let Err(e) = run(args).await {
        eprintln!("ofs-keyd: {e}");
        std::process::exit(1);
    }
}

async fn run(args: Args) -> Result<(), String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cfg = Config::load(&args.config)?;
    let unseal = FileUnseal::new(&cfg.root_key_file);
    eprintln!(
        "ofs-keyd: unseal backend {} (file backend is DEV-ONLY)",
        unseal.label()
    );
    let root = unseal.root_key()?;
    let store: Arc<dyn Store> = match &cfg.storage {
        StorageConfig::Standalone { path } => {
            Arc::new(DirStore::open(path).map_err(|e| e.to_string())?)
        }
        StorageConfig::Trove { socket, .. } => Arc::new(TroveStore::new(socket.clone())),
    };
    let fs_hint = match &cfg.storage {
        StorageConfig::Trove { fs_id, .. } => *fs_id,
        _ => 0,
    };
    let authz = Arc::new(GroupAuthorizer::load(&cfg.policy_file, &cfg.admin_ids)?);
    let ids = Arc::new(IdentityMap::load(&cfg.identity_map)?);
    let revocation = Arc::new(Revocation::new(
        cfg.revocation_file.clone(),
        cfg.revocation_poll_ms,
    ));
    let audit = audit::Audit::start(&cfg.audit_log, cfg.audit_queue)?;
    let replica_tls = if cfg.peers.is_empty() {
        None
    } else {
        Some(build_replica_tls(&cfg)?)
    };
    let nshards = 64;
    let mut rates = Vec::with_capacity(nshards);
    for _ in 0..nshards {
        rates.push(parking_lot::Mutex::new(std::collections::HashMap::new()));
    }
    let svc = Arc::new(Service {
        store,
        unseal: Arc::new(unseal),
        root,
        keys: arc_swap::ArcSwap::from_pointee(KeyTable::default()),
        authz,
        ids,
        revocation,
        audit,
        rate_per_sec: cfg.rate_per_sec as f64,
        rate_burst: cfg.rate_burst as f64,
        rates,
        admin_ids: cfg.admin_ids.clone(),
        replica_id: cfg.replica_id,
        quorum: cfg.quorum,
        peers: cfg.peers.clone(),
        replica_tls,
        fs_hint,
        inflight: std::sync::atomic::AtomicU64::new(0),
        unwraps: std::sync::atomic::AtomicU64::new(0),
    });
    svc.load_keys_from_store()?;

    let tls = build_server_tls(&cfg)?;
    let acceptor = TlsAcceptor::from(tls);
    let listener = TcpListener::bind(&cfg.listen)
        .await
        .map_err(|e| e.to_string())?;
    eprintln!("ofs-keyd: listening on {}", cfg.listen);

    // SIGHUP reloads identity map, policy is re-read only on restart in v1
    // except revocation which is polled.
    let svc_hup = svc.clone();
    tokio::spawn(async move {
        let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            .expect("sighup");
        loop {
            hup.recv().await;
            let _ = svc_hup.ids.reload();
            let _ = svc_hup.revocation.reload();
        }
    });

    loop {
        let (tcp, _) = listener.accept().await.map_err(|e| e.to_string())?;
        let _ = tcp.set_nodelay(true);
        let acceptor = acceptor.clone();
        let svc = svc.clone();
        tokio::spawn(async move {
            let tls = match acceptor.accept(tcp).await {
                Ok(t) => t,
                Err(_) => return,
            };
            if let Err(e) = serve_conn(svc, tls).await {
                tracing::debug!("conn end: {e}");
            }
        });
    }
}

async fn serve_conn(
    svc: Arc<Service>,
    tls: tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
) -> Result<(), String> {
    let certs = tls
        .get_ref()
        .1
        .peer_certificates()
        .ok_or_else(|| "no client cert".to_string())?;
    let der = certs
        .first()
        .ok_or_else(|| "empty cert chain".to_string())?;
    let cn = cn_from_cert(der.as_ref()).ok_or_else(|| "cert has no CN".to_string())?;
    let fp = fingerprint(der.as_ref());
    let identity = svc
        .identity_from_cn(&cn, fp)
        .ok_or_else(|| format!("unmapped identity {cn}"))?;

    let (mut rd, mut wr) = tokio::io::split(tls);
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 8192];
    loop {
        let n = rd.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        loop {
            match parse_frame(&buf) {
                Ok(None) => break,
                Ok(Some((frame, used))) => {
                    let op = Op::from_u8(frame.op_or_status).ok_or("bad op")?;
                    let req_id = frame.req_id;
                    let payload = frame.payload.to_vec();
                    buf.drain(..used);
                    let reply = handle(&svc, &identity, op, &payload);
                    let out = encode_response(req_id, reply.status, &reply.payload);
                    wr.write_all(&out).await.map_err(|e| e.to_string())?;
                }
                Err(_) => return Err("bad frame".into()),
            }
        }
    }
}
