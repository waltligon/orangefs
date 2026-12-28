//! ofs-revocation-sidecar: turns signed TrustEdge/OIDF revoked-subjects feeds
//! and SSF/CAEP push events into OrangeFS RevokedKeyIDs + SIGHUP reloads.

use ofs_revocation_sidecar::config::{Config, FeedConfig};
use ofs_revocation_sidecar::jws::{self, SetOutcome, TokenKind, TrustedKey};
use ofs_revocation_sidecar::state::{log, now_secs, Engine};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

enum Event {
    Feed { url: String, subjects: BTreeSet<String> },
    Set { subjects: Vec<String>, jti: Option<String> },
}

struct FeedRuntime {
    cfg: FeedConfig,
    keys: Vec<TrustedKey>,
    etag: Option<String>,
}

fn poll_feed(f: &mut FeedRuntime, agent: &ureq::Agent, leeway: u64) -> Result<Option<BTreeSet<String>>, String> {
    let mut req = agent.get(&f.cfg.url);
    if let Some(e) = &f.etag {
        req = req.set("If-None-Match", e);
    }
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(304, _)) => return Ok(None),
        Err(ureq::Error::Status(code, _)) => return Err(format!("HTTP status {code}")),
        Err(e) => return Err(format!("request failed: {e}")),
    };
    let etag = resp.header("ETag").map(|s| s.to_string());
    let body = resp.into_string().map_err(|e| format!("cannot read body: {e}"))?;
    if body.len() > 8 * 1024 * 1024 {
        return Err("feed body too large".into());
    }
    let v = jws::verify_compact(
        &body,
        &f.keys,
        TokenKind::Feed,
        f.cfg.issuer.as_deref(),
        now_secs(),
        leeway,
    )
    .map_err(|e| format!("rejected feed: {e}"))?;
    let subs = jws::feed_subjects(&v.claims).map_err(|e| format!("rejected feed: {e}"))?;
    // Only remember the ETag of a verified response.
    f.etag = etag;
    Ok(Some(subs.into_iter().collect()))
}

fn extract_set(body: &str, content_type: &str) -> Result<String, String> {
    let t = body.trim();
    if content_type.contains("json") || t.starts_with('{') {
        let v: serde_json::Value = serde_json::from_str(t).map_err(|e| format!("invalid JSON body: {e}"))?;
        for k in ["set", "token", "secevent"] {
            if let Some(s) = v.get(k).and_then(|s| s.as_str()) {
                return Ok(s.to_string());
            }
        }
        return Err("JSON body has no 'set' field".into());
    }
    Ok(t.to_string())
}

fn run_ssf_listener(
    addr: String,
    keys: Vec<TrustedKey>,
    issuer: Option<String>,
    audience: Option<String>,
    leeway: u64,
    tx: mpsc::Sender<Event>,
    engine: Arc<Mutex<Engine>>,
) {
    let server = match tiny_http::Server::http(&addr) {
        Ok(s) => s,
        Err(e) => {
            log(&format!("cannot bind SSF listener on {addr}: {e}"));
            std::process::exit(1);
        }
    };
    log(&format!("SSF push receiver listening on {addr}"));
    loop {
        let mut req = match server.recv_timeout(Duration::from_millis(500)) {
            Ok(Some(r)) => r,
            Ok(None) => {
                if STOP.load(Ordering::SeqCst) {
                    break;
                }
                continue;
            }
            Err(_) => continue,
        };
        let url = req.url().split('?').next().unwrap_or("").to_string();
        let method = req.method().clone();
        let respond = |req: tiny_http::Request, code: u32, msg: &str| {
            let r = tiny_http::Response::from_string(msg.to_string()).with_status_code(code);
            let _ = req.respond(r);
        };
        if url == "/healthz" && method == tiny_http::Method::Get {
            respond(req, 200, "ok\n");
            continue;
        }
        if url != "/ssf/events" || method != tiny_http::Method::Post {
            respond(req, 404, "not found\n");
            continue;
        }
        let ctype = req
            .headers()
            .iter()
            .find(|h| h.field.equiv("Content-Type"))
            .map(|h| h.value.as_str().to_ascii_lowercase())
            .unwrap_or_default();
        let mut body = String::new();
        {
            use std::io::Read;
            let mut reader = req.as_reader().take(1024 * 1024);
            if reader.read_to_string(&mut body).is_err() {
                respond(req, 400, "cannot read body\n");
                continue;
            }
        }
        let token = match extract_set(&body, &ctype) {
            Ok(t) => t,
            Err(e) => {
                log(&format!("SSF: rejected request: {e}"));
                respond(req, 400, &format!("{e}\n"));
                continue;
            }
        };
        let verified = match jws::verify_compact(&token, &keys, TokenKind::Set, issuer.as_deref(), now_secs(), leeway) {
            Ok(v) => v,
            Err(e) => {
                log(&format!("SSF: rejected SET (fail-closed, no config change): {e}"));
                respond(req, 400, &format!("invalid SET: {e}\n"));
                continue;
            }
        };
        if let Some(aud) = &audience {
            let ok = match verified.claims.get("aud") {
                Some(serde_json::Value::String(s)) => s == aud,
                Some(serde_json::Value::Array(a)) => a.iter().any(|x| x.as_str() == Some(aud.as_str())),
                _ => false,
            };
            if !ok {
                log("SSF: rejected SET: audience mismatch");
                respond(req, 400, "invalid SET: audience mismatch\n");
                continue;
            }
        }
        match jws::set_outcome(&verified.claims) {
            Ok(SetOutcome::Revoke(subs)) => {
                let jti = verified.claims.get("jti").and_then(|j| j.as_str()).map(|s| s.to_string());
                if let Some(j) = &jti {
                    let seen = engine.lock().unwrap().seen_jti.contains(j);
                    if seen {
                        log(&format!("SSF: duplicate SET jti {j} ignored"));
                        respond(req, 202, "duplicate\n");
                        continue;
                    }
                }
                log(&format!("SSF: verified revocation SET for subject(s) {}", subs.join(",")));
                let _ = tx.send(Event::Set { subjects: subs, jti });
                respond(req, 202, "accepted\n");
            }
            Ok(SetOutcome::Ignore(why)) => {
                log(&format!("SSF: verified SET ignored: {why}"));
                respond(req, 202, "ignored\n");
            }
            Err(e) => {
                log(&format!("SSF: rejected SET: {e}"));
                respond(req, 400, &format!("invalid SET: {e}\n"));
            }
        }
    }
}

