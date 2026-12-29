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
use handler::{handle, ReqCtx, Reply};
use ofs_key_proto::*;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{RootCertStore, ServerConfig};
use state::{KeyTable, Service};
use std::collections::HashMap;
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
    /// One-time cluster bootstrap.  Refuses if the node is already initialized.
    #[arg(long)]
    bootstrap: bool,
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

fn build_server_tls(cfg: &Config, alpn: &[u8]) -> Result<Arc<ServerConfig>, String> {
    let roots = roots_from(&cfg.client_ca)?;
    let verifier = WebPkiClientVerifier::builder(Arc::new(roots))
        .build()
        .map_err(|e| e.to_string())?;
    let mut sc = ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(load_certs(&cfg.cert)?, load_key(&cfg.key)?)
        .map_err(|e| e.to_string())?;
    sc.alpn_protocols = vec![alpn.to_vec()];
    Ok(Arc::new(sc))
}

fn build_peer_tls(cfg: &Config, pin_hex: &str) -> Result<Arc<rustls::ClientConfig>, String> {
    let roots = roots_from(&cfg.client_ca)?;
    let cert = cfg.replica_cert.as_ref().ok_or("replica_cert is required")?;
    let key = cfg.replica_key.as_ref().ok_or("replica_key is required")?;
    let verifier = consensus::PinVerifier::new(pin_hex, roots)?;
    let mut cc = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_auth_cert(load_certs(cert)?, load_key(key)?)
        .map_err(|e| e.to_string())?;
    cc.alpn_protocols = vec![b"ofs-raft/1".to_vec()];
    Ok(Arc::new(cc))
}

