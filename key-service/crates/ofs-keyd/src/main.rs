mod consensus;
mod ldap;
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
use handler::{handle, Reply};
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
    let cert = cfg.replica_cert.as_ref().ok_or("replica_cert is required")?;
    let key = cfg.replica_key.as_ref().ok_or("replica_key is required")?;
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
    if cfg.revocation_file.is_some() {
        revocation.reload().map_err(|e| format!("revocation: {e}"))?;
    }
    let mode = if cfg.audit_strict {
        audit::AuditMode::Strict
    } else {
        audit::AuditMode::Default
    };
    let audit = audit::Audit::start(&cfg.audit_log, cfg.audit_queue, mode)?;
    let replica_tls = if cfg.replica_cert.is_some() {
        Some(build_replica_tls(&cfg)?)
    } else {
        None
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
        keys: Arc::new(arc_swap::ArcSwap::from_pointee(KeyTable::default())),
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
        raft: tokio::sync::OnceCell::new(),
        replica_pins: cfg.replica_pins.clone(),
        admin_pins: cfg.admin_pins.clone(),
        cluster_id: cfg.cluster_id.clone(),
        policy_text: Arc::new(arc_swap::ArcSwap::from_pointee(
            std::fs::read_to_string(&cfg.policy_file).unwrap_or_default(),
        )),
        revoked_set: Arc::new(arc_swap::ArcSwap::from_pointee(std::collections::BTreeSet::new())),
        ldap: cfg.ldap.clone().map(|c| {
            let cache = Arc::new(ldap::LdapCache::new(c));
            ldap::spawn_refresh(cache.clone());
            cache
        }),
    });

    let mut peers = std::collections::BTreeMap::new();
    peers.insert(cfg.replica_id as u64, cfg.listen.clone());
    for p in &cfg.peers {
        peers.insert(p.id as u64, p.addr.clone());
    }
    let net = consensus::Network {
        peers: peers.clone(),
        tls: build_replica_tls(&cfg)?,
        server_name: "localhost".into(),
    };
    let log = consensus::StoreLog::new(
        svc.store.clone(),
        svc.root,
        // keys ArcSwap is inside Service; StoreLog needs its own handle.
        // publish() writes through the ArcSwap we pass here, so share it.
        svc.keys.clone(),
        svc.policy_text.clone(),
        svc.revoked_set.clone(),
    );
    log.verify_records()?;
    if let Ok(rows) = svc.store.list_prefix(&[ofs_key_proto::KIND_KEK]) {
        for (k, sealed) in rows {
            if let Ok((fs, kek, ver)) = state::parse_record_key(&k) {
                ofs_key_proto::unseal_record(&svc.root, ofs_key_proto::KIND_KEK, fs, &kek, ver, &sealed)
                    .map_err(|_| format!("tampered record {kek} v{ver}"))?;
            }
        }
    }
    let raft = consensus::start_raft(cfg.replica_id as u64, log, net).await?;
    if cfg.bootstrap {
        let mut members = std::collections::BTreeMap::new();
        for (id, addr) in &peers {
            members.insert(*id, openraft::BasicNode { addr: addr.clone() });
        }
        if !raft.is_initialized().await.unwrap_or(false) {
            let _ = raft.initialize(members).await;
        }
    }
    svc.raft.set(raft).map_err(|_| "raft already set".to_string())?;

    let tls = build_server_tls(&cfg)?;
    let acceptor = TlsAcceptor::from(tls);
    let listener = TcpListener::bind(&cfg.listen)
        .await
        .map_err(|e| e.to_string())?;
    eprintln!("ofs-keyd: listening on {}", cfg.listen);
    let rev = svc.revocation.clone();
    let poll = cfg.revocation_poll_ms;
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(poll.max(100))).await;
            let _ = rev.reload();
        }
    });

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
            let _ = svc_hup.authz;
        }
    });

    loop {
        let (tcp, _) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                eprintln!("ofs-keyd: accept: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                continue;
            }
        };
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
    let cn = cn_from_cert(der.as_ref()).unwrap_or_default();
    let fp = fingerprint(der.as_ref());
    let fp_hex = hex::encode(fp);
    let is_replica = svc.replica_pins.iter().any(|p| p == &fp_hex);
    let identity = if is_replica {
        authz::Identity {
            cn: cn.clone(),
            uid: 0,
            groups: vec![],
            fingerprint: fp,
        }
    } else {
        {
            if let Some(ldap) = &svc.ldap {
                if ldap.lookup(&cn).is_none() {
                    let ldap = ldap.clone();
                    let cn2 = cn.clone();
                    let _ = std::thread::spawn(move || ldap.refresh_cn(&cn2)).join();
                }
            }
            svc.identity_from_cn(&cn, fp)
                .ok_or_else(|| format!("unmapped identity {cn}"))?
        }
    };

    let (mut rd, wr) = tokio::io::split(tls);
    let wr = std::sync::Arc::new(tokio::sync::Mutex::new(wr));
    let inflight = std::sync::Arc::new(tokio::sync::Semaphore::new(32));
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 8192];
    let started = std::time::Instant::now();
    let identity = std::sync::Arc::new(identity);
    loop {
        if started.elapsed() > std::time::Duration::from_secs(3600) {
            return Err("connection lifetime exceeded".into());
        }
        let n = match tokio::time::timeout(std::time::Duration::from_secs(30), rd.read(&mut tmp)).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e.to_string()),
            Err(_) => return Err("idle timeout".into()),
        };
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > MAX_FRAME + 4 {
            return Err("frame too large".into());
        }
        loop {
            match parse_frame(&buf) {
                Ok(None) => break,
                Ok(Some((frame, used))) => {
                    let op = Op::from_u8(frame.op_or_status).ok_or("bad op")?;
                    let req_id = frame.req_id;
                    let payload = frame.payload.to_vec();
                    buf.drain(..used);
                    let permit = inflight.clone().acquire_owned().await.map_err(|e| e.to_string())?;
                    let svc = svc.clone();
                    let identity = identity.clone();
                    let wr = wr.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let reply = if is_replica && op == Op::RaftRpc {
                            raft_reply(&svc, &payload).await
                        } else if is_replica {
                            handler::Reply { status: Status::Denied, payload: vec![] }
                        } else if op == Op::Rotate {
                            rotate_reply(&svc, &identity, &payload).await
                        } else if op == Op::SetRevoked || op == Op::SetPolicy {
                            control_reply(&svc, &identity, op, &payload).await
                        } else {
                            // Re-read groups and revocation on every request so a
                            // change reaches an already open connection.
                            let mut ident = (*identity).clone();
                            if let Some((uid, groups)) = svc.identity_from_cn(&ident.cn, ident.fingerprint).map(|i| (i.uid, i.groups)) {
                                ident.uid = uid;
                                ident.groups = groups;
                            }
                            tokio::task::spawn_blocking({
                                let svc = svc.clone();
                                move || handle(&svc, &ident, op, &payload)
                            })
                            .await
                            .unwrap_or(handler::Reply { status: Status::Unavailable, payload: vec![] })
                        };
                        let out = encode_response(req_id, reply.status, &reply.payload);
                        let mut w = wr.lock().await;
                        let _ = w.write_all(&out).await;
                    });
                }
                Err(_) => return Err("bad frame".into()),
            }
        }
    }
}

