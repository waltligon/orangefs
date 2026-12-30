//! Live trust material: JWT verification keys (static PEM and/or a polled
//! JWKS) and revoked subjects (local file and/or a polled, signed
//! `/.well-known/revoked-subjects` feed).
//!
//! Fail closed: a fetched JWKS or feed is only applied after it fully
//! verifies.  A bad signature, a tampered, expired, replayed (older iat)
//! or malformed document is rejected and the previous verified state is
//! kept, so a network attacker can never drop an existing revocation.
use crate::config::{JwksConfig, RevocationFeedConfig};
use crate::jws::{self, TokenKind, TrustedKey};
use crate::sts::{now, subject_hash};
use jsonwebtoken::{decode, decode_header, Algorithm, Validation};
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};
use tracing::{info, warn};

// ------------------------------------------------------------------ fetch

pub struct Fetcher {
    agent: ureq::Agent,
    etag: Mutex<Option<String>>,
    url: String,
    max_bytes: u64,
}

pub enum Fetched {
    NotModified,
    Body(String, Option<String>),
}

// ring keeps the build free of cmake/NASM; rustls marks it deprecated only
// because it lacks post-quantum key exchange.
#[allow(deprecated)]
fn tls_config(ca_file: Option<&PathBuf>) -> anyhow::Result<Option<Arc<rustls::ClientConfig>>> {
    let Some(ca) = ca_file else { return Ok(None) };
    let mut roots = rustls::RootCertStore::empty();
    let pem = std::fs::read(ca)?;
    let mut n = 0;
    for c in rustls_pemfile::certs(&mut pem.as_slice()) {
        roots.add(c?)?;
        n += 1;
    }
    if n == 0 {
        anyhow::bail!("no certificates in CA file {}", ca.display());
    }
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Some(Arc::new(cfg)))
}

impl Fetcher {
    pub fn new(url: &str, ca_file: Option<&PathBuf>, max_bytes: u64) -> anyhow::Result<Fetcher> {
        let u = url::Url::parse(url)?;
        if u.scheme() != "https" && u.scheme() != "http" {
            anyhow::bail!("{url}: only http(s) URLs are supported");
        }
        let mut b = ureq::AgentBuilder::new().timeout(Duration::from_secs(10)).redirects(0);
        if let Some(t) = tls_config(ca_file)? {
            b = b.tls_config(t);
        }
        Ok(Fetcher { agent: b.build(), etag: Mutex::new(None), url: url.to_owned(), max_bytes })
    }

    pub fn fetch(&self) -> Result<Fetched, String> {
        let mut req = self.agent.get(&self.url);
        if let Some(e) = self.etag.lock().unwrap().as_deref() {
            req = req.set("If-None-Match", e);
        }
        let resp = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::Status(304, _)) => return Ok(Fetched::NotModified),
            Err(ureq::Error::Status(c, _)) => return Err(format!("HTTP status {c}")),
            Err(e) => return Err(format!("request failed: {e}")),
        };
        if resp.status() == 304 {
            return Ok(Fetched::NotModified);
        }
        let etag = resp.header("ETag").map(str::to_owned);
        let mut body = String::new();
        use std::io::Read;
        resp.into_reader()
            .take(self.max_bytes + 1)
            .read_to_string(&mut body)
            .map_err(|e| format!("cannot read body: {e}"))?;
        if body.len() as u64 > self.max_bytes {
            return Err("response body too large".into());
        }
        Ok(Fetched::Body(body, etag))
    }

    /// Only the ETag of a response that verified is remembered.
    pub fn accept_etag(&self, etag: Option<String>) {
        *self.etag.lock().unwrap() = etag;
    }
}

// ------------------------------------------------------------------ JWT keys

pub struct JwtVerifier {
    static_keys: Vec<TrustedKey>,
    jwks: RwLock<Vec<TrustedKey>>,
    jwks_iat: Mutex<u64>,
    allowed: Vec<Algorithm>,
    issuer: String,
    audience: String,
    jwks_cfg: Option<(JwksConfig, Vec<TrustedKey>, Fetcher)>,
}

pub fn parse_alg(a: &str) -> anyhow::Result<Algorithm> {
    Ok(match a {
        "EdDSA" => Algorithm::EdDSA,
        "RS256" => Algorithm::RS256,
        "ES256" => Algorithm::ES256,
        other => anyhow::bail!("unsupported jwt algorithm {other} (EdDSA, ES256, RS256)"),
    })
}