fn default_raft_listen(listen: &str) -> String {
    if let Some((host, port)) = listen.rsplit_once(':') {
        if let Ok(p) = port.parse::<u16>() {
            return format!("{host}:{}", p.saturating_add(1000));
        }
    }
    format!("{listen}-raft")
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
    if cfg.bootstrap {
        eprintln!("ofs-keyd: config bootstrap=true is ignored; use --bootstrap once");
    }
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
    if let Ok(existing) = store.get(b"raft/cluster") {
        if existing != cfg.cluster_id.as_bytes() {
            return Err("cluster-id mismatch".into());
        }
    } else {
        store
            .put(b"raft/cluster", cfg.cluster_id.as_bytes())
            .map_err(|e| e.to_string())?;
    }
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
    let nshards = 64;
    let mut rates = Vec::with_capacity(nshards);
    for _ in 0..nshards {
        rates.push(parking_lot::Mutex::new(std::collections::HashMap::new()));
    }
    let policy_text = std::fs::read_to_string(&cfg.policy_file).unwrap_or_default();
    let policy_map = authz::parse_policy_text(&policy_text).unwrap_or_default();
    let mut cluster_peers = Vec::new();
    cluster_peers.push((cfg.replica_id as u64, cfg.raft_listen.clone().unwrap_or_else(|| default_raft_listen(&cfg.listen))));
    for p in &cfg.peers {
        cluster_peers.push((p.id as u64, p.addr.clone()));
    }
    let mut svc = Arc::new(Service {
        store: store.clone(),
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
        replica_tls: None,
        fs_hint: 0,
        inflight: std::sync::atomic::AtomicU64::new(0),
        unwraps: std::sync::atomic::AtomicU64::new(0),
        raft: tokio::sync::OnceCell::new(),
        replica_pins: cfg.replica_pins.clone(),
        admin_pins: cfg.admin_pins.clone(),
        cluster_id: cfg.cluster_id.clone(),
        root_fp: hex::encode(ofs_key_proto::fingerprint(&root)),
        policy_text: Arc::new(arc_swap::ArcSwap::from_pointee(policy_text)),
        policy_map: Arc::new(arc_swap::ArcSwap::from_pointee(HashMap::new())),
        revoked_set: Arc::new(arc_swap::ArcSwap::from_pointee(std::collections::BTreeSet::new())),
        ldap: cfg.ldap.clone().map(|c| {
            let cache = Arc::new(ldap::LdapCache::new(c));
            ldap::spawn_refresh(cache.clone());
            cache
        }),
        cluster_peers,
        raft_peers: HashMap::new(),
    });

    let mut peers = std::collections::BTreeMap::new();
    for p in &cfg.peer_pins {
        let tls = build_peer_tls(&cfg, &p.pin)?;
        let addr = cfg
            .peers
            .iter()
            .find(|x| x.id == p.id)
            .map(|x| x.addr.clone())
            .ok_or_else(|| format!("peer_pins id {} has no peer addr", p.id))?;
        peers.insert(
            p.id as u64,
            consensus::PeerTarget {
                addr,
                server_name: p.server_name.clone(),
                tls,
            },
        );
    }
    // Service is already built; stash peer targets for leader forwarding.
    // SAFETY of mutation: raft has not started serving yet and no other task holds svc.
    {
        let svc_mut = Arc::get_mut(&mut svc).expect("svc unique");
        svc_mut.raft_peers = peers.iter().map(|(k, v)| (*k, v.clone())).collect();
    }
    let net = consensus::Network {
        peers: peers.clone(),
        cluster_id: cfg.cluster_id.clone(),
        root_fp: hex::encode(ofs_key_proto::fingerprint(&svc.root)),
    };
    let log = consensus::StoreLog::new(
        svc.store.clone(),
        svc.root,
        svc.keys.clone(),
        svc.policy_text.clone(),
        svc.policy_map.clone(),
        svc.revoked_set.clone(),
    );
    log.verify_records()?;
    let raft = consensus::start_raft(
        cfg.replica_id as u64,
        log,
        net,
        cfg.snapshot_logs,
        &cfg.cluster_id,
    )
    .await?;
    if args.bootstrap {
        if store.get(b"raft/bootstrapped").is_ok() || raft.is_initialized().await.unwrap_or(false) {
            return Err("cluster already bootstrapped".into());
        }
        let mut members = std::collections::BTreeMap::new();
        let self_raft = cfg.raft_listen.clone().unwrap_or_else(|| default_raft_listen(&cfg.listen));
        members.insert(cfg.replica_id as u64, openraft::BasicNode { addr: self_raft });
        for p in &cfg.peers {
            members.insert(p.id as u64, openraft::BasicNode { addr: p.addr.clone() });
        }
        raft.initialize(members).await.map_err(|e| e.to_string())?;
        store.put(b"raft/bootstrapped", b"1").map_err(|e| e.to_string())?;
        store
            .put(b"raft/cluster", cfg.cluster_id.as_bytes())
            .map_err(|e| e.to_string())?;
        eprintln!("ofs-keyd: bootstrap complete");
    } else if store.get(b"raft/cluster").is_err() && !cfg.peers.is_empty() {
        eprintln!("ofs-keyd: cluster is not bootstrapped; waiting for --bootstrap on one node");
    } else if store.get(b"raft/cluster").is_err() {
        // Single-node convenience: record the cluster id so a later mismatch fails closed.
        store
            .put(b"raft/cluster", cfg.cluster_id.as_bytes())
            .map_err(|e| e.to_string())?;
    }
    svc.raft.set(raft).map_err(|_| "raft already set".to_string())?;
    // Seed the local policy file through Raft once this node can write.
    // Until that entry applies, the empty replicated map denies requests.
    {
        let svc_seed = svc.clone();
        let text = std::fs::read_to_string(&cfg.policy_file).unwrap_or_default();
        tokio::spawn(async move {
            for _ in 0..50 {
                if is_leader(&svc_seed) {
                    if let Some(raft) = svc_seed.raft.get() {
                        let _ = consensus::propose(raft, consensus::Request::Policy { text: text.clone() }).await;
                    }
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        });
    }

    let tls = build_server_tls(&cfg, b"ofs-key/1")?;
    let acceptor = TlsAcceptor::from(tls);
    let listener = TcpListener::bind(&cfg.listen)
        .await
        .map_err(|e| e.to_string())?;
    eprintln!("ofs-keyd: listening on {}", cfg.listen);

    let raft_listen = cfg.raft_listen.clone().unwrap_or_else(|| default_raft_listen(&cfg.listen));
    let raft_tls = build_server_tls(&cfg, b"ofs-raft/1")?;
    let raft_acceptor = TlsAcceptor::from(raft_tls);
    let raft_listener = TcpListener::bind(&raft_listen)
        .await
        .map_err(|e| e.to_string())?;
    eprintln!("ofs-keyd: raft listening on {raft_listen}");

    let rev = svc.revocation.clone();
    let poll = cfg.revocation_poll_ms;
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(poll.max(100))).await;
            let _ = rev.reload();
        }
    });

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

    let hs = std::time::Duration::from_millis(cfg.handshake_timeout_ms.max(500));
    let cap = Arc::new(tokio::sync::Semaphore::new(cfg.max_connections.max(16)));
    let raft_cap = Arc::new(tokio::sync::Semaphore::new(cfg.max_connections.max(16)));
    let svc_raft = svc.clone();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = match raft_listener.accept().await {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("ofs-keyd: raft accept: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    continue;
                }
            };
            let _ = tcp.set_nodelay(true);
            let acceptor = raft_acceptor.clone();
            let svc = svc_raft.clone();
            let permit = match raft_cap.clone().try_acquire_owned() {
                Ok(p) => p,
                Err(_) => continue,
            };
            tokio::spawn(async move {
                let _permit = permit;
                let tls = match tokio::time::timeout(hs, acceptor.accept(tcp)).await {
                    Ok(Ok(t)) => t,
                    _ => return,
                };
                if let Err(e) = serve_raft(svc, tls).await {
                    tracing::debug!("raft conn end: {e}");
                }
            });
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
        let permit = match cap.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => continue,
        };
        tokio::spawn(async move {
            let _permit = permit;
            let tls = match tokio::time::timeout(hs, acceptor.accept(tcp)).await {
                Ok(Ok(t)) => t,
                _ => return,
            };
            if let Err(e) = serve_conn(svc, tls).await {
                tracing::debug!("conn end: {e}");
            }
        });
    }
}

