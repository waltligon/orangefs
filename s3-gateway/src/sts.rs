//! Gateway-hosted STS (AssumeRoleWithWebIdentity) and SigV4 session auth.
//!
//! Flow: a client presents a JWT from a trusted federated issuer (for
//! example a TrustEdge cloud_wif token).  The gateway verifies signature
//! (static key and/or live JWKS), iss, aud, exp and sub, checks revocation
//! (local file and/or signed feed) for the subject AND every actor in an
//! RFC 8693 `act` chain, maps the subject to a non-root OrangeFS uid/gid,
//! and mints short-lived SigV4 session credentials.
//!
//! The credentials are STATELESS: the AccessKeyId carries the session
//! claims (uid, gid, expiry, subject hash, flags, nonce) plus an HMAC under
//! the gateway master key; the secret key is an HMAC of the AccessKeyId.
//! Delegated (agentic) sessions carry their attenuated policy (sub, act
//! chain, scopes) inside the session token, sealed with an HMAC bound to the
//! AccessKeyId, so any gateway holding the same master key enforces it with
//! no shared session store.
use crate::config::{Config, IdentityMap};
use crate::policy::{self, Need, SessionPolicy};
use crate::trust::{JwtVerifier, Revocations, VerifyErr};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

type HmacSha256 = Hmac<Sha256>;

const AKID_PREFIX: &str = "OFS1";
const PAYLOAD_LEN: usize = 32;
const MAC_LEN: usize = 16;
/// payload[24] flag: the session is restricted and needs an OFSTOK2 token.
const FLAG_RESTRICTED: u8 = 0x01;
const TOKEN_V1: &str = "OFSTOK1.";
const TOKEN_V2: &str = "OFSTOK2.";
const MAX_POLICY_BYTES: usize = 8 * 1024;

/// The OrangeFS identity an authenticated S3 request runs as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub uid: u32,
    pub gid: u32,
    pub expires: u64,
    pub subject_hash: [u8; 8],
    pub restricted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: String,
    pub expiration: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SessionError {
    Malformed,
    BadMac,
    Expired,
    Revoked,
}

#[derive(Debug)]
pub enum StsError {
    InvalidIdentityToken(String),
    ExpiredToken,
    AccessDenied(String),
    InvalidParameter(String),
}