/// Parses a JWKS document; rejects the WHOLE set if any key is private,
/// symmetric or malformed.  Keys with use != "sig" or an algorithm not in
/// `allowed` are skipped.  At least one usable key is required.
pub fn parse_jwks(v: &Value, allowed: &[Algorithm]) -> Result<Vec<TrustedKey>, String> {
    let keys = v.get("keys").and_then(Value::as_array).ok_or("JWKS has no keys array")?;
    let mut out = Vec::new();
    for (i, k) in keys.iter().enumerate() {
        if k.get("use").and_then(Value::as_str).is_some_and(|u| u != "sig") {
            continue;
        }
        let tk = TrustedKey::from_jwk_value(&format!("jwks[{i}]"), k).map_err(|e| e.0)?;
        if allowed.contains(&tk.alg) {
            out.push(tk);
        }
    }
    if out.is_empty() {
        return Err("JWKS holds no usable signing key".into());
    }
    if out.len() > 1 && out.iter().any(|k| k.kid.is_none()) {
        return Err("JWKS with several keys must give every key a kid".into());
    }
    Ok(out)
}

impl JwtVerifier {
    pub fn new(
        issuer: &str,
        audience: &str,
        allowed: Vec<Algorithm>,
        static_key: Option<TrustedKey>,
        jwks_cfg: Option<JwksConfig>,
    ) -> anyhow::Result<JwtVerifier> {
        let mut static_keys = Vec::new();
        if let Some(k) = static_key {
            if !allowed.contains(&k.alg) {
                anyhow::bail!("jwt_public_key is {:?} but jwt_algorithms does not allow it", k.alg);
            }
            static_keys.push(k);
        }
        let jwks_cfg = match jwks_cfg {
            None => None,
            Some(c) => {
                let mut signers = Vec::new();
                for p in &c.signing_keys {
                    signers.push(TrustedKey::load(p).map_err(|e| anyhow::anyhow!("{e}"))?);
                }
                if c.signed && signers.is_empty() {
                    anyhow::bail!("jwks.signed = true needs jwks.signing_keys");
                }
                let f = Fetcher::new(&c.url, c.ca_file.as_ref(), 1 << 20)?;
                Some((c, signers, f))
            }
        };
        if static_keys.is_empty() && jwks_cfg.is_none() {
            anyhow::bail!("configure sts.jwt_public_key and/or [sts.jwks]");
        }
        Ok(JwtVerifier {
            static_keys,
            jwks: RwLock::new(Vec::new()),
            jwks_iat: Mutex::new(0),
            allowed,
            issuer: issuer.to_owned(),
            audience: audience.to_owned(),
            jwks_cfg,
        })
    }

    pub fn has_jwks(&self) -> bool {
        self.jwks_cfg.is_some()
    }

    pub fn refresh_secs(&self) -> u64 {
        self.jwks_cfg.as_ref().map(|c| c.0.refresh_secs).unwrap_or(300)
    }

    /// Fetches and (only if it verifies) installs the JWKS.
    pub fn refresh_jwks(&self) -> Result<bool, String> {
        let Some((cfg, signers, f)) = &self.jwks_cfg else { return Ok(false) };
        let (body, etag) = match f.fetch()? {
            Fetched::NotModified => return Ok(false),
            Fetched::Body(b, e) => (b, e),
        };
        let (doc, iat) = if cfg.signed {
            let v = jws::verify_compact(&body, signers, TokenKind::Jwks, cfg.issuer.as_deref(), now(), 60)
                .map_err(|e| format!("signed JWKS rejected: {e}"))?;
            let iat = v.claims.get("iat").and_then(Value::as_u64).unwrap_or(0);
            (v.claims, iat)
        } else {
            (serde_json::from_str::<Value>(&body).map_err(|e| format!("JWKS is not JSON: {e}"))?, 0)
        };
        let keys = parse_jwks(&doc, &self.allowed)?;
        {
            let mut last = self.jwks_iat.lock().unwrap();
            if cfg.signed && iat < *last {
                return Err(format!("signed JWKS replay rejected (iat {iat} older than {})", *last));
            }
            *last = iat;
        }
        let n = keys.len();
        *self.jwks.write().unwrap() = keys;
        f.accept_etag(etag);
        info!(keys = n, "JWKS updated");
        Ok(true)
    }