async fn identity_for(svc: &Service, cn: &str, fp: [u8; 32]) -> Result<authz::Identity, String> {
    if let Some(ldap) = &svc.ldap {
        if ldap.lookup(cn).is_none() && !ldap.is_fresh_negative(cn) {
            let ldap2 = ldap.clone();
            let cn2 = cn.to_string();
            let timeout = std::time::Duration::from_millis(2500);
            let _ = tokio::time::timeout(
                timeout,
                tokio::task::spawn_blocking(move || ldap2.refresh_cn(&cn2)),
            )
            .await;
        }
    }
    if let Some(id) = svc.identity_from_cn(cn, fp) {
        return Ok(id);
    }
    // Admin rights are pin-only.  An admin certificate does not need a
    // directory entry, and LDAP mode does not fall back to the static map.
    let fp_hex = hex::encode(fp);
    if svc.admin_pins.iter().any(|p| p == &fp_hex) {
        return Ok(authz::Identity {
            cn: cn.to_string(),
            uid: 0,
            groups: vec![],
            fingerprint: fp,
        });
    }
    Err(format!("unmapped identity {cn}"))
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
    let identity = identity_for(&svc, &cn, fp).await?;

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
        let wait = if buf.is_empty() {
            std::time::Duration::from_secs(30)
        } else {
            std::time::Duration::from_secs(5)
        };
        let n = match tokio::time::timeout(wait, rd.read(&mut tmp)).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e.to_string()),
            Err(_) => return Err("frame timeout".into()),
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
                    let fp_hex = fp_hex.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let ident = match identity_for(&svc, &identity.cn, identity.fingerprint).await { Ok(i) => i, Err(_) => {
                            let out = encode_response(req_id, Status::Denied, &[]);
                            let mut w = wr.lock().await;
                            let _ = w.write_all(&out).await;
                            return;
                        }};
                        let ctx = ReqCtx {
                            id: &ident,
                            req_id,
                            fp_hex: &fp_hex,
                        };
                        let reply = if op == Op::Rotate {
                            rotate_reply(&svc, &ctx, &payload).await
                        } else if op == Op::SetRevoked || op == Op::SetPolicy {
                            control_reply(&svc, &ctx, op, &payload).await
                        } else if op == Op::Restore {
                            restore_reply(&svc, &ctx, &payload).await
                        } else {
                            handle(&svc, &ctx, op, &payload).await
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

async fn serve_raft(
    svc: Arc<Service>,
    tls: tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
) -> Result<(), String> {
    let certs = tls
        .get_ref()
        .1
        .peer_certificates()
        .ok_or_else(|| "no client cert".to_string())?;
    let der = certs.first().ok_or_else(|| "empty cert chain".to_string())?;
    let fp_hex = hex::encode(fingerprint(der.as_ref()));
    if !svc.replica_pins.iter().any(|p| p == &fp_hex) {
        return Err("raft peer pin rejected".into());
    }
    let (mut rd, mut wr) = tokio::io::split(tls);
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 16384];
    loop {
        let n = match tokio::time::timeout(std::time::Duration::from_secs(30), rd.read(&mut tmp)).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e.to_string()),
            Err(_) => return Err("idle timeout".into()),
        };
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > consensus::RAFT_MAX_FRAME + 4 {
            return Err("frame too large".into());
        }
        loop {
            match parse_frame_limit(&buf, consensus::RAFT_MAX_FRAME) {
                Ok(None) => break,
                Ok(Some((frame, used))) => {
                    if frame.op_or_status != Op::RaftRpc as u8 {
                        return Err("raft listener accepts RaftRpc only".into());
                    }
                    let req_id = frame.req_id;
                    let payload = frame.payload.to_vec();
                    buf.drain(..used);
                    let reply = raft_reply(&svc, &payload).await;
                    let out = encode_response(req_id, reply.status, &reply.payload);
                    wr.write_all(&out).await.map_err(|e| e.to_string())?;
                }
                Err(_) => return Err("bad frame".into()),
            }
        }
    }
}

