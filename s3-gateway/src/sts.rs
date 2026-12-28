//! Gateway-hosted STS (AssumeRoleWithWebIdentity) and SigV4 session auth.
//!
//! Flow: a client presents a JWT from a trusted federated issuer (for
//! example a TrustEdge cloud_wif token).  The gateway verifies signature,
//! iss, aud, exp and sub, checks the local revoked-subjects list, maps the
//! subject to a non-root OrangeFS uid/gid, and mints short-lived SigV4
//! session credentials.
//!
//! The credentials are STATELESS: the AccessKeyId carries the session
//! claims (uid, gid, expiry, subject hash, nonce) plus an HMAC under the
//! gateway master key; the secret key and session token are HMACs of the
//! AccessKeyId.  Any gateway holding the same master key can verify any
//! session, so gateways can run active-active with no shared session store.
use crate::config::{Config, IdentityMap};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use hmac::{Hmac, Mac};
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;

const AKID_PREFIX: &str = "OFS1";
const PAYLOAD_LEN: usize = 32;
const MAC_LEN: usize = 16;

/// The OrangeFS identity an authenticated S3 request runs as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub uid: u32,
    pub gid: u32,
    pub expires: u64,
    pub subject_hash: [u8; 8],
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

#[derive(Debug, Deserialize)]
struct Claims {
    sub: String,
    #[allow(dead_code)]
    exp: u64,
}

struct RevState {
    path: Option<PathBuf>,
    mtime: Option<SystemTime>,
    subjects: HashSet<String>,
    hashes: HashSet<[u8; 8]>,
}