    /// Verifies a JWT against every trusted key that matches its alg/kid.
    pub fn verify(&self, token: &str) -> Result<Value, VerifyErr> {
        let hdr = decode_header(token).map_err(|e| VerifyErr::Invalid(format!("bad JWT header: {e}")))?;
        if !self.allowed.contains(&hdr.alg) {
            return Err(VerifyErr::Invalid(format!("JWT alg {:?} not accepted", hdr.alg)));
        }
        let jwks = self.jwks.read().unwrap();
        let cands: Vec<&TrustedKey> = self
            .static_keys
            .iter()
            .chain(jwks.iter())
            .filter(|k| k.alg == hdr.alg)
            .filter(|k| match (&k.kid, &hdr.kid) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            })
            .collect();
        if cands.is_empty() {
            return Err(VerifyErr::Invalid(format!("no trusted key for alg {:?} kid {:?}", hdr.alg, hdr.kid)));
        }
        let mut v = Validation::new(hdr.alg);
        v.set_issuer(&[self.issuer.as_str()]);
        v.set_audience(&[self.audience.as_str()]);
        v.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        v.leeway = 30;
        v.validate_exp = true;
        v.validate_nbf = true;
        let mut last = VerifyErr::Invalid("signature verification failed".into());
        for k in cands {
            match decode::<Value>(token, &k.key, &v) {
                Ok(d) => return Ok(d.claims),
                Err(e) if matches!(e.kind(), jsonwebtoken::errors::ErrorKind::ExpiredSignature) => return Err(VerifyErr::Expired),
                Err(e) => last = VerifyErr::Invalid(format!("token verification failed: {e}")),
            }
        }
        Err(last)
    }
}

#[derive(Debug)]
pub enum VerifyErr {
    Expired,
    Invalid(String),
}

// ------------------------------------------------------------------ revocation

#[derive(Default)]
struct FileState {
    mtime: Option<SystemTime>,
    hashes: HashSet<[u8; 8]>,
}

#[derive(Default)]
struct FeedState {
    hashes: HashSet<[u8; 8]>,
    subjects: usize,
    last_iat: u64,
    loaded: bool,
}

pub struct Revocations {
    file: Option<PathBuf>,
    file_state: Mutex<FileState>,
    feed: RwLock<FeedState>,
    feed_cfg: Option<(RevocationFeedConfig, Vec<TrustedKey>, Fetcher)>,
}

impl Revocations {
    pub fn new(file: Option<PathBuf>, feed: Option<RevocationFeedConfig>) -> anyhow::Result<Revocations> {
        let feed_cfg = match feed {
            None => None,
            Some(c) => {
                if c.trusted_keys.is_empty() {
                    anyhow::bail!("[revocation] needs trusted_keys (feed signer public keys)");
                }
                let mut keys = Vec::new();
                for p in &c.trusted_keys {
                    keys.push(TrustedKey::load(p).map_err(|e| anyhow::anyhow!("{e}"))?);
                }
                let f = Fetcher::new(&c.feed_url, c.ca_file.as_ref(), 8 << 20)?;
                Some((c, keys, f))
            }
        };
        Ok(Revocations { file, file_state: Mutex::new(FileState::default()), feed: RwLock::new(FeedState::default()), feed_cfg })
    }

    pub fn has_feed(&self) -> bool {
        self.feed_cfg.is_some()
    }

    pub fn poll_secs(&self) -> u64 {
        self.feed_cfg.as_ref().map(|c| c.0.poll_secs).unwrap_or(30)
    }

    pub fn require_initial(&self) -> bool {
        self.feed_cfg.as_ref().is_some_and(|c| c.0.require_initial)
    }

    fn refresh_file(&self) {
        let Some(path) = &self.file else { return };
        let mut st = self.file_state.lock().unwrap();
        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        if mtime.is_some() && mtime == st.mtime {
            return;
        }
        match std::fs::read_to_string(path) {
            Ok(text) => {
                st.hashes = text
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .map(subject_hash)
                    .collect();
                st.mtime = mtime;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                st.hashes.clear();
                st.mtime = None;
            }
            Err(e) => warn!("cannot read revoked-subjects file, keeping previous list: {e}"),
        }
    }

    pub fn is_hash_revoked(&self, h: &[u8; 8]) -> bool {
        self.refresh_file();
        self.file_state.lock().unwrap().hashes.contains(h) || self.feed.read().unwrap().hashes.contains(h)
    }