fn is_leader(svc: &Service) -> bool {
    let Some(raft) = svc.raft.get() else { return false };
    consensus::leader_id(raft) == Some(svc.replica_id as u64)
}

async fn forward_control(svc: &Service, op: Op, payload: &[u8], fp_hex: &str, cn: &str, req_id: u32) -> Reply {
    let Some(raft) = svc.raft.get() else {
        return Reply::err(Status::Unavailable);
    };
    let Some(leader) = consensus::leader_id(raft) else {
        return Reply::err(Status::Unavailable);
    };
    if leader == svc.replica_id as u64 {
        return Reply::err(Status::Unavailable);
    }
    let Some((_, addr)) = svc.cluster_peers.iter().find(|(id, _)| *id == leader) else {
        return Reply::err(Status::Unavailable);
    };
    // Forward over the leader's client port is not used: the follower already
    // authenticated the admin.  Send a raft-port forward that the leader
    // re-checks against admin_pins.
    let mut body = Vec::new();
    body.push(1); // hop limit: a forwarded request is not forwarded again
    body.push(op as u8);
    body.push(fp_hex.len() as u8);
    body.extend_from_slice(fp_hex.as_bytes());
    body.push(cn.len() as u8);
    body.extend_from_slice(cn.as_bytes());
    body.extend_from_slice(&req_id.to_le_bytes());
    body.extend_from_slice(payload);
    match forward_rpc(svc, addr, &body).await {
        Ok((st, pl)) => Reply { status: st, payload: pl },
        Err(_) => Reply::err(Status::Unavailable),
    }
}

async fn forward_rpc(svc: &Service, raft_addr: &str, body: &[u8]) -> Result<(Status, Vec<u8>), String> {
    consensus::forward_rpc(svc, raft_addr, body).await
}

async fn propose_with_retry(svc: &Service, mut make: impl FnMut() -> Result<consensus::Request, Status>) -> Reply {
    let Some(raft) = svc.raft.get() else {
        return Reply::err(Status::Unavailable);
    };
    for _ in 0..8 {
        let req = match make() {
            Ok(r) => r,
            Err(s) => return Reply::err(s),
        };
        match consensus::propose(raft, req).await {
            Ok(r) if r.ok => {
                return Reply::ok(r.version.to_le_bytes().to_vec());
            }
            Ok(r) if r.err == Status::Conflict as u8 => continue,
            Ok(r) => return Reply::err(Status::from_u8(r.err)),
            Err(_) => return Reply::err(Status::Unavailable),
        }
    }
    Reply::err(Status::Conflict)
}