fn usage() -> ! {
    eprintln!("usage: ofs-revocation-sidecar <config.toml> [--once]");
    eprintln!("  --once   poll every feed one time, reconcile, and exit");
    std::process::exit(2);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        usage();
    }
    let once = args.iter().any(|a| a == "--once");
    let cfg = match Config::load(std::path::Path::new(&args[0])) {
        Ok(c) => c,
        Err(e) => {
            log(&format!("configuration error: {e}"));
            std::process::exit(1);
        }
    };
    let leeway = cfg.clock_skew_secs;

    // Load all trusted keys up front; a bad key file is a startup failure.
    let mut feeds = Vec::new();
    for f in &cfg.feeds {
        let mut keys = Vec::new();
        for p in &f.trusted_key_files {
            match TrustedKey::load(p) {
                Ok(k) => keys.push(k),
                Err(e) => {
                    log(&format!("configuration error: {e}"));
                    std::process::exit(1);
                }
            }
        }
        feeds.push(FeedRuntime { cfg: f.clone(), keys, etag: None });
    }
    let mut ssf_keys = Vec::new();
    for p in &cfg.ssf_trusted_keys {
        match TrustedKey::load(p) {
            Ok(k) => ssf_keys.push(k),
            Err(e) => {
                log(&format!("configuration error: {e}"));
                std::process::exit(1);
            }
        }
    }

    let engine = match Engine::new(cfg) {
        Ok(e) => Arc::new(Mutex::new(e)),
        Err(e) => {
            log(&format!("startup error: {e}"));
            std::process::exit(1);
        }
    };
    {
        let e = engine.lock().unwrap();
        log(&format!(
            "started: {} {}, {} baseline revoked kid(s), {} feed(s)",
            if e.cfg.revoked_key_ids_file.is_some() { "revoked kid list" } else { "config" },
            e.target_path().display(),
            e.baseline.len(),
            feeds.len()
        ));
    }

    unsafe {
        libc::signal(libc::SIGTERM, on_term as *const () as usize);
        libc::signal(libc::SIGINT, on_term as *const () as usize);
    }

    let (tx, rx) = mpsc::channel::<Event>();

    // SSF listener thread.
    let ssf_listen = engine.lock().unwrap().cfg.ssf_listen.clone();
    if let Some(addr) = ssf_listen {
        let (issuer, audience) = {
            let e = engine.lock().unwrap();
            (e.cfg.ssf_issuer.clone(), e.cfg.ssf_audience.clone())
        };
        let tx2 = tx.clone();
        let eng2 = engine.clone();
        std::thread::spawn(move || run_ssf_listener(addr, ssf_keys, issuer, audience, leeway, tx2, eng2));
    }

    // One poller thread per feed.
    let default_interval = engine.lock().unwrap().cfg.poll_interval_secs.max(1);
    for mut f in feeds {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let agent = ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(10))
                .redirects(0)
                .build();
            let interval = f.cfg.poll_interval_secs.unwrap_or(default_interval).max(1);
            let url = f.cfg.url.clone();
            loop {
                match poll_feed(&mut f, &agent, leeway) {
                    Ok(Some(subjects)) => {
                        let _ = tx.send(Event::Feed { url: url.clone(), subjects });
                    }
                    Ok(None) => {}
                    Err(e) => log(&format!("feed {url}: {e}; keeping current revocations")),
                }
                if once || STOP.load(Ordering::SeqCst) {
                    break;
                }
                for _ in 0..(interval * 5) {
                    if STOP.load(Ordering::SeqCst) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        });
    }

    let started = std::time::Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(300)) {
            Ok(ev) => {
                let mut e = engine.lock().unwrap();
                match ev {
                    Event::Feed { url, subjects } => {
                        let prev = e.feed_subjects.get(&url);
                        if prev != Some(&subjects) {
                            log(&format!("feed {url}: verified, {} revoked subject(s)", subjects.len()));
                        }
                        e.feed_subjects.insert(url, subjects);
                    }
                    Event::Set { subjects, jti } => {
                        if let Some(j) = jti {
                            e.seen_jti.insert(j);
                        }
                        e.add_ssf_subjects(&subjects);
                        if let Err(err) = e.save_state() {
                            log(&format!("state save failed: {err}"));
                        }
                    }
                }
                if let Err(err) = e.reconcile() {
                    log(&format!("reconcile failed: {err}"));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        if once && started.elapsed() > Duration::from_secs(12) {
            break;
        }
    }
    log("stopping");
}