    pub fn is_subject_revoked(&self, sub: &str) -> bool {
        self.is_hash_revoked(&subject_hash(sub))
    }

    /// Applies an already-fetched feed body (verifying it first).
    pub fn apply_feed(&self, body: &str) -> Result<usize, String> {
        let Some((cfg, keys, _)) = &self.feed_cfg else { return Err("no feed configured".into()) };
        let v = jws::verify_compact(body, keys, TokenKind::Feed, cfg.issuer.as_deref(), now(), cfg.leeway_secs)
            .map_err(|e| format!("revocation feed rejected: {e}"))?;
        let subs = jws::feed_subjects(&v.claims).map_err(|e| format!("revocation feed rejected: {e}"))?;
        let iat = v.claims.get("iat").and_then(Value::as_u64).unwrap_or(0);
        tracing::debug!(signer = %v.key_label, alg = ?v.alg, iat, "revocation feed verified");
        let mut st = self.feed.write().unwrap();
        if iat < st.last_iat {
            return Err(format!("revocation feed replay rejected (iat {iat} older than {})", st.last_iat));
        }
        st.hashes = subs.iter().map(|s| subject_hash(s)).collect();
        st.subjects = subs.len();
        st.last_iat = iat;
        st.loaded = true;
        Ok(subs.len())
    }

    pub fn refresh_feed(&self) -> Result<bool, String> {
        let Some((_, _, f)) = &self.feed_cfg else { return Ok(false) };
        match f.fetch()? {
            Fetched::NotModified => Ok(false),
            Fetched::Body(b, etag) => {
                let before = self.feed.read().unwrap().subjects;
                let n = self.apply_feed(&b)?;
                f.accept_etag(etag);
                if n != before {
                    info!(subjects = n, "revoked-subjects feed updated");
                }
                Ok(true)
            }
        }
    }
}