async fn control_reply(svc: &Service, ctx: &ReqCtx<'_>, op: Op, payload: &[u8]) -> Reply {
    if !handler::is_admin(svc, ctx.id) {
        let _ = svc.audit.emit(audit::AuditRec {
            identity: &ctx.id.cn, op: "control", fs_id: 0, kek_id: "-", oid_hex: "-",
            result: "deny", req_id: ctx.req_id, fingerprint_hex: ctx.fp_hex,
        }).await;
        return Reply::err(Status::Denied);
    }
    if !is_leader(svc) {
        return forward_control(svc, op, payload, ctx.fp_hex, &ctx.id.cn, ctx.req_id).await;
    }
    let Some(raft) = svc.raft.get() else {
        return Reply::err(Status::Unavailable);
    };
    let text = String::from_utf8_lossy(payload).to_string();
    let req = if op == Op::SetPolicy {
        consensus::Request::Policy { text }
    } else {
        consensus::Request::Revoked {
            ids: text.lines().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        }
    };
    let opname = if op == Op::SetPolicy { "set-policy" } else { "set-revoked" };
    if !svc.audit.emit(audit::AuditRec {
        identity: &ctx.id.cn, op: opname, fs_id: 0, kek_id: "-", oid_hex: "-",
        result: "ok", req_id: ctx.req_id, fingerprint_hex: ctx.fp_hex,
    }).await {
        return Reply::err(Status::AuditBackpressure);
    }
    match consensus::propose(raft, req).await {
        Ok(r) if r.ok => Reply::ok(vec![]),
        _ => Reply::err(Status::Unavailable),
    }
}

async fn rotate_reply(svc: &Service, ctx: &ReqCtx<'_>, payload: &[u8]) -> Reply {
    if !is_leader(svc) {
        if !handler::is_admin(svc, ctx.id) {
            return Reply::err(Status::Denied);
        }
        if !svc.audit.emit(audit::AuditRec {
            identity: &ctx.id.cn, op: "rotate", fs_id: 0, kek_id: "-", oid_hex: "-",
            result: "forward", req_id: ctx.req_id, fingerprint_hex: ctx.fp_hex,
        }).await {
            return Reply::err(Status::AuditBackpressure);
        }
        return forward_control(svc, Op::Rotate, payload, ctx.fp_hex, &ctx.id.cn, ctx.req_id).await;
    }
    let reply = propose_with_retry(svc, || {
        let (fs, kek, current, next, sealed) = handler::rotate_prepare(svc, ctx.id, payload)?;
        Ok(consensus::Request::Rotate {
            fs,
            kek_id: kek,
            expected_current: current,
            version: next,
            sealed,
        })
    })
    .await;
    let result = if reply.status == Status::Ok { "ok" } else { "fail" };
    let mut c = Cursor::new(payload);
    let fs = c.u32().unwrap_or(0);
    let kek = c.kek_id().unwrap_or("-");
    let ver = if reply.payload.len() >= 4 {
        u32::from_le_bytes(reply.payload[0..4].try_into().unwrap()).to_string()
    } else {
        "-".into()
    };
    if !svc.audit.emit(audit::AuditRec {
        identity: &ctx.id.cn, op: "rotate", fs_id: fs, kek_id: kek, oid_hex: &ver,
        result, req_id: ctx.req_id, fingerprint_hex: ctx.fp_hex,
    }).await {
        return Reply::err(Status::AuditBackpressure);
    }
    reply
}

async fn restore_reply(svc: &Service, ctx: &ReqCtx<'_>, payload: &[u8]) -> Reply {
    if !handler::is_admin(svc, ctx.id) {
        return Reply::err(Status::Denied);
    }
    if !is_leader(svc) {
        return forward_control(svc, Op::Restore, payload, ctx.fp_hex, &ctx.id.cn, ctx.req_id).await;
    }
    let records = match replica::decode_restore(svc, payload) {
        Ok(r) => r,
        Err(_) => return Reply::err(Status::Crypto),
    };
    let req = consensus::Request::Restore {
        records: records
            .into_iter()
            .map(|(fs, kek_id, version, sealed)| consensus::RestoreRec { fs, kek_id, version, sealed })
            .collect(),
    };
    if !svc.audit.emit(audit::AuditRec {
        identity: &ctx.id.cn, op: "restore", fs_id: 0, kek_id: "-", oid_hex: "-",
        result: "ok", req_id: ctx.req_id, fingerprint_hex: ctx.fp_hex,
    }).await {
        return Reply::err(Status::AuditBackpressure);
    }
    let Some(raft) = svc.raft.get() else {
        return Reply::err(Status::Unavailable);
    };
    match consensus::propose(raft, req).await {
        Ok(r) if r.ok => Reply::ok(vec![]),
        Ok(_) => Reply::err(Status::Conflict),
        Err(_) => Reply::err(Status::Unavailable),
    }
}

