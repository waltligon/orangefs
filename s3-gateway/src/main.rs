//! ofs-s3-gw: OrangeFS S3/HTTP gateway (Phase 1 prototype).
mod backend;
mod config;
mod enc;
mod ffi;
mod jws;
mod policy;
mod pool;
mod s3impl;
mod sts;
mod trust;

use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as ConnBuilder;
use s3s::service::S3ServiceBuilder;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tracing::{error, info};

fn usage() -> ! {
    eprintln!("usage: ofs-s3-gw --config <gateway.toml>");
    std::process::exit(2)
}

/// Color logs only when the output stream (stdout) is a terminal and NO_COLOR
/// is unset or empty (https://no-color.org).
fn use_ansi_logs(is_terminal: bool, no_color: Option<&std::ffi::OsStr>) -> bool {
    is_terminal && no_color.map_or(true, |v| v.is_empty())
}

fn main() -> anyhow::Result<()> {
    use std::io::IsTerminal;
    let ansi = use_ansi_logs(
        std::io::stdout().is_terminal(),
        std::env::var_os("NO_COLOR").as_deref(),
    );
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_ansi(ansi)
        .init();
    let args: Vec<String> = std::env::args().collect();
    let path = match args.iter().position(|a| a == "--config") {
        Some(i) if i + 1 < args.len() => args[i + 1].clone(),
        _ => usage(),
    };
    let cfg = config::Config::load(&path)?;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let r = rt.block_on(run(cfg));
    rt.shutdown_timeout(std::time::Duration::from_secs(5));
    ffi::finalize();
    r
}

/// STS requests are form-encoded POSTs (or GETs) to "/" carrying Action=...
fn is_sts(req: &Request<Incoming>) -> bool {
    if req.uri().path() != "/" {
        return false;
    }
    let q_action = req.uri().query().is_some_and(|q| url::form_urlencoded::parse(q.as_bytes()).any(|(k, _)| k == "Action"));
    let form = req
        .headers()
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/x-www-form-urlencoded"));
    (req.method() == hyper::Method::POST && form) || q_action
}

async fn handle_sts(sts: Arc<sts::Sts>, req: Request<Incoming>) -> Response<s3s::Body> {
    let mut params: HashMap<String, String> = req
        .uri()
        .query()
        .map(|q| url::form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default();
    if req.method() == hyper::Method::POST {
        match Limited::new(req.into_body(), 64 * 1024).collect().await {
            Ok(b) => {
                let body: Bytes = b.to_bytes();
                params.extend(url::form_urlencoded::parse(&body).into_owned());
            }
            Err(_) => {
                return Response::builder().status(413).body(s3s::Body::from("request too large".to_owned())).unwrap();
            }
        }
    }
    let (status, xml) = sts::sts_response(&sts, &params);
    info!(status, "sts AssumeRoleWithWebIdentity");
    Response::builder()
        .status(status)
        .header("content-type", "text/xml")
        .body(s3s::Body::from(xml))
        .unwrap()
}

// ring keeps the build free of cmake/NASM; rustls marks it deprecated only
// because it lacks post-quantum key exchange.
#[allow(deprecated)]
fn tls_acceptor(t: &config::TlsConfig) -> anyhow::Result<TlsAcceptor> {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::metadata(&t.key_file)?.permissions().mode() & 0o077 != 0 {
        anyhow::bail!("TLS key file {} must not be group/world accessible (chmod 600)", t.key_file.display());
    }
    let certs: Vec<_> = rustls_pemfile::certs(&mut std::fs::read(&t.cert_file)?.as_slice()).collect::<Result<_, _>>()?;
    if certs.is_empty() {
        anyhow::bail!("no certificates in {}", t.cert_file.display());
    }
    let key = rustls_pemfile::private_key(&mut std::fs::read(&t.key_file)?.as_slice())?
        .ok_or_else(|| anyhow::anyhow!("no private key in {}", t.key_file.display()))?;
    let mut sc = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    sc.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(sc)))
}