async fn control_reply(svc: &Service, id: &authz::Identity, op: Op, payload: &[u8]) -> handler::Reply {
    if !svc.admin_ids.iter().any(|a| a == &id.cn) {
        return handler::Reply { status: Status::Denied, payload: vec![] };
    }
    let Some(raft) = svc.raft.get() else {
        return handler::Reply { status: Status::Unavailable, payload: vec![] };
    };
    let text = String::from_utf8_lossy(payload).to_string();
    let req = if op == Op::SetPolicy {
        consensus::Request::Policy { text }
    } else {
        consensus::Request::Revoked {
            ids: text.lines().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        }
    };
    match consensus::propose(raft, req).await {
        Ok(()) => handler::Reply { status: Status::Ok, payload: vec![] },
        Err(_) => handler::Reply { status: Status::Unavailable, payload: vec![] },
    }
}

async fn rotate_reply(svc: &Service, id: &authz::Identity, payload: &[u8]) -> handler::Reply {
    let (fs, kek, ver, sealed) = match handler::rotate_prepare(svc, id, payload) {
        Ok(v) => v,
        Err(s) => return handler::Reply { status: s, payload: vec![] },
    };
    let Some(raft) = svc.raft.get() else {
        return handler::Reply { status: Status::Unavailable, payload: vec![] };
    };
    let req = consensus::Request::Rotate { fs, kek_id: kek, version: ver, sealed };
    match consensus::propose(raft, req).await {
        Ok(()) => handler::Reply { status: Status::Ok, payload: ver.to_le_bytes().to_vec() },
        Err(_) => handler::Reply { status: Status::Unavailable, payload: vec![] },
    }
}

async fn raft_reply(svc: &Service, payload: &[u8]) -> handler::Reply {
    if payload.is_empty() {
        return handler::Reply { status: Status::BadRequest, payload: vec![] };
    }
    let n = payload[0] as usize;
    if payload.len() < 1 + n {
        return handler::Reply { status: Status::BadRequest, payload: vec![] };
    }
    let kind = std::str::from_utf8(&payload[1..1 + n]).unwrap_or("");
    let body = &payload[1 + n..];
    let Some(raft) = svc.raft.get() else {
        return handler::Reply { status: Status::Unavailable, payload: vec![] };
    };
    let out = match kind {
        "append" => {
            let req = match serde_json::from_slice(body) {
                Ok(r) => r,
                Err(_) => return handler::Reply { status: Status::BadRequest, payload: vec![] },
            };
            serde_json::to_vec(&raft.append_entries(req).await.unwrap_or_else(|_| {
                openraft::raft::AppendEntriesResponse::Conflict
            })).unwrap_or_default()
        }
        "vote" => {
            let req = match serde_json::from_slice(body) {
                Ok(r) => r,
                Err(_) => return handler::Reply { status: Status::BadRequest, payload: vec![] },
            };
            match raft.vote(req).await {
                Ok(r) => serde_json::to_vec(&r).unwrap_or_default(),
                Err(_) => return handler::Reply { status: Status::Unavailable, payload: vec![] },
            }
        }
        "snap" => {
            let req = match serde_json::from_slice(body) {
                Ok(r) => r,
                Err(_) => return handler::Reply { status: Status::BadRequest, payload: vec![] },
            };
            match raft.install_snapshot(req).await {
                Ok(r) => serde_json::to_vec(&r).unwrap_or_default(),
                Err(_) => return handler::Reply { status: Status::Unavailable, payload: vec![] },
            }
        }
        _ => return handler::Reply { status: Status::BadRequest, payload: vec![] },
    };
    handler::Reply { status: Status::Ok, payload: out }
}