pub struct Sts {
    master: Vec<u8>,
    key: DecodingKey,
    validation: Validation,
    identities: HashMap<String, IdentityMap>,
    default_secs: u64,
    max_secs: u64,
    revoked: Mutex<RevState>,
    issuer: String,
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
        let pem = std::fs::read(&cfg.sts.jwt_public_key)?;
        let mut algs = Vec::new();
        for a in &cfg.sts.jwt_algorithms {
            algs.push(match a.as_str() {
                "EdDSA" => Algorithm::EdDSA,
                "RS256" => Algorithm::RS256,
                other => anyhow::bail!("unsupported jwt algorithm {other}"),
            });
        }
        let key = if algs.contains(&Algorithm::EdDSA) {
            DecodingKey::from_ed_pem(&pem)?
        } else {
            DecodingKey::from_rsa_pem(&pem)?
        };
        Self::new(master, key, algs, cfg)
    }

    pub fn new(master: Vec<u8>, key: DecodingKey, algs: Vec<Algorithm>, cfg: &Config) -> anyhow::Result<Sts> {
        let mut v = Validation::new(algs[0]);
        v.algorithms = algs;
        v.set_issuer(&[cfg.sts.jwt_issuer.as_str()]);
        v.set_audience(&[cfg.sts.jwt_audience.as_str()]);
        v.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        v.leeway = 30;
        v.validate_exp = true;
        v.validate_nbf = true;
        let identities = cfg.identity.iter().map(|m| (m.subject.clone(), m.clone())).collect();
        Ok(Sts {
            master,
            key,
            validation: v,
            identities,
            default_secs: cfg.sts.default_session_secs,
            max_secs: cfg.sts.max_session_secs,
            revoked: Mutex::new(RevState {
                path: cfg.sts.revoked_subjects_file.clone(),
                mtime: None,
                subjects: HashSet::new(),
                hashes: HashSet::new(),
            }),
            issuer: cfg.sts.jwt_issuer.clone(),
        })
    }

    fn mac(&self, label: &[u8], data: &[u8]) -> Vec<u8> {
        let mut m = HmacSha256::new_from_slice(&self.master).expect("hmac key");
        m.update(label);
        m.update(data);
        m.finalize().into_bytes().to_vec()
    }

    /// Re-reads the revoked-subjects file if it changed.
    fn refresh_revoked(&self) {
        let mut st = self.revoked.lock().unwrap();
        let Some(path) = st.path.clone() else { return };
        let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        if mtime.is_some() && mtime == st.mtime {
            return;
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let subs: HashSet<String> = text
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .map(str::to_owned)
                    .collect();
                st.hashes = subs.iter().map(|s| subject_hash(s)).collect();
                st.subjects = subs;
                st.mtime = mtime;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                st.subjects.clear();
                st.hashes.clear();
                st.mtime = None;
            }
            Err(e) => tracing::warn!("cannot read revoked-subjects file, keeping previous list: {e}"),
        }
    }

    pub fn is_subject_revoked(&self, sub: &str) -> bool {
        self.refresh_revoked();
        self.revoked.lock().unwrap().subjects.contains(sub)
    }

    fn is_hash_revoked(&self, h: &[u8; 8]) -> bool {
        self.refresh_revoked();
        self.revoked.lock().unwrap().hashes.contains(h)
    }

    /// Mints stateless session credentials for an already-authorized identity.
    pub fn mint(&self, sub: &str, uid: u32, gid: u32, secs: u64) -> SessionCredentials {
        assert!(uid != 0 && gid != 0, "refusing to mint a root session");
        let exp = now() + secs;
        let mut payload = [0u8; PAYLOAD_LEN];
        payload[0..4].copy_from_slice(&uid.to_le_bytes());
        payload[4..8].copy_from_slice(&gid.to_le_bytes());
        payload[8..16].copy_from_slice(&exp.to_le_bytes());
        payload[16..24].copy_from_slice(&subject_hash(sub));
        rand::rngs::OsRng.fill_bytes(&mut payload[24..32]);
        let mac = self.mac(b"akid", &payload);
        let mut raw = payload.to_vec();
        raw.extend_from_slice(&mac[..MAC_LEN]);
        let akid = format!("{AKID_PREFIX}{}", B64.encode(raw));
        SessionCredentials {
            secret_access_key: self.secret_for(&akid),
            session_token: self.token_for(&akid),
            access_key_id: akid,
            expiration: exp,
        }
    }

    pub fn secret_for(&self, akid: &str) -> String {
        B64.encode(self.mac(b"secret", akid.as_bytes()))
    }

    pub fn token_for(&self, akid: &str) -> String {
        format!("OFSTOK1.{}", B64.encode(self.mac(b"token", akid.as_bytes())))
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
        if uid == 0 || gid == 0 {
            return Err(SessionError::Malformed);
        }
        if now() >= expires {
            return Err(SessionError::Expired);
        }
        if self.is_hash_revoked(&subject_hash) {
            return Err(SessionError::Revoked);
        }
        Ok(Identity { uid, gid, expires, subject_hash })
    }

    pub fn verify_session_token(&self, akid: &str, token: &str) -> bool {
        ct_eq(self.token_for(akid).as_bytes(), token.as_bytes())
    }

    /// AssumeRoleWithWebIdentity: JWT -> session credentials.
    pub fn assume_role_with_web_identity(&self, params: &HashMap<String, String>) -> Result<(SessionCredentials, String), StsError> {
        let jwt = params
            .get("WebIdentityToken")
            .ok_or_else(|| StsError::InvalidParameter("WebIdentityToken is required".into()))?;
        let data = decode::<Claims>(jwt, &self.key, &self.validation).map_err(|e| match e.kind() {
            jsonwebtoken::errors::ErrorKind::ExpiredSignature => StsError::ExpiredToken,
            _ => StsError::InvalidIdentityToken(format!("token verification failed: {e}")),
        })?;
        let sub = data.claims.sub;
        if sub.is_empty() {
            return Err(StsError::InvalidIdentityToken("empty sub".into()));
        }
        if self.is_subject_revoked(&sub) {
            return Err(StsError::AccessDenied("subject is revoked".into()));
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
        Ok((self.mint(&sub, map.uid, map.gid, secs), sub))
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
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
            let aud = sts.validation.aud.as_ref().and_then(|a| a.iter().next().cloned()).unwrap_or_default();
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

#[async_trait::async_trait]
impl s3s::access::S3Access for GatewayAccess {
    async fn check(&self, cx: &mut s3s::access::S3AccessContext<'_>) -> s3s::S3Result<()> {
        // Fail closed: no valid SigV4 signature -> no access, for every op.
        let Some(creds) = cx.credentials() else {
            return Err(s3s::s3_error!(AccessDenied, "authentication required"));
        };
        let akid = creds.access_key.clone();
        // Re-verify (expiry / revocation may have changed mid-request).
        if let Err(e) = self.0.verify_akid(&akid) {
            return Err(match e {
                SessionError::Expired => s3s::s3_error!(ExpiredToken),
                _ => s3s::s3_error!(AccessDenied, "invalid session"),
            });
        }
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
        match token {
            Some(t) if self.0.verify_session_token(&akid, &t) => Ok(()),
            _ => Err(s3s::s3_error!(InvalidToken, "missing or invalid session token")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::*;
    use jsonwebtoken::{encode, EncodingKey, Header};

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
                jwt_public_key: "/dev/null".into(),
                jwt_algorithms: vec!["EdDSA".into()],
                revoked_subjects_file: rev,
                default_session_secs: 3600,
                max_session_secs: 3600,
            },
            identity: vec![
                IdentityMap { subject: "agent-a".into(), uid: 2001, gid: 2001 },
                IdentityMap { subject: "agent-root".into(), uid: 0, gid: 0 },
            ],
        }
    }

    fn sts_with(rev: Option<PathBuf>) -> (Sts, EncodingKey) {
        let enc = EncodingKey::from_ed_der(&pkcs8_der());
        let dec = DecodingKey::from_ed_der(&ed_pub_from_priv());
        let s = Sts::new(vec![7u8; 32], dec, vec![Algorithm::EdDSA], &cfg(rev)).unwrap();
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
}