/// Initial synchronous load + background refresh threads.
pub fn start(verifier: Arc<JwtVerifier>, rev: Arc<Revocations>) -> anyhow::Result<()> {
    if verifier.has_jwks() {
        match verifier.refresh_jwks() {
            Ok(_) => {}
            Err(e) if verifier.static_keys.is_empty() => anyhow::bail!("initial JWKS fetch failed and no static key: {e}"),
            Err(e) => warn!("initial JWKS fetch failed (static key still trusted): {e}"),
        }
        let v = verifier.clone();
        std::thread::Builder::new().name("jwks-refresh".into()).spawn(move || loop {
            std::thread::sleep(Duration::from_secs(v.refresh_secs()));
            if let Err(e) = v.refresh_jwks() {
                warn!("JWKS refresh rejected, keeping previous keys: {e}");
            }
        })?;
    }
    if rev.has_feed() {
        if let Err(e) = rev.refresh_feed() {
            if rev.require_initial() {
                anyhow::bail!("initial revoked-subjects feed load failed: {e}");
            }
            warn!("initial revoked-subjects feed load failed: {e}");
        }
        let r = rev.clone();
        std::thread::Builder::new().name("revocation-feed".into()).spawn(move || loop {
            std::thread::sleep(Duration::from_secs(r.poll_secs()));
            if let Err(e) = r.refresh_feed() {
                warn!("revoked-subjects feed rejected, keeping previous revocations: {e}");
            }
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use base64::Engine;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;

    fn b64(v: &Value) -> String {
        B64.encode(serde_json::to_vec(v).unwrap())
    }

    fn jws_sign(sk: &SigningKey, hdr: Value, claims: Value) -> String {
        let si = format!("{}.{}", b64(&hdr), b64(&claims));
        let sig = sk.sign(si.as_bytes());
        format!("{si}.{}", B64.encode(sig.to_bytes()))
    }

    fn jwk_of(sk: &SigningKey, kid: &str) -> Value {
        json!({"kty": "OKP", "crv": "Ed25519", "kid": kid, "use": "sig", "x": B64.encode(sk.verifying_key().to_bytes())})
    }

    fn feed_revocations(dir: &std::path::Path, sk: &SigningKey) -> Revocations {
        let pk = dir.join("feed.jwk");
        std::fs::write(&pk, serde_json::to_vec(&jwk_of(sk, "feed-1")).unwrap()).unwrap();
        let cfg = RevocationFeedConfig {
            feed_url: "http://127.0.0.1:9/.well-known/revoked-subjects".into(),
            issuer: Some("https://trust.example.org".into()),
            trusted_keys: vec![pk],
            ca_file: None,
            poll_secs: 30,
            leeway_secs: 60,
            require_initial: false,
        };
        Revocations::new(None, Some(cfg)).unwrap()
    }

    fn feed(sk: &SigningKey, iat: u64, subs: &[&str]) -> String {
        let entries: Vec<Value> = subs.iter().map(|s| json!({"subject": s})).collect();
        jws_sign(
            sk,
            json!({"alg": "EdDSA", "typ": "trustedge-revoked-subjects+jwt", "kid": "feed-1"}),
            json!({"iss": "https://trust.example.org", "iat": iat, "exp": now() + 300, "entries": entries}),
        )
    }

    #[test]
    fn feed_fail_closed_keeps_state() {
        let dir = std::env::temp_dir().join(format!("ofs-s3-trust-{}", crate::sts::request_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sk = SigningKey::from_bytes(&[3u8; 32]);
        let r = feed_revocations(&dir, &sk);
        let t = now();
        assert_eq!(r.apply_feed(&feed(&sk, t, &["agent:x", "human@org"])).unwrap(), 2);
        assert!(r.is_subject_revoked("agent:x") && !r.is_subject_revoked("other"));
        // wrong signer, tampered payload, unsigned, wrong issuer, replay: all rejected, state kept
        let evil = SigningKey::from_bytes(&[4u8; 32]);
        assert!(r.apply_feed(&feed(&evil, t + 1, &[])).is_err());
        let good = feed(&sk, t + 1, &[]);
        let mut parts: Vec<String> = good.split('.').map(str::to_owned).collect();
        parts[1] = b64(&json!({"iss": "https://trust.example.org", "iat": t + 1, "exp": now() + 300, "entries": []}));
        parts[2] = parts[2].chars().rev().collect();
        assert!(r.apply_feed(&parts.join(".")).is_err());
        assert!(r.apply_feed(&format!("{}.{}.", b64(&json!({"alg": "none"})), parts[1])).is_err());
        let wrong_iss = jws_sign(&sk, json!({"alg": "EdDSA", "kid": "feed-1"}), json!({"iss": "https://evil.example", "iat": t + 1, "exp": now() + 300, "entries": []}));
        assert!(r.apply_feed(&wrong_iss).is_err());
        assert!(r.apply_feed(&feed(&sk, t - 100, &[])).is_err(), "older feed replay");
        assert!(r.is_subject_revoked("agent:x"), "existing revocations survive rejected feeds");
        // a newer valid feed can un-revoke
        assert_eq!(r.apply_feed(&feed(&sk, t + 2, &["human@org"])).unwrap(), 1);
        assert!(!r.is_subject_revoked("agent:x") && r.is_subject_revoked("human@org"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn jwks_parsing_is_strict() {
        let a = SigningKey::from_bytes(&[5u8; 32]);
        let b = SigningKey::from_bytes(&[6u8; 32]);
        let ok = json!({"keys": [jwk_of(&a, "k1"), jwk_of(&b, "k2")]});
        assert_eq!(parse_jwks(&ok, &[Algorithm::EdDSA]).unwrap().len(), 2);
        let mut private = jwk_of(&a, "k1");
        private["d"] = json!(B64.encode([5u8; 32]));
        assert!(parse_jwks(&json!({"keys": [private, jwk_of(&b, "k2")]}), &[Algorithm::EdDSA]).is_err());
        assert!(parse_jwks(&json!({"keys": [{"kty": "oct", "k": "AAAA", "kid": "h"}]}), &[Algorithm::EdDSA]).is_err());
        assert!(parse_jwks(&json!({"keys": []}), &[Algorithm::EdDSA]).is_err());
        assert!(parse_jwks(&json!({"nokeys": 1}), &[Algorithm::EdDSA]).is_err());
        assert!(parse_jwks(&ok, &[Algorithm::RS256]).is_err(), "no key for allowed algs");
        let mut nokid = jwk_of(&a, "x");
        nokid.as_object_mut().unwrap().remove("kid");
        assert!(parse_jwks(&json!({"keys": [nokid, jwk_of(&b, "k2")]}), &[Algorithm::EdDSA]).is_err());
    }
}