fn enc_policy(cfg: &config::Config) -> anyhow::Result<Option<s3impl::EncPolicy>> {
    let Some(e) = &cfg.encryption else { return Ok(None) };
    let active = enc::KeyRing::load_kek_file(&e.kek_file)?;
    let mut older = Vec::new();
    for p in &e.previous {
        older.push((p.kek_id.clone(), enc::KeyRing::load_kek_file(&p.kek_file)?));
    }
    let ring = enc::KeyRing::new(&e.kek_id, active, older).map_err(|x| anyhow::anyhow!("{x}"))?;
    info!(kek_id = %e.kek_id, buckets = ?e.buckets, per_request = e.allow_request_header, chunk_size = ?e.chunk_size, max_chunk_size = e.max_chunk_size, "encrypted objects enabled (OFS-ENC-v1)");
    Ok(Some(s3impl::EncPolicy {
        ring: Arc::new(ring),
        buckets: e.buckets.iter().cloned().collect(),
        allow_request_header: e.allow_request_header,
        chunk_size: e.chunk_size,
        max_chunk_size: e.max_chunk_size,
    }))
}

async fn run(cfg: config::Config) -> anyhow::Result<()> {
    let sts = Arc::new(sts::Sts::from_config(&cfg)?);
    {
        let s = sts.clone();
        tokio::task::spawn_blocking(move || s.start_background()).await??;
    }
    let tls = cfg.tls.as_ref().map(tls_acceptor).transpose()?;
    let enc = enc_policy(&cfg)?;
    let backend = Arc::new(backend::PosixBackend::new(&cfg.orangefs).await?);
    let chunk = backend.chunk_size();
    let gw = s3impl::Gateway { backend, sts: sts.clone(), chunk, enc };

    let s3 = {
        let mut b = S3ServiceBuilder::new(gw);
        // Fail closed: auth + access are always installed; unsigned or
        // unknown-key requests are rejected for every operation.
        b.set_auth(sts::GatewayAuth(sts.clone()));
        b.set_access(sts::GatewayAccess(sts.clone()));
        b.build()
    };

    let listener = TcpListener::bind(&cfg.listen).await?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    info!("ofs-s3-gw listening on {scheme}://{} (region {})", listener.local_addr()?, cfg.region);
    let conn = ConnBuilder::new(TokioExecutor::new());
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut ctrl_c = std::pin::pin!(tokio::signal::ctrl_c());

    loop {
        let (sock, _) = tokio::select! {
            r = listener.accept() => match r {
                Ok(c) => c,
                Err(e) => { error!("accept: {e}"); continue; }
            },
            _ = ctrl_c.as_mut() => break,
            _ = term.recv() => break,
        };
        let (s3, sts) = (s3.clone(), sts.clone());
        let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
            let (s3, sts) = (s3.clone(), sts.clone());
            async move {
                if is_sts(&req) {
                    Ok::<_, s3s::HttpError>(handle_sts(sts, req).await)
                } else {
                    hyper::service::Service::call(&s3, req).await
                }
            }
        });
        match &tls {
            None => {
                let c = conn.serve_connection(TokioIo::new(sock), svc).into_owned();
                let c = graceful.watch(c);
                tokio::spawn(async move {
                    let _ = c.await;
                });
            }
            Some(acc) => {
                let (acc, conn, watcher) = (acc.clone(), conn.clone(), graceful.watcher());
                tokio::spawn(async move {
                    let stream = match tokio::time::timeout(std::time::Duration::from_secs(10), acc.accept(sock)).await {
                        Ok(Ok(s)) => s,
                        Ok(Err(e)) => {
                            tracing::debug!("TLS handshake failed: {e}");
                            return;
                        }
                        Err(_) => return,
                    };
                    let c = conn.serve_connection(TokioIo::new(stream), svc).into_owned();
                    let _ = watcher.watch(c).await;
                });
            }
        }
    }
    info!("shutting down");
    tokio::select! {
        () = graceful.shutdown() => {},
        () = tokio::time::sleep(std::time::Duration::from_secs(10)) => {},
    }
    Ok(())
}

#[cfg(test)]
mod log_color_tests {
    use super::use_ansi_logs;
    use std::ffi::OsStr;

    #[test]
    fn ansi_only_on_terminal_without_no_color() {
        assert!(use_ansi_logs(true, None));
        assert!(use_ansi_logs(true, Some(OsStr::new(""))));
        assert!(!use_ansi_logs(true, Some(OsStr::new("1"))));
        assert!(!use_ansi_logs(true, Some(OsStr::new("0"))));
        assert!(!use_ansi_logs(false, None));
        assert!(!use_ansi_logs(false, Some(OsStr::new(""))));
        assert!(!use_ansi_logs(false, Some(OsStr::new("1"))));
    }
}