async fn raft_reply(svc: &Service, payload: &[u8]) -> Reply {
    if payload.len() < 2 {
        return Reply::err(Status::BadRequest);
    }
    let cid_n = payload[0] as usize;
    if payload.len() < 1 + cid_n + 1 {
        return Reply::err(Status::BadRequest);
    }
    let cid = std::str::from_utf8(&payload[1..1 + cid_n]).unwrap_or("");
    if cid != svc.cluster_id {
        return Reply::err(Status::Denied);
    }
    let after_cid = &payload[1 + cid_n..];
    if after_cid.is_empty() {
        return Reply::err(Status::BadRequest);
    }
    let fp_n = after_cid[0] as usize;
    if after_cid.len() < 1 + fp_n + 1 {
        return Reply::err(Status::BadRequest);
    }
    let fp = std::str::from_utf8(&after_cid[1..1 + fp_n]).unwrap_or("");
    if fp != svc.root_fp {
        return Reply::err(Status::Denied);
    }
    let rest = &after_cid[1 + fp_n..];
    let n = rest[0] as usize;
    if rest.len() < 1 + n {
        return Reply::err(Status::BadRequest);
    }
    let kind = std::str::from_utf8(&rest[1..1 + n]).unwrap_or("");
    let body = &rest[1 + n..];
    if kind == "fwd" {
        return raft_forward(svc, body).await;
    }
    let Some(raft) = svc.raft.get() else {
        return Reply::err(Status::Unavailable);
    };
    let out = match kind {
        "append" => {
            let req = match postcard::from_bytes(body) {
                Ok(r) => r,
                Err(_) => return Reply::err(Status::BadRequest),
            };
            postcard::to_allocvec(&raft.append_entries(req).await.unwrap_or(
                openraft::raft::AppendEntriesResponse::Conflict,
            )).unwrap_or_default()
        }
        "vote" => {
            let req = match postcard::from_bytes(body) {
                Ok(r) => r,
                Err(_) => return Reply::err(Status::BadRequest),
            };
            match raft.vote(req).await {
                Ok(r) => postcard::to_allocvec(&r).unwrap_or_default(),
                Err(_) => return Reply::err(Status::Unavailable),
            }
        }
        "snap" => {
            let req = match postcard::from_bytes(body) {
                Ok(r) => r,
                Err(_) => return Reply::err(Status::BadRequest),
            };
            match raft.install_snapshot(req).await {
                Ok(r) => postcard::to_allocvec(&r).unwrap_or_default(),
                Err(_) => return Reply::err(Status::Unavailable),
            }
        }
        _ => return Reply::err(Status::BadRequest),
    };
    Reply::ok(out)
}

async fn raft_forward(svc: &Service, body: &[u8]) -> Reply {
    if body.len() < 4 || body[0] != 1 {
        return Reply::err(Status::BadRequest);
    }
    let op = match Op::from_u8(body[1]) {
        Some(o) => o,
        None => return Reply::err(Status::BadRequest),
    };
    let n = body[2] as usize;
    if body.len() < 3 + n + 1 {
        return Reply::err(Status::BadRequest);
    }
    let fp_hex = std::str::from_utf8(&body[3..3 + n]).unwrap_or("");
    if !svc.admin_pins.iter().any(|p| p == fp_hex) {
        return Reply::err(Status::Denied);
    }
    let cn_n = body[3 + n] as usize;
    let cn_at = 4 + n;
    if body.len() < cn_at + cn_n + 4 {
        return Reply::err(Status::BadRequest);
    }
    let cn = std::str::from_utf8(&body[cn_at..cn_at + cn_n]).unwrap_or("");
    let req_id = u32::from_le_bytes(body[cn_at + cn_n..cn_at + cn_n + 4].try_into().unwrap());
    let payload = &body[cn_at + cn_n + 4..];
    let fp = hex::decode(fp_hex).ok().and_then(|v| v.try_into().ok()).unwrap_or([0u8; 32]);
    let ident = authz::Identity {
        cn: cn.to_string(),
        uid: 0,
        groups: vec![],
        fingerprint: fp,
    };
    let ctx = ReqCtx { id: &ident, req_id, fp_hex };
    match op {
        Op::Rotate => rotate_reply(svc, &ctx, payload).await,
        Op::SetPolicy | Op::SetRevoked => control_reply(svc, &ctx, op, payload).await,
        Op::Restore => restore_reply(svc, &ctx, payload).await,
        _ => Reply::err(Status::BadRequest),
    }
}

// silence unused import if HashMap is only used through Service
#[allow(dead_code)]
fn _hm(_: &HashMap<u8, u8>) {}
