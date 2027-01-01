mod consensus;
mod ldap;
mod audit;
mod authz;
mod config;
mod handler;
mod replica;
mod state;
mod store;
mod anchor;
mod unseal;
mod wrap_keys;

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
use anchor::{FileAnchor, NoopAnchor, RollbackAnchor, Tpm2Anchor};
use unseal::{FileUnseal, Tpm2Unseal, Unseal};
use x509_parser::prelude::*;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    config: std::path::PathBuf,
    /// One-time cluster bootstrap.  Refuses if the node is already initialized.
    #[arg(long)]
    bootstrap: bool,
    /// Seal `root_key_file` into the configured TPM 2.0 (`tpm_seal_pub` / `tpm_seal_priv`) and exit.
    #[arg(long)]
    seal_root_tpm: bool,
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
    if args.seal_root_tpm {
        let mut raw_root = unseal::load_key_file(&cfg.root_key_file)?;
        let pub_p = cfg.tpm_seal_pub.as_ref().ok_or("tpm_seal_pub is required for --seal-root-tpm")?;
        let priv_p = cfg.tpm_seal_priv.as_ref().ok_or("tpm_seal_priv is required for --seal-root-tpm")?;
        let res = unseal::seal_root_key_to_tpm(
            &raw_root,
            pub_p,
            priv_p,
            cfg.tpm_tcti.as_deref(),
            cfg.tpm_pcr_list.as_deref(),
        );
        zeroize::Zeroize::zeroize(&mut raw_root);
        res?;
        eprintln!(
            "ofs-keyd: sealed root key to TPM 2.0 ({} / {}); you may now remove the plaintext root_key_file and set unseal_backend = 'tpm2'",
            pub_p.display(),
            priv_p.display()
        );
        return Ok(());
    }
    let store_ref_path = match &cfg.storage {
        StorageConfig::Standalone { path } => path.clone(),
        StorageConfig::Trove { socket, .. } => socket.clone(),
    };
    let unseal: Arc<dyn Unseal> = build_unseal(&cfg, &store_ref_path)?;
    if unseal.is_software_fallback() {
        eprintln!(
            "ofs-keyd: WARNING: unseal backend {} is a DEV-ONLY software fallback; configure unseal_backend = 'tpm2' or 'separate_media' in production",
            unseal.label()
        );
    } else {
        eprintln!("ofs-keyd: unseal backend {}", unseal.label());
    }
    let root = unseal.root_key()?;
    let wrap_path = wrap_keys_path(&cfg);
    if cfg.anchor_backend.as_deref() == Some("separate_media") {
        anchor::check_separate_media(&wrap_path, &store_ref_path)?;
    }
    let wrap_keys = Arc::new(wrap_keys::WrapKeyStore::open(wrap_path, root)?);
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
        unseal,
        root,
        wrap_keys: wrap_keys.clone(),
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
    let anchor_backend = build_anchor(&cfg, &store_ref_path, svc.root)?;
    if !anchor_backend.is_hardware_or_separate() {
        eprintln!(
            "ofs-keyd: WARNING: rollback anchor backend {} is a software fallback (not hardware or verified separate media); configure anchor_backend = 'tpm2' or 'separate_media' in production",
            anchor_backend.label()
        );
    } else {
        eprintln!("ofs-keyd: rollback anchor backend {}", anchor_backend.label());
    }
    let log = consensus::StoreLog::new(
        svc.store.clone(),
        svc.root,
        svc.wrap_keys.clone(),
        svc.keys.clone(),
        svc.policy_text.clone(),
        svc.policy_map.clone(),
        svc.revoked_set.clone(),
        anchor_backend,
    );
    let t0 = std::time::Instant::now();
    let loaded = log.verify_records()?;
    eprintln!(
        "ofs-keyd: loaded {loaded} KEK versions in {} ms",
        t0.elapsed().as_millis()
    );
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
    // Seed the local policy file through Raft, once, when the replicated
    // policy is empty.  Whichever node is leader proposes it after a
    // linearizable read shows the policy is still empty; later restarts do
    // not overwrite a policy set through SetPolicy.  Until the entry
    // applies, the empty replicated map denies requests.
    let seed_task = {
        let svc_seed = svc.clone();
        let text = std::fs::read_to_string(&cfg.policy_file).unwrap_or_default();
        tokio::spawn(async move {
            if text.trim().is_empty() {
                return;
            }
            let mut delay = std::time::Duration::from_millis(50);
            loop {
                if !svc_seed.policy_text.load().trim().is_empty() {
                    break;
                }
                if is_leader(&svc_seed) {
                    if let Some(raft) = svc_seed.raft.get() {
                        if raft.ensure_linearizable().await.is_ok() && svc_seed.policy_text.load().trim().is_empty() {
                            match consensus::propose(raft, consensus::Request::Policy { text: text.clone() }).await {
                                Ok(r) if r.ok => {
                                    eprintln!("ofs-keyd: seeded policy through raft");
                                    break;
                                }
                                Ok(_) => {
                                    eprintln!("ofs-keyd: local policy file rejected; not seeded");
                                    break;
                                }
                                Err(_) => {
                                    // Back off only after a failed proposal.
                                    delay = (delay * 2).min(std::time::Duration::from_secs(2));
                                }
                            }
                        }
                    }
                    tokio::time::sleep(delay).await;
                } else {
                    // Not leader (yet): check again soon so a fresh node
                    // seeds its policy right after it wins the election.
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            }
        })
    };
    // A single node can elect itself and seed its policy without any peer.
    // Don't accept clients (or answer health checks) until that is done:
    // otherwise rotate can fail with no leader yet, and create/unwrap are
    // denied because the replicated policy is still empty.  Multi-node
    // clusters need the Raft listener below to elect a leader, so they keep
    // starting asynchronously.
    if cfg.peers.is_empty() {
        let ready = async {
            if let Err(e) = seed_task.await {
                return Err(format!("policy seeding task failed: {e}"));
            }
            loop {
                if is_leader(&svc) {
                    if let Some(raft) = svc.raft.get() {
                        if raft.ensure_linearizable().await.is_ok() && is_leader(&svc) {
                            return Ok::<(), String>(());
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        match tokio::time::timeout(std::time::Duration::from_secs(30), ready).await {
            Ok(r) => r?,
            Err(_) => return Err("timed out waiting for Raft leadership and initial policy".into()),
        }
    }

    // Stop the process if Raft stops (for example, a committed entry that
    // this node cannot unseal because its root key differs).  Serving
    // unwraps from a state machine that no longer applies would diverge.
    if let Some(raft) = svc.raft.get() {
        let mut m = raft.metrics();
        tokio::spawn(async move {
            loop {
                if let Err(e) = m.borrow().running_state.clone() {
                    eprintln!("ofs-keyd: raft stopped: {e}; exiting");
                    std::process::exit(70);
                }
                if m.changed().await.is_err() {
                    eprintln!("ofs-keyd: raft stopped; exiting");
                    std::process::exit(70);
                }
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
    let fp_hex: Arc<str> = Arc::from(hex::encode(fp));
    let mut gen = svc.identity_gen();
    let mut identity = Arc::new(identity_for(&svc, &cn, fp).await?);
    let mut resolved_at = std::time::Instant::now();

    // One writer task per connection.  Replies queue on a channel and the
    // writer drains everything ready before one write, so a burst of
    // pipelined replies becomes one TLS write instead of one per frame.
    let (mut rd, mut wr) = tokio::io::split(tls);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let writer = tokio::spawn(async move {
        let mut out = Vec::with_capacity(16 * 1024);
        while let Some(first) = rx.recv().await {
            out.clear();
            out.extend_from_slice(&first);
            while out.len() < 256 * 1024 {
                match rx.try_recv() {
                    Ok(more) => out.extend_from_slice(&more),
                    Err(_) => break,
                }
            }
            if wr.write_all(&out).await.is_err() || wr.flush().await.is_err() {
                break;
            }
        }
        let _ = wr.shutdown().await;
    });
    let inflight = Arc::new(tokio::sync::Semaphore::new(32));
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 8192];
    let started = std::time::Instant::now();
    let frame_deadline = std::time::Duration::from_secs(5);
    let mut frame_started: Option<std::time::Instant> = None;
    let result: Result<(), String> = 'conn: loop {
        if started.elapsed() > std::time::Duration::from_secs(3600) {
            break 'conn Err("connection lifetime exceeded".into());
        }
        // Idle between frames: 30 s.  Once a frame has started, the whole
        // frame must arrive within the frame deadline; a slow sender cannot
        // extend it by trickling bytes.
        let wait = match frame_started {
            None => std::time::Duration::from_secs(30),
            Some(t) => match frame_deadline.checked_sub(t.elapsed()) {
                Some(left) => left,
                None => break 'conn Err("frame deadline".into()),
            },
        };
        let n = match tokio::time::timeout(wait, rd.read(&mut tmp)).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => break 'conn Err(e.to_string()),
            Err(_) => break 'conn Err("frame timeout".into()),
        };
        if n == 0 {
            break 'conn Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > MAX_FRAME + 4 {
            break 'conn Err("frame too large".into());
        }
        loop {
            match parse_frame(&buf) {
                Ok(None) => break,
                Ok(Some((frame, used))) => {
                    let Some(op) = Op::from_u8(frame.op_or_status) else {
                        break 'conn Err("bad op".into());
                    };
                    let req_id = frame.req_id;
                    let payload = frame.payload.to_vec();
                    buf.drain(..used);
                    // Re-resolve the identity when an identity source changed
                    // or at least once a second.  A caller that no longer
                    // resolves gets Denied and the connection is closed.
                    let now_gen = svc.identity_gen();
                    if now_gen != gen || resolved_at.elapsed() > std::time::Duration::from_secs(1) {
                        match identity_for(&svc, &cn, fp).await {
                            Ok(i) => {
                                identity = Arc::new(i);
                                gen = now_gen;
                                resolved_at = std::time::Instant::now();
                            }
                            Err(_) => {
                                let _ = tx.send(encode_response(req_id, Status::Denied, &[]));
                                break 'conn Err("identity no longer resolves".into());
                            }
                        }
                    }
                    let permit = match inflight.clone().acquire_owned().await {
                        Ok(p) => p,
                        Err(e) => break 'conn Err(e.to_string()),
                    };
                    let svc = svc.clone();
                    let ident = identity.clone();
                    let tx = tx.clone();
                    let fp_hex = fp_hex.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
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
                        } else if op == Op::Retire {
                            retire_reply(&svc, &ctx, &payload).await
                        } else {
                            handle(&svc, &ctx, op, &payload).await
                        };
                        let _ = tx.send(encode_response(req_id, reply.status, &reply.payload));
                    });
                }
                Err(_) => break 'conn Err("bad frame".into()),
            }
        }
        frame_started = if buf.is_empty() {
            None
        } else {
            Some(frame_started.unwrap_or_else(std::time::Instant::now))
        };
    };
    // Let in-flight replies (including a final Denied) drain, then close.
    drop(tx);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), writer).await;
    result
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
        let rotate_version = match &req {
            consensus::Request::Rotate { fs, kek_id, version, .. }
            | consensus::Request::RotateWithId { fs, kek_id, version, .. } => Some((*fs, kek_id.clone(), *version)),
            _ => None,
        };
        if let Some((_, _, v)) = &rotate_version {
            note_rotate_proposed(*v);
        }
        match consensus::propose(raft, req).await {
            Ok(r) if r.ok => {
                return Reply::ok(r.version.to_le_bytes().to_vec());
            }
            Ok(r) if r.err == Status::Conflict as u8 => continue,
            Ok(r) => return Reply::err(Status::from_u8(r.err)),
            Err(e) => {
                // A timed-out proposal is not cancelled: Raft still commits it
                // afterwards.  For rotate, wait for that version to appear and
                // report it, so the caller is not told the rotation failed
                // when it actually happened (a retry would then rotate again
                // and create an extra version).
                if e == "raft write timeout" {
                    if let Some((fs, kek_id, version)) = rotate_version {
                        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                        while std::time::Instant::now() < deadline {
                            if svc.kek_at(fs, &kek_id, version).is_some() {
                                eprintln!("ofs-keyd: rotate of {kek_id} committed after the proposal timeout; reporting version {version}");
                                return Reply::ok(version.to_le_bytes().to_vec());
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                    }
                }
                return Reply::err(Status::Unavailable);
            }
        }
    }
    Reply::err(Status::Conflict)
}

fn rotate_target(payload: &[u8]) -> (u32, String) {
    let mut c = Cursor::new(payload);
    let fs = c.u32().unwrap_or(0);
    let kek = c.kek_id().unwrap_or("-").to_string();
    (fs, kek)
}

fn outcome(st: Status) -> &'static str {
    match st {
        Status::Ok => "ok",
        Status::Denied | Status::Revoked => "deny",
        Status::Conflict => "conflict",
        Status::Unavailable => "unavailable",
        Status::AuditBackpressure => "audit-fail",
        Status::BadRequest => "bad-request",
        Status::Crypto => "crypto",
        _ => "fail",
    }
}

/// One control-plane audit record: caller CN and fingerprint, request id,
/// fs, KEK, committed version (0 prints as '-') and outcome.
async fn audit_ctl(svc: &Service, ctx: &ReqCtx<'_>, op: &str, fs: u32, kek: &str, ver: u32, detail: &str, result: &str) -> bool {
    svc.audit
        .emit(audit::AuditRec {
            identity: &ctx.id.cn,
            op,
            fs_id: fs,
            kek_id: kek,
            oid_hex: detail,
            result,
            req_id: ctx.req_id,
            fingerprint_hex: ctx.fp_hex,
            ver,
        })
        .await
}

/// Shared control-plane path.  Every request writes an intent record before
/// any change and an outcome record after it, on the node that received it
/// and on the leader when forwarded.  A failed audit write fails the reply.
async fn control_path<F, Fut>(
    svc: &Service,
    ctx: &ReqCtx<'_>,
    op: Op,
    opname: &str,
    fs: u32,
    kek: &str,
    detail: &str,
    payload: &[u8],
    on_leader: F,
) -> Reply
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Reply>,
{
    if !handler::is_admin(svc, ctx.id) {
        let _ = audit_ctl(svc, ctx, opname, fs, kek, 0, detail, "deny").await;
        return Reply::err(Status::Denied);
    }
    let leader = is_leader(svc);
    let phase = if leader { "intent" } else { "forward" };
    if !audit_ctl(svc, ctx, opname, fs, kek, 0, detail, phase).await {
        return Reply::err(Status::AuditBackpressure);
    }
    let reply = if leader {
        on_leader().await
    } else {
        forward_control(svc, op, payload, ctx.fp_hex, &ctx.id.cn, ctx.req_id).await
    };
    let ver = if (op == Op::Rotate || op == Op::Retire) && reply.status == Status::Ok && reply.payload.len() >= 4 {
        u32::from_le_bytes(reply.payload[0..4].try_into().unwrap())
    } else {
        0
    };
    if !audit_ctl(svc, ctx, opname, fs, kek, ver, detail, outcome(reply.status)).await {
        return Reply::err(Status::AuditBackpressure);
    }
    reply
}

async fn control_reply(svc: &Service, ctx: &ReqCtx<'_>, op: Op, payload: &[u8]) -> Reply {
    let opname = if op == Op::SetPolicy { "set-policy" } else { "set-revoked" };
    control_path(svc, ctx, op, opname, 0, "-", "-", payload, || async move {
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
        match consensus::propose(raft, req).await {
            Ok(r) if r.ok => Reply::ok(vec![]),
            Ok(r) => Reply::err(Status::from_u8(r.err)),
            Err(_) => Reply::err(Status::Unavailable),
        }
    })
    .await
}

/// Optional trailing request id on a rotate payload (16 bytes after the
/// fs and KEK id).  ofs-key-client adds one per rotate call and reuses it
/// when it retries that call, so a retry after a timeout is recognised.
fn rotate_request_id(payload: &[u8]) -> Option<[u8; 16]> {
    let mut c = Cursor::new(payload);
    c.u32().ok()?;
    c.kek_id().ok()?;
    if c.rest() < 16 {
        return None;
    }
    let mut id = [0u8; 16];
    id.copy_from_slice(c.take(16).ok()?);
    Some(id)
}

struct RotateIdRec {
    fs: u32,
    kek: String,
    /// Version this request proposed, once known.
    proposed: Option<u32>,
    /// Version reported to the caller, once the rotation is known committed.
    done: Option<u32>,
    at: std::time::Instant,
}

fn rotate_ids() -> &'static std::sync::Mutex<HashMap<[u8; 16], RotateIdRec>> {
    static IDS: std::sync::OnceLock<std::sync::Mutex<HashMap<[u8; 16], RotateIdRec>>> = std::sync::OnceLock::new();
    IDS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Rotate, de-duplicated by the client's request id when one is present.
///
/// A proposal that times out is still committed later, so a client that
/// gives up and retries used to rotate a second time and create an extra
/// version.  With a request id, the retry waits for the first attempt and
/// gets the version that attempt produced instead of rotating again.
/// The in-memory table covers retries while the first attempt is still in
/// flight on this leader.  Once the rotation commits, its request id is
/// stored with the replicated state (Raft log, state machine records and
/// snapshots), so a retry after a restart or a leader change is answered
/// from there.  Rotates from clients that send no id are not de-duplicated.
async fn rotate_reply(svc: &Service, ctx: &ReqCtx<'_>, payload: &[u8]) -> Reply {
    let Some(rid) = rotate_request_id(payload) else {
        return rotate_reply_once(svc, ctx, payload).await;
    };
    // Only the leader proposes, so only the leader keeps the request-id table.
    // A follower forwards the payload, request id included, to the leader.
    if !is_leader(svc) {
        return rotate_reply_once(svc, ctx, payload).await;
    }
    let (fs, kek) = rotate_target(payload);
    // A committed rotation with this id is recorded in the replicated state,
    // so a retry after a restart or a leader change gets the original version.
    if let Some((rfs, rkek, v)) = consensus::rotate_id_lookup(svc, &rid) {
        if rfs == fs && rkek == kek {
            return Reply::ok(v.to_le_bytes().to_vec());
        }
    }
    let owner = loop {
        enum Act {
            Own,
            Wait,
            Done(u32),
        }
        let act = {
            let mut m = rotate_ids().lock().unwrap();
            m.retain(|_, r| r.at.elapsed() < std::time::Duration::from_secs(3600));
            match m.get(&rid) {
                Some(r) if r.fs == fs && r.kek == kek => match r.done {
                    Some(v) => Act::Done(v),
                    None => Act::Wait,
                },
                Some(_) => Act::Own, // same id reused for another KEK: treat as new
                None => {
                    m.insert(
                        rid,
                        RotateIdRec { fs, kek: kek.clone(), proposed: None, done: None, at: std::time::Instant::now() },
                    );
                    Act::Own
                }
            }
        };
        match act {
            Act::Done(v) => return Reply::ok(v.to_le_bytes().to_vec()),
            Act::Own => break true,
            Act::Wait => {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
                let mut finished = false;
                while std::time::Instant::now() < deadline {
                    let state = {
                        let m = rotate_ids().lock().unwrap();
                        m.get(&rid).map(|r| (r.done, r.proposed))
                    };
                    match state {
                        None => {
                            finished = true; // first attempt failed without committing; run it again
                            break;
                        }
                        Some((Some(v), _)) => return Reply::ok(v.to_le_bytes().to_vec()),
                        Some((None, Some(v))) if svc.kek_at(fs, &kek, v).is_some() => {
                            let mut m = rotate_ids().lock().unwrap();
                            if let Some(r) = m.get_mut(&rid) {
                                r.done = Some(v);
                            }
                            return Reply::ok(v.to_le_bytes().to_vec());
                        }
                        Some((None, _)) => {}
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                if !finished {
                    // Outcome still unknown: say unavailable, but keep the
                    // record so a later retry still does not rotate again.
                    return Reply::err(Status::Unavailable);
                }
            }
        }
    };
    let _ = owner;
    ROTATE_RID.scope(rid, rotate_reply_once(svc, ctx, payload)).await
}

tokio::task_local! {
    static ROTATE_RID: [u8; 16];
}

fn note_rotate_proposed(version: u32) {
    if let Ok(rid) = ROTATE_RID.try_with(|r| *r) {
        let mut m = rotate_ids().lock().unwrap();
        if let Some(r) = m.get_mut(&rid) {
            r.proposed = Some(version);
        }
    }
}

async fn rotate_reply_once(svc: &Service, ctx: &ReqCtx<'_>, payload: &[u8]) -> Reply {
    let (fs, kek) = rotate_target(payload);
    let reply = control_path(svc, ctx, Op::Rotate, "rotate", fs, &kek, "-", payload, || async move {
        propose_with_retry(svc, || {
            let (fs, kek, current, next, sealed, sealed_vwk) = handler::rotate_prepare(svc, ctx.id, payload)?;
            match rotate_request_id(payload) {
                Some(request_id) => Ok(consensus::Request::RotateWithId {
                    fs,
                    kek_id: kek,
                    expected_current: current,
                    version: next,
                    sealed,
                    sealed_vwk: Some(sealed_vwk),
                    request_id,
                }),
                None => Ok(consensus::Request::Rotate {
                    fs,
                    kek_id: kek,
                    expected_current: current,
                    version: next,
                    sealed,
                    sealed_vwk: Some(sealed_vwk),
                }),
            }
        })
        .await
    })
    .await;
    if let Ok(rid) = ROTATE_RID.try_with(|r| *r) {
        let mut m = rotate_ids().lock().unwrap();
        if reply.status == Status::Ok && reply.payload.len() >= 4 {
            let v = u32::from_le_bytes(reply.payload[0..4].try_into().unwrap());
            if let Some(r) = m.get_mut(&rid) {
                r.done = Some(v);
            }
        } else if reply.status == Status::Unavailable {
            // The proposal may still commit.  Keep the record, unless no
            // version was ever proposed, in which case nothing can commit.
            if m.get(&rid).map(|r| r.proposed.is_none()).unwrap_or(false) {
                m.remove(&rid);
            }
        } else if reply.status == Status::AuditBackpressure
            && m.get(&rid).map(|r| r.proposed.is_some()).unwrap_or(false)
        {
            // The rotation itself may have committed; only its audit record
            // failed.  Keep the record so a retry returns that version
            // instead of rotating again.
        } else {
            // Definite failure (denied, conflict, bad request, ...): a retry
            // may try again.
            m.remove(&rid);
        }
    }
    reply
}

/// Retire: crypto-shred every version of one KEK up to and including
/// \`upto\`.  Payload: fs u32 | kek id | upto u32.  Audited like every control
/// request; the outcome record carries \`ver=<upto>\`.  After the entry
/// commits, a snapshot is triggered so the Raft log that still carries the
/// sealed versions is purged.
async fn retire_reply(svc: &Service, ctx: &ReqCtx<'_>, payload: &[u8]) -> Reply {
    let mut c = Cursor::new(payload);
    let fs = c.u32().unwrap_or(0);
    let kek = c.kek_id().unwrap_or("-").to_string();
    let upto = c.u32().unwrap_or(0);
    let detail = format!("upto={upto}");
    let kek2 = kek.clone();
    control_path(svc, ctx, Op::Retire, "retire", fs, &kek, &detail, payload, || async move {
        let Some(raft) = svc.raft.get() else {
            return Reply::err(Status::Unavailable);
        };
        if kek2 == "-" || upto == 0 {
            return Reply::err(Status::BadRequest);
        }
        let req = consensus::Request::Retire { fs, kek_id: kek2, upto };
        match consensus::propose(raft, req).await {
            Ok(r) if r.ok => {
                let _ = raft.trigger().snapshot().await;
                Reply::ok(r.version.to_le_bytes().to_vec())
            }
            Ok(r) => Reply::err(Status::from_u8(r.err)),
            Err(_) => Reply::err(Status::Unavailable),
        }
    })
    .await
}


fn wrap_keys_path(cfg: &config::Config) -> std::path::PathBuf {
    if let Some(p) = &cfg.wrap_keys_path {
        return p.clone();
    }
    match &cfg.storage {
        StorageConfig::Standalone { path } => {
            let mut s = path.clone().into_os_string();
            s.push(".wrapkeys");
            s.into()
        }
        StorageConfig::Trove { .. } => {
            let mut s = cfg.audit_log.clone().into_os_string();
            s.push(".wrapkeys");
            s.into()
        }
    }
}

fn build_unseal(cfg: &config::Config, store_path: &std::path::Path) -> Result<Arc<dyn Unseal>, String> {
    let kind = cfg.unseal_backend.as_deref().unwrap_or("file");
    match kind {
        "file" => Ok(Arc::new(FileUnseal::new(&cfg.root_key_file))),
        "separate_media" => {
            anchor::check_separate_media(&cfg.root_key_file, store_path)?;
            Ok(Arc::new(FileUnseal::separate_media(&cfg.root_key_file)))
        }
        "tpm2" => {
            let pub_p = cfg.tpm_seal_pub.clone().ok_or("tpm_seal_pub required for unseal_backend = 'tpm2'")?;
            let priv_p = cfg.tpm_seal_priv.clone().ok_or("tpm_seal_priv required for unseal_backend = 'tpm2'")?;
            Ok(Arc::new(Tpm2Unseal::new(
                pub_p,
                priv_p,
                cfg.tpm_tcti.clone(),
                cfg.tpm_pcr_list.clone(),
            )))
        }
        "tpm2_or_file" => {
            if let (Some(pub_p), Some(priv_p)) = (&cfg.tpm_seal_pub, &cfg.tpm_seal_priv) {
                let tpm = Tpm2Unseal::new(
                    pub_p.clone(),
                    priv_p.clone(),
                    cfg.tpm_tcti.clone(),
                    cfg.tpm_pcr_list.clone(),
                );
                if tpm.root_key().is_ok() {
                    return Ok(Arc::new(tpm));
                }
                eprintln!("ofs-keyd: WARNING: TPM 2.0 unseal failed; falling back to software root_key_file");
            } else {
                eprintln!("ofs-keyd: WARNING: tpm_seal_pub/tpm_seal_priv not configured; falling back to software root_key_file");
            }
            Ok(Arc::new(FileUnseal::new(&cfg.root_key_file)))
        }
        other => Err(format!("unknown unseal_backend '{other}' (expected file, separate_media, tpm2, or tpm2_or_file)")),
    }
}

fn build_anchor(
    cfg: &config::Config,
    store_path: &std::path::Path,
    root: [u8; 32],
) -> Result<Arc<dyn RollbackAnchor>, String> {
    let kind = cfg.anchor_backend.as_deref().unwrap_or("file");
    let nv_index = cfg.tpm_nv_index.clone().unwrap_or_else(|| "0x01500001".to_string());
    match kind {
        "disabled" => Ok(Arc::new(NoopAnchor)),
        "file" => match anchor_path(cfg) {
            Some(p) => {
                let sep = anchor::check_separate_media(&p, store_path).is_ok();
                Ok(Arc::new(FileAnchor::new(p, root, sep)))
            }
            None => Ok(Arc::new(NoopAnchor)),
        },
        "separate_media" => {
            let p = anchor_path(cfg).ok_or("rollback_anchor path required for anchor_backend = 'separate_media'")?;
            anchor::check_separate_media(&p, store_path)?;
            Ok(Arc::new(FileAnchor::new(p, root, true)))
        }
        "tpm2" => {
            let tpm = Tpm2Anchor::new(nv_index, cfg.tpm_tcti.clone());
            tpm.probe()?;
            Ok(Arc::new(tpm))
        }
        "tpm2_or_file" => {
            let tpm = Tpm2Anchor::new(nv_index, cfg.tpm_tcti.clone());
            if tpm.probe().is_ok() {
                return Ok(Arc::new(tpm));
            }
            eprintln!("ofs-keyd: WARNING: TPM 2.0 not available for rollback anchor; falling back to file anchor");
            match anchor_path(cfg) {
                Some(p) => {
                    let sep = anchor::check_separate_media(&p, store_path).is_ok();
                    Ok(Arc::new(FileAnchor::new(p, root, sep)))
                }
                None => Ok(Arc::new(NoopAnchor)),
            }
        }
        other => Err(format!("unknown anchor_backend '{other}' (expected file, separate_media, tpm2, tpm2_or_file, or disabled)")),
    }
}

fn anchor_path(cfg: &config::Config) -> Option<std::path::PathBuf> {
    match &cfg.rollback_anchor {
        Some(p) if p.as_os_str().is_empty() => None,
        Some(p) => Some(p.clone()),
        None => Some(match &cfg.storage {
            StorageConfig::Standalone { path } => {
                let mut s = path.clone().into_os_string();
                s.push(".anchor");
                s.into()
            }
            StorageConfig::Trove { .. } => {
                let mut s = cfg.audit_log.clone().into_os_string();
                s.push(".anchor");
                s.into()
            }
        }),
    }
}

async fn restore_reply(svc: &Service, ctx: &ReqCtx<'_>, payload: &[u8]) -> Reply {
    control_path(svc, ctx, Op::Restore, "restore", 0, "-", "-", payload, || async move {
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
        let Some(raft) = svc.raft.get() else {
            return Reply::err(Status::Unavailable);
        };
        match consensus::propose(raft, req).await {
            Ok(r) if r.ok => Reply::ok(vec![]),
            Ok(r) => Reply::err(Status::from_u8(r.err)),
            Err(_) => Reply::err(Status::Unavailable),
        }
    })
    .await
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
    // Hop limit: a forwarded request is never forwarded again.
    if !is_leader(svc) {
        return Reply::err(Status::Unavailable);
    }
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
        Op::Retire => retire_reply(svc, &ctx, payload).await,
        _ => Reply::err(Status::BadRequest),
    }
}

// silence unused import if HashMap is only used through Service
#[allow(dead_code)]
fn _hm(_: &HashMap<u8, u8>) {}