pub struct Sts {
    master: Vec<u8>,
    verifier: Arc<JwtVerifier>,
    revocations: Arc<Revocations>,
    identities: HashMap<String, IdentityMap>,
    default_secs: u64,
    max_secs: u64,
    issuer: String,
    audience: String,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

pub fn subject_hash(sub: &str) -> [u8; 8] {
    let mut h = Sha256::new();
    h.update(b"ofs-s3-sub:");
    h.update(sub.as_bytes());
    let d = h.finalize();
    let mut o = [0u8; 8];
    o.copy_from_slice(&d[..8]);
    o
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Sts {
    pub fn from_config(cfg: &Config) -> anyhow::Result<Sts> {
        let hexkey = std::fs::read_to_string(&cfg.sts.master_key_file)?;
        let master = hex::decode(hexkey.trim())?;
        if master.len() < 32 {
            anyhow::bail!("STS master key must be at least 32 bytes");
        }
        let mut algs = Vec::new();
        for a in &cfg.sts.jwt_algorithms {
            algs.push(crate::trust::parse_alg(a)?);
        }
        if algs.is_empty() {
            anyhow::bail!("sts.jwt_algorithms must not be empty");
        }
        let static_key = match &cfg.sts.jwt_public_key {
            Some(p) => Some(crate::jws::TrustedKey::load(p).map_err(|e| anyhow::anyhow!("{e}"))?),
            None => None,
        };
        let verifier = Arc::new(JwtVerifier::new(&cfg.sts.jwt_issuer, &cfg.sts.jwt_audience, algs, static_key, cfg.sts.jwks.clone())?);
        let revocations = Arc::new(Revocations::new(cfg.sts.revoked_subjects_file.clone(), cfg.revocation.clone())?);
        Self::new(master, verifier, revocations, cfg)
    }

    pub fn new(master: Vec<u8>, verifier: Arc<JwtVerifier>, revocations: Arc<Revocations>, cfg: &Config) -> anyhow::Result<Sts> {
        let identities = cfg.identity.iter().map(|m| (m.subject.clone(), m.clone())).collect();
        Ok(Sts {
            master,
            verifier,
            revocations,
            identities,
            default_secs: cfg.sts.default_session_secs,
            max_secs: cfg.sts.max_session_secs,
            issuer: cfg.sts.jwt_issuer.clone(),
            audience: cfg.sts.jwt_audience.clone(),
        })
    }

    /// Starts JWKS / revocation-feed loading and background refresh.
    pub fn start_background(&self) -> anyhow::Result<()> {
        crate::trust::start(self.verifier.clone(), self.revocations.clone())
    }

    fn mac(&self, label: &[u8], data: &[u8]) -> Vec<u8> {
        let mut m = HmacSha256::new_from_slice(&self.master).expect("hmac key");
        m.update(label);
        m.update(data);
        m.finalize().into_bytes().to_vec()
    }

    pub fn is_subject_revoked(&self, sub: &str) -> bool {
        self.revocations.is_subject_revoked(sub)
    }

    fn is_hash_revoked(&self, h: &[u8; 8]) -> bool {
        self.revocations.is_hash_revoked(h)
    }

    /// Mints stateless session credentials for an already-authorized identity.
    #[cfg(test)]
    pub fn mint(&self, sub: &str, uid: u32, gid: u32, secs: u64) -> SessionCredentials {
        self.mint_with_policy(sub, uid, gid, secs, None).expect("unrestricted mint")
    }

    /// Mints a session; a restricted policy is sealed into an OFSTOK2 token.
    pub fn mint_with_policy(&self, sub: &str, uid: u32, gid: u32, secs: u64, pol: Option<&SessionPolicy>) -> Result<SessionCredentials, StsError> {
        assert!(uid != 0 && gid != 0, "refusing to mint a root session");
        let pol_bytes = match pol {
            Some(p) if p.is_restricted() || !p.act.is_empty() => {
                let j = serde_json::to_vec(p).map_err(|e| StsError::InvalidParameter(e.to_string()))?;
                if j.len() > MAX_POLICY_BYTES {
                    return Err(StsError::InvalidParameter("session policy too large".into()));
                }
                Some(j)
            }
            _ => None,
        };
        let exp = now() + secs;
        let mut payload = [0u8; PAYLOAD_LEN];
        payload[0..4].copy_from_slice(&uid.to_le_bytes());
        payload[4..8].copy_from_slice(&gid.to_le_bytes());
        payload[8..16].copy_from_slice(&exp.to_le_bytes());
        payload[16..24].copy_from_slice(&subject_hash(sub));
        rand::rngs::OsRng.fill_bytes(&mut payload[25..32]);
        payload[24] = if pol_bytes.is_some() { FLAG_RESTRICTED } else { 0 };
        let mac = self.mac(b"akid", &payload);
        let mut raw = payload.to_vec();
        raw.extend_from_slice(&mac[..MAC_LEN]);
        let akid = format!("{AKID_PREFIX}{}", B64.encode(raw));
        let session_token = match &pol_bytes {
            None => self.token_for(&akid),
            Some(j) => self.token_v2_for(&akid, j),
        };
        Ok(SessionCredentials { secret_access_key: self.secret_for(&akid), session_token, access_key_id: akid, expiration: exp })
    }

    pub fn secret_for(&self, akid: &str) -> String {
        B64.encode(self.mac(b"secret", akid.as_bytes()))
    }

    pub fn token_for(&self, akid: &str) -> String {
        format!("{TOKEN_V1}{}", B64.encode(self.mac(b"token", akid.as_bytes())))
    }

    fn token_v2_mac(&self, akid: &str, pol: &[u8]) -> Vec<u8> {
        let mut d = Vec::with_capacity(akid.len() + 1 + pol.len());
        d.extend_from_slice(akid.as_bytes());
        d.push(0);
        d.extend_from_slice(pol);
        self.mac(b"token2", &d)
    }

    fn token_v2_for(&self, akid: &str, pol: &[u8]) -> String {
        format!("{TOKEN_V2}{}.{}", B64.encode(pol), B64.encode(self.token_v2_mac(akid, pol)))
    }

    /// Verifies an AccessKeyId and returns the identity it carries.
    pub fn verify_akid(&self, akid: &str) -> Result<Identity, SessionError> {
        let body = akid.strip_prefix(AKID_PREFIX).ok_or(SessionError::Malformed)?;
        let raw = B64.decode(body).map_err(|_| SessionError::Malformed)?;
        if raw.len() != PAYLOAD_LEN + MAC_LEN {
            return Err(SessionError::Malformed);
        }
        let (payload, mac) = raw.split_at(PAYLOAD_LEN);
        if !ct_eq(&self.mac(b"akid", payload)[..MAC_LEN], mac) {
            return Err(SessionError::BadMac);
        }
        let uid = u32::from_le_bytes(payload[0..4].try_into().unwrap());
        let gid = u32::from_le_bytes(payload[4..8].try_into().unwrap());
        let expires = u64::from_le_bytes(payload[8..16].try_into().unwrap());
        let mut subject_hash = [0u8; 8];
        subject_hash.copy_from_slice(&payload[16..24]);
        let restricted = payload[24] & FLAG_RESTRICTED != 0;
        if uid == 0 || gid == 0 || payload[24] & !FLAG_RESTRICTED != 0 {
            return Err(SessionError::Malformed);
        }
        if now() >= expires {
            return Err(SessionError::Expired);
        }
        if self.is_hash_revoked(&subject_hash) {
            return Err(SessionError::Revoked);
        }
        Ok(Identity { uid, gid, expires, subject_hash, restricted })
    }

    #[cfg(test)]
    pub fn verify_session_token(&self, akid: &str, token: &str) -> bool {
        match self.verify_akid(akid) {
            Ok(id) => self.session_policy(&id, akid, token).is_ok(),
            Err(_) => false,
        }
    }

    /// Checks the session token for a verified akid.  Returns the sealed
    /// policy for delegated sessions (None = unrestricted), after checking
    /// every actor in its act chain against the revocation list.
    pub fn session_policy(&self, id: &Identity, akid: &str, token: &str) -> Result<Option<SessionPolicy>, SessionError> {
        if !id.restricted {
            return if ct_eq(self.token_for(akid).as_bytes(), token.as_bytes()) { Ok(None) } else { Err(SessionError::BadMac) };
        }
        let rest = token.strip_prefix(TOKEN_V2).ok_or(SessionError::Malformed)?;
        let (pb, mb) = rest.split_once('.').ok_or(SessionError::Malformed)?;
        let pol = B64.decode(pb).map_err(|_| SessionError::Malformed)?;
        let mac = B64.decode(mb).map_err(|_| SessionError::Malformed)?;
        if pol.len() > MAX_POLICY_BYTES || !ct_eq(&self.token_v2_mac(akid, &pol), &mac) {
            return Err(SessionError::BadMac);
        }
        let p: SessionPolicy = serde_json::from_slice(&pol).map_err(|_| SessionError::Malformed)?;
        if subject_hash(&p.sub) != id.subject_hash {
            return Err(SessionError::Malformed);
        }
        if p.act.iter().any(|a| self.is_hash_revoked(&subject_hash(a))) {
            return Err(SessionError::Revoked);
        }
        Ok(Some(p))
    }

    /// AssumeRoleWithWebIdentity: JWT -> session credentials.
    pub fn assume_role_with_web_identity(&self, params: &HashMap<String, String>) -> Result<(SessionCredentials, String), StsError> {
        let jwt = params
            .get("WebIdentityToken")
            .ok_or_else(|| StsError::InvalidParameter("WebIdentityToken is required".into()))?;
        let claims = self.verifier.verify(jwt).map_err(|e| match e {
            VerifyErr::Expired => StsError::ExpiredToken,
            VerifyErr::Invalid(m) => StsError::InvalidIdentityToken(m),
        })?;
        let sub = claims.get("sub").and_then(|s| s.as_str()).unwrap_or("").to_owned();
        if sub.is_empty() {
            return Err(StsError::InvalidIdentityToken("empty sub".into()));
        }
        let act = policy::act_chain(&claims).map_err(StsError::InvalidIdentityToken)?;
        let scopes = policy::scopes(&claims).map_err(StsError::InvalidIdentityToken)?;
        if !act.is_empty() && scopes.is_none() {
            return Err(StsError::AccessDenied("delegated (act) tokens must carry ofs_scope/scope".into()));
        }
        if self.is_subject_revoked(&sub) {
            return Err(StsError::AccessDenied("subject is revoked".into()));
        }
        if let Some(a) = act.iter().find(|a| self.is_subject_revoked(a)) {
            warn!(sub = %sub, act = %a, "sts: delegated actor is revoked");
            return Err(StsError::AccessDenied("actor is revoked".into()));
        }
        let map = self
            .identities
            .get(&sub)
            .ok_or_else(|| StsError::AccessDenied("subject has no OrangeFS identity mapping".into()))?;
        if map.uid == 0 || map.gid == 0 {
            return Err(StsError::AccessDenied("root identities are never issued".into()));
        }
        let secs = match params.get("DurationSeconds") {
            Some(d) => d
                .parse::<u64>()
                .map_err(|_| StsError::InvalidParameter("DurationSeconds".into()))?,
            None => self.default_secs,
        };
        if secs < 900 {
            return Err(StsError::InvalidParameter("DurationSeconds must be >= 900".into()));
        }
        let secs = secs.min(self.max_secs);
        let pol = SessionPolicy { sub: sub.clone(), act, scopes };
        let c = self.mint_with_policy(&sub, map.uid, map.gid, secs, Some(&pol))?;
        info!(
            sub = %sub,
            act = %pol.actor(),
            scopes = pol.scopes.as_ref().map(|s| s.len() as i64).unwrap_or(-1),
            "sts: session issued"
        );
        Ok((c, sub))
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    pub fn audience(&self) -> &str {
        &self.audience
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn iso8601(t: u64) -> String {
    let dt = time::OffsetDateTime::from_unix_timestamp(t as i64).unwrap();
    dt.format(&time::format_description::well_known::Rfc3339).unwrap()
}

pub fn request_id() -> String {
    let mut b = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut b);
    hex::encode(b)
}

/// Builds the STS XML response (status, body).
pub fn sts_response(sts: &Sts, params: &HashMap<String, String>) -> (u16, String) {
    let rid = request_id();
    let action = params.get("Action").map(String::as_str).unwrap_or("");
    if action != "AssumeRoleWithWebIdentity" {
        return error_xml(400, "InvalidAction", &format!("unsupported STS action {action:?}"), &rid);
    }
    match sts.assume_role_with_web_identity(params) {
        Ok((c, sub)) => {
            let role = params.get("RoleArn").cloned().unwrap_or_default();
            let session = params.get("RoleSessionName").cloned().unwrap_or_else(|| "ofs-s3".into());
            let aud = sts.audience().to_owned();
            let body = format!(
                concat!(
                    "<AssumeRoleWithWebIdentityResponse xmlns=\"https://sts.amazonaws.com/doc/2011-06-15/\">",
                    "<AssumeRoleWithWebIdentityResult>",
                    "<Credentials><AccessKeyId>{}</AccessKeyId><SecretAccessKey>{}</SecretAccessKey>",
                    "<SessionToken>{}</SessionToken><Expiration>{}</Expiration></Credentials>",
                    "<SubjectFromWebIdentityToken>{}</SubjectFromWebIdentityToken>",
                    "<AssumedRoleUser><Arn>{}/{}</Arn><AssumedRoleId>ofs:{}</AssumedRoleId></AssumedRoleUser>",
                    "<Audience>{}</Audience><Provider>{}</Provider>",
                    "</AssumeRoleWithWebIdentityResult>",
                    "<ResponseMetadata><RequestId>{}</RequestId></ResponseMetadata>",
                    "</AssumeRoleWithWebIdentityResponse>"
                ),
                c.access_key_id,
                c.secret_access_key,
                c.session_token,
                iso8601(c.expiration),
                xml_escape(&sub),
                xml_escape(&role),
                xml_escape(&session),
                xml_escape(&session),
                xml_escape(&aud),
                xml_escape(sts.issuer()),
                rid
            );
            (200, body)
        }
        Err(StsError::ExpiredToken) => error_xml(400, "ExpiredTokenException", "the web identity token has expired", &rid),
        Err(StsError::InvalidIdentityToken(m)) => error_xml(400, "InvalidIdentityToken", &m, &rid),
        Err(StsError::AccessDenied(m)) => error_xml(403, "AccessDenied", &m, &rid),
        Err(StsError::InvalidParameter(m)) => error_xml(400, "InvalidParameterValue", &m, &rid),
    }
}

fn error_xml(status: u16, code: &str, msg: &str, rid: &str) -> (u16, String) {
    (
        status,
        format!(
            "<ErrorResponse xmlns=\"https://sts.amazonaws.com/doc/2011-06-15/\"><Error><Type>Sender</Type><Code>{}</Code><Message>{}</Message></Error><RequestId>{}</RequestId></ErrorResponse>",
            code,
            xml_escape(msg),
            rid
        ),
    )
}

// ---------------------------------------------------------------------
// s3s integration: fail-closed authentication + session-token binding
// ---------------------------------------------------------------------

pub struct GatewayAuth(pub std::sync::Arc<Sts>);

#[async_trait::async_trait]
impl s3s::auth::S3Auth for GatewayAuth {
    async fn get_secret_key(&self, access_key: &str) -> s3s::S3Result<s3s::auth::SecretKey> {
        match self.0.verify_akid(access_key) {
            Ok(_) => Ok(s3s::auth::SecretKey::from(self.0.secret_for(access_key))),
            Err(SessionError::Expired) => Err(s3s::s3_error!(ExpiredToken, "session expired")),
            Err(SessionError::Revoked) => Err(s3s::s3_error!(AccessDenied, "session revoked")),
            Err(_) => Err(s3s::s3_error!(InvalidAccessKeyId)),
        }
    }
}

pub struct GatewayAccess(pub std::sync::Arc<Sts>);

/// What an S3 request needs from a restricted session policy.
pub fn request_need(op: &str, path: &s3s::path::S3Path, query: Option<&str>) -> Need {
    let (bucket, key) = match path {
        s3s::path::S3Path::Root => (None, None),
        s3s::path::S3Path::Bucket { bucket } => (Some(&**bucket), None),
        s3s::path::S3Path::Object { bucket, key } => (Some(&**bucket), Some(&**key)),
    };
    let prefix = query.and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "prefix")
            .map(|(_, v)| v.into_owned())
    });
    policy::need_for(op, bucket, key, prefix.as_deref())
}


/// Source bucket and key of a copy, from the raw `x-amz-copy-source`
/// header, decoded exactly as the CopyObject handler decodes it (s3s
/// percent-decodes the whole value, so `%2F` is a key separator and
/// `%2E%2E` is `..`).  None when the header is missing, malformed, or an
/// access point / Outposts ARN, which the handler does not support.
pub fn copy_source_of(headers: &http::HeaderMap) -> Option<(String, String)> {
    let raw = headers.get("x-amz-copy-source")?.to_str().ok()?;
    match s3s::dto::CopySource::parse(raw).ok()? {
        s3s::dto::CopySource::Bucket { bucket, key, .. } => Some((bucket.to_string(), key.to_string())),
        _ => None,
    }
}

#[async_trait::async_trait]
impl s3s::access::S3Access for GatewayAccess {
    async fn check(&self, cx: &mut s3s::access::S3AccessContext<'_>) -> s3s::S3Result<()> {
        // Fail closed: no valid SigV4 signature -> no access, for every op.
        let Some(creds) = cx.credentials() else {
            return Err(s3s::s3_error!(AccessDenied, "authentication required"));
        };
        let akid = creds.access_key.clone();
        // Re-verify (expiry / revocation may have changed mid-request).
        let id = match self.0.verify_akid(&akid) {
            Ok(id) => id,
            Err(e) => {
                return Err(match e {
                    SessionError::Expired => s3s::s3_error!(ExpiredToken),
                    _ => s3s::s3_error!(AccessDenied, "invalid session"),
                })
            }
        };
        // The session token must accompany the key (header or presigned query).
        let token = cx
            .headers()
            .get("x-amz-security-token")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .or_else(|| {
                cx.uri().query().and_then(|q| {
                    url::form_urlencoded::parse(q.as_bytes())
                        .find(|(k, _)| k == "X-Amz-Security-Token")
                        .map(|(_, v)| v.into_owned())
                })
            });
        let Some(token) = token else {
            return Err(s3s::s3_error!(InvalidToken, "missing or invalid session token"));
        };
        let pol = match self.0.session_policy(&id, &akid, &token) {
            Ok(p) => p,
            Err(SessionError::Revoked) => return Err(s3s::s3_error!(AccessDenied, "delegated actor revoked")),
            Err(_) => return Err(s3s::s3_error!(InvalidToken, "missing or invalid session token")),
        };
        let Some(pol) = pol else { return Ok(()) };
        let op = cx.s3_op().name();
        // CopyObject reads one object and writes another: a restricted
        // session needs read on the source (named in x-amz-copy-source)
        // and write on the destination (the request path).  UploadPartCopy
        // is the same read of a source plus a write of a part, so it
        // follows the same rule.
        let need = if op == "CopyObject" || op == "UploadPartCopy" {
            match (cx.s3_path(), copy_source_of(cx.headers())) {
                (s3s::path::S3Path::Object { bucket, key }, Some((sb, sk))) => Need::Copy {
                    src_bucket: sb,
                    src_key: sk,
                    dst_bucket: bucket.to_string(),
                    dst_key: key.to_string(),
                },
                _ => Need::Unknown,
            }
        } else {
            request_need(op, cx.s3_path(), cx.uri().query())
        };
        let (bucket, key) = match cx.s3_path() {
            s3s::path::S3Path::Root => ("", ""),
            s3s::path::S3Path::Bucket { bucket } => (&**bucket, ""),
            s3s::path::S3Path::Object { bucket, key } => (&**bucket, &**key),
        };
        if pol.allows(&need) {
            info!(sub = %pol.sub, act = %pol.actor(), op, bucket, key, "delegated request allowed");
            Ok(())
        } else {
            warn!(sub = %pol.sub, act = %pol.actor(), op, bucket, key, "delegated request denied by session policy");
            Err(s3s::s3_error!(AccessDenied, "outside the delegated session scope"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::*;
    use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
    use std::path::PathBuf;

    // Deterministic throwaway Ed25519 key for these unit tests only.
    const SEED: [u8; 32] = [42u8; 32];
    fn pkcs8_der() -> Vec<u8> {
        let mut d = vec![0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20];
        d.extend_from_slice(&SEED);
        d
    }

    fn cfg(rev: Option<PathBuf>) -> Config {
        Config {
            listen: "127.0.0.1:0".into(),
            region: "us-east-1".into(),
            orangefs: OrangeFsConfig {
                root: "/".into(),
                client_key: None,
                issuer_host: None,
                credential_ttl_secs: 3600,
                blocking_threads: 4,
                io_chunk_bytes: 1 << 20,
            },
            sts: StsConfig {
                master_key_file: "/dev/null".into(),
                jwt_issuer: "https://issuer.example.org".into(),
                jwt_audience: "ofs-s3".into(),
                jwt_public_key: Some("/dev/null".into()),
                jwks: None,
                jwt_algorithms: vec!["EdDSA".into()],
                revoked_subjects_file: rev,
                default_session_secs: 3600,
                max_session_secs: 3600,
            },
            identity: vec![
                IdentityMap { subject: "agent-a".into(), uid: 2001, gid: 2001 },
                IdentityMap { subject: "agent-root".into(), uid: 0, gid: 0 },
                IdentityMap { subject: "human@org".into(), uid: 2005, gid: 2005 },
            ],
            tls: None,
            revocation: None,
            encryption: None,
        }
    }

    fn sts_with(rev: Option<PathBuf>) -> (Sts, EncodingKey) {
        let enc = EncodingKey::from_ed_der(&pkcs8_der());
        let jwk = serde_json::json!({"kty": "OKP", "crv": "Ed25519", "x": B64.encode(ed_pub_from_priv())});
        let key = crate::jws::TrustedKey::from_bytes("test", &serde_json::to_vec(&jwk).unwrap()).unwrap();
        let c = cfg(rev.clone());
        let v = Arc::new(JwtVerifier::new(&c.sts.jwt_issuer, &c.sts.jwt_audience, vec![Algorithm::EdDSA], Some(key), None).unwrap());
        let r = Arc::new(Revocations::new(rev, None).unwrap());
        let s = Sts::new(vec![7u8; 32], v, r, &c).unwrap();
        (s, enc)
    }

    fn ed_pub_from_priv() -> Vec<u8> {
        ed25519_dalek::SigningKey::from_bytes(&SEED).verifying_key().to_bytes().to_vec()
    }

    fn jwt(enc: &EncodingKey, sub: &str, exp: u64, aud: &str, iss: &str) -> String {
        let claims = serde_json::json!({"sub": sub, "exp": exp, "iat": now(), "aud": aud, "iss": iss});
        encode(&Header::new(Algorithm::EdDSA), &claims, enc).unwrap()
    }

    fn params(tok: &str) -> HashMap<String, String> {
        [("Action", "AssumeRoleWithWebIdentity"), ("WebIdentityToken", tok)]
            .into_iter()
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
            .collect()
    }

    #[test]
    fn mint_verify_roundtrip_and_tamper() {
        let (s, _) = sts_with(None);
        let c = s.mint("agent-a", 2001, 2001, 900);
        let id = s.verify_akid(&c.access_key_id).unwrap();
        assert_eq!((id.uid, id.gid), (2001, 2001));
        assert_eq!(s.secret_for(&c.access_key_id), c.secret_access_key);
        assert!(s.verify_session_token(&c.access_key_id, &c.session_token));
        assert!(!s.verify_session_token(&c.access_key_id, "OFSTOK1.bogus"));
        // flip one character in the akid -> MAC failure
        let mut bad = c.access_key_id.clone().into_bytes();
        let i = bad.len() - 30;
        bad[i] = if bad[i] == b'A' { b'B' } else { b'A' };
        assert!(s.verify_akid(std::str::from_utf8(&bad).unwrap()).is_err());
        // another gateway with the same master key verifies it (stateless)
        let (s2, _) = sts_with(None);
        assert!(s2.verify_akid(&c.access_key_id).is_ok());
        // a gateway with a different master key does not
        let mut other = sts_with(None).0;
        other.master = vec![9u8; 32];
        assert_eq!(other.verify_akid(&c.access_key_id), Err(SessionError::BadMac));
    }

    #[test]
    fn jwt_valid_expired_wrong_aud_and_unmapped() {
        let (s, enc) = sts_with(None);
        let iss = "https://issuer.example.org";
        let ok = jwt(&enc, "agent-a", now() + 300, "ofs-s3", iss);
        let (c, sub) = s.assume_role_with_web_identity(&params(&ok)).unwrap();
        assert_eq!(sub, "agent-a");
        assert_eq!(s.verify_akid(&c.access_key_id).unwrap().uid, 2001);

        let expired = jwt(&enc, "agent-a", now() - 600, "ofs-s3", iss);
        assert!(matches!(s.assume_role_with_web_identity(&params(&expired)), Err(StsError::ExpiredToken)));
        let wrong_aud = jwt(&enc, "agent-a", now() + 300, "other", iss);
        assert!(matches!(s.assume_role_with_web_identity(&params(&wrong_aud)), Err(StsError::InvalidIdentityToken(_))));
        let wrong_iss = jwt(&enc, "agent-a", now() + 300, "ofs-s3", "https://evil.example");
        assert!(matches!(s.assume_role_with_web_identity(&params(&wrong_iss)), Err(StsError::InvalidIdentityToken(_))));
        let unmapped = jwt(&enc, "nobody", now() + 300, "ofs-s3", iss);
        assert!(matches!(s.assume_role_with_web_identity(&params(&unmapped)), Err(StsError::AccessDenied(_))));
        let root = jwt(&enc, "agent-root", now() + 300, "ofs-s3", iss);
        assert!(matches!(s.assume_role_with_web_identity(&params(&root)), Err(StsError::AccessDenied(_))));
        // unsigned (alg none) token is rejected
        let none = format!("{}.{}.", B64.encode(br#"{"alg":"none","typ":"JWT"}"#), B64.encode(format!(r#"{{"sub":"agent-a","exp":{},"aud":"ofs-s3","iss":"{}"}}"#, now() + 300, iss)));
        assert!(s.assume_role_with_web_identity(&params(&none)).is_err());
    }

    #[test]
    fn revocation_applies_to_sts_and_live_sessions() {
        let dir = std::env::temp_dir().join(format!("ofs-s3-sts-test-{}", request_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rev = dir.join("revoked");
        let (s, enc) = sts_with(Some(rev.clone()));
        let tok = jwt(&enc, "agent-a", now() + 300, "ofs-s3", "https://issuer.example.org");
        let (c, _) = s.assume_role_with_web_identity(&params(&tok)).unwrap();
        assert!(s.verify_akid(&c.access_key_id).is_ok());
        std::fs::write(&rev, "agent-a\n").unwrap();
        assert_eq!(s.verify_akid(&c.access_key_id), Err(SessionError::Revoked));
        assert!(matches!(s.assume_role_with_web_identity(&params(&tok)), Err(StsError::AccessDenied(_))));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn expired_session_rejected() {
        let (s, _) = sts_with(None);
        let mut c = s.mint("agent-a", 2001, 2001, 0);
        assert_eq!(s.verify_akid(&c.access_key_id), Err(SessionError::Expired));
        c.access_key_id.push('x');
        assert!(s.verify_akid(&c.access_key_id).is_err());
    }

    #[test]
    fn config_refuses_root_mapping() {
        let c = cfg(None);
        assert!(c.validate().is_err());
    }

    fn jwt_claims(enc: &EncodingKey, extra: serde_json::Value) -> String {
        let mut claims = serde_json::json!({"sub": "human@org", "exp": now() + 300, "iat": now(), "aud": "ofs-s3", "iss": "https://issuer.example.org"});
        for (k, v) in extra.as_object().unwrap() {
            claims[k] = v.clone();
        }
        encode(&Header::new(Algorithm::EdDSA), &claims, enc).unwrap()
    }

    #[test]
    fn delegated_session_policy_is_sealed_and_revocable() {
        let dir = std::env::temp_dir().join(format!("ofs-s3-sts-act-{}", request_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rev = dir.join("revoked");
        let (s, enc) = sts_with(Some(rev.clone()));
        let tok = jwt_claims(&enc, serde_json::json!({"act": {"sub": "agent:runner-7"}, "ofs_scope": ["read:b/inputs/*", "write:b/outputs/run-42/*"]}));
        let (c, _) = s.assume_role_with_web_identity(&params(&tok)).unwrap();
        assert!(c.session_token.starts_with(TOKEN_V2));
        let id = s.verify_akid(&c.access_key_id).unwrap();
        assert!(id.restricted && id.uid == 2005);
        let p = s.session_policy(&id, &c.access_key_id, &c.session_token).unwrap().unwrap();
        assert_eq!(p.act, vec!["agent:runner-7"]);
        assert!(p.allows(&Need::Object { verb: policy::Verb::Read, bucket: "b".into(), key: "inputs/a".into() }));
        assert!(!p.allows(&Need::Object { verb: policy::Verb::Write, bucket: "b".into(), key: "inputs/a".into() }));
        // tampered policy (widened scope) fails the token MAC
        let mut wide = p.clone();
        wide.scopes = None;
        let forged = format!("{TOKEN_V2}{}.{}", B64.encode(serde_json::to_vec(&wide).unwrap()), c.session_token.rsplit('.').next().unwrap());
        assert_eq!(s.session_policy(&id, &c.access_key_id, &forged), Err(SessionError::BadMac));
        // restricted akid with the unrestricted (v1) token form is refused
        assert!(s.session_policy(&id, &c.access_key_id, &s.token_for(&c.access_key_id)).is_err());
        // revoking the agent kills the agent session but not the human
        let (human, _) = s.assume_role_with_web_identity(&params(&jwt_claims(&enc, serde_json::json!({})))).unwrap();
        std::fs::write(&rev, "agent:runner-7\n").unwrap();
        assert_eq!(s.session_policy(&id, &c.access_key_id, &c.session_token), Err(SessionError::Revoked));
        assert!(matches!(s.assume_role_with_web_identity(&params(&tok)), Err(StsError::AccessDenied(_))));
        assert!(s.verify_session_token(&human.access_key_id, &human.session_token));
        // act without any scope is refused; malformed scopes rejected
        let noscope = jwt_claims(&enc, serde_json::json!({"act": {"sub": "agent:x"}}));
        assert!(matches!(s.assume_role_with_web_identity(&params(&noscope)), Err(StsError::AccessDenied(_))));
        let bad = jwt_claims(&enc, serde_json::json!({"ofs_scope": ["read:*/x"]}));
        assert!(matches!(s.assume_role_with_web_identity(&params(&bad)), Err(StsError::InvalidIdentityToken(_))));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
