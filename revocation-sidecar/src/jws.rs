//! Fail-closed JWS verification for revoked-subjects feeds and SSF/CAEP SETs.
//!
//! Only EdDSA (Ed25519), ES256 and RS256 are accepted. The header algorithm
//! must match the family of the configured key, so algorithm confusion
//! (for example an HMAC "signature" keyed with a public key) is rejected.
//! Unsigned (`alg: none`), tampered, expired, not-yet-valid and
//! unknown-issuer tokens are rejected.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use jsonwebtoken::jwk::Jwk;
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde_json::Value;
use std::fmt;
use std::path::Path;

pub const FEED_TYP: &str = "trustedge-revoked-subjects+jwt";
pub const CAEP_SESSION_REVOKED: &str =
    "https://schemas.openid.net/secevent/caep/event-type/session-revoked";
pub const CAEP_CREDENTIAL_CHANGE: &str =
    "https://schemas.openid.net/secevent/caep/event-type/credential-change";

#[derive(Debug, Clone)]
pub struct VerifyError(pub String);

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for VerifyError {}

fn err<T>(m: impl Into<String>) -> Result<T, VerifyError> {
    Err(VerifyError(m.into()))
}

/// A trusted verification key loaded from a PEM or JWK file.
#[derive(Clone)]
pub struct TrustedKey {
    pub label: String,
    pub kid: Option<String>,
    pub alg: Algorithm,
    key: DecodingKey,
}

impl fmt::Debug for TrustedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TrustedKey({} {:?} kid={:?})", self.label, self.alg, self.kid)
    }
}

fn alg_for_jwk(jwk: &Jwk) -> Result<Algorithm, VerifyError> {
    use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve};
    match &jwk.algorithm {
        AlgorithmParameters::OctetKeyPair(okp) => {
            if okp.curve == EllipticCurve::Ed25519 {
                Ok(Algorithm::EdDSA)
            } else {
                err("unsupported OKP curve (only Ed25519)")
            }
        }
        AlgorithmParameters::EllipticCurve(ec) => {
            if ec.curve == EllipticCurve::P256 {
                Ok(Algorithm::ES256)
            } else {
                err("unsupported EC curve (only P-256 / ES256)")
            }
        }
        AlgorithmParameters::RSA(_) => Ok(Algorithm::RS256),
        AlgorithmParameters::OctetKey(_) => err("symmetric (oct) JWK keys are not accepted"),
    }
}

fn alg_for_pem(pem: &[u8]) -> Result<Algorithm, VerifyError> {
    let text = String::from_utf8_lossy(pem);
    if text.contains("BEGIN RSA PUBLIC KEY") {
        return Ok(Algorithm::RS256);
    }
    if !text.contains("BEGIN PUBLIC KEY") {
        if text.contains("PRIVATE KEY") {
            return err("trusted key file contains a private key; configure the public key only");
        }
        return err("trusted key file is not a PEM public key or JWK");
    }
    // SPKI: inspect the algorithm OID via openssl-free DER parsing of the base64 body.
    let b64: String = text
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");
    let der = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|_| VerifyError("invalid base64 in PEM public key".into()))?;
    // AlgorithmIdentifier OIDs
    let ed25519 = [0x06, 0x03, 0x2b, 0x65, 0x70];
    let rsa = [0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
    let ec = [0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
    let p256 = [0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
    let has = |needle: &[u8]| der.windows(needle.len()).any(|w| w == needle);
    if has(&ed25519) {
        Ok(Algorithm::EdDSA)
    } else if has(&rsa) {
        Ok(Algorithm::RS256)
    } else if has(&ec) && has(&p256) {
        Ok(Algorithm::ES256)
    } else {
        err("unsupported public key type (need Ed25519, ECDSA P-256 or RSA)")
    }
}

impl TrustedKey {
    pub fn from_bytes(label: &str, data: &[u8]) -> Result<TrustedKey, VerifyError> {
        let trimmed = String::from_utf8_lossy(data);
        let t = trimmed.trim_start();
        if t.starts_with('{') {
            let v: Value = serde_json::from_slice(data)
                .map_err(|e| VerifyError(format!("{label}: invalid JWK JSON: {e}")))?;
            // Accept a single JWK or a JWK set ({"keys":[...]} with one key).
            let jwks: Vec<Value> = if let Some(keys) = v.get("keys").and_then(|k| k.as_array()) {
                keys.clone()
            } else {
                vec![v]
            };
            if jwks.len() != 1 {
                return err(format!(
                    "{label}: JWK set must hold exactly one key here (got {}); list each key file separately",
                    jwks.len()
                ));
            }
            return Self::from_jwk_value(label, &jwks[0]);
        }
        let alg = alg_for_pem(data).map_err(|e| VerifyError(format!("{label}: {}", e.0)))?;
        let key = match alg {
            Algorithm::EdDSA => DecodingKey::from_ed_pem(data),
            Algorithm::ES256 => DecodingKey::from_ec_pem(data),
            Algorithm::RS256 => DecodingKey::from_rsa_pem(data),
            _ => unreachable!(),
        }
        .map_err(|e| VerifyError(format!("{label}: cannot load public key: {e}")))?;
        Ok(TrustedKey { label: label.into(), kid: None, alg, key })
    }

    fn from_jwk_value(label: &str, v: &Value) -> Result<TrustedKey, VerifyError> {
        if v.get("d").is_some() {
            return err(format!("{label}: JWK contains private key material; configure the public key only"));
        }
        let jwk: Jwk = serde_json::from_value(v.clone())
            .map_err(|e| VerifyError(format!("{label}: invalid JWK: {e}")))?;
        let alg = alg_for_jwk(&jwk).map_err(|e| VerifyError(format!("{label}: {}", e.0)))?;
        let key = DecodingKey::from_jwk(&jwk)
            .map_err(|e| VerifyError(format!("{label}: cannot load JWK: {e}")))?;
        let kid = v.get("kid").and_then(|k| k.as_str()).map(|s| s.to_string());
        Ok(TrustedKey { label: label.into(), kid, alg, key })
    }

    pub fn load(path: &Path) -> Result<TrustedKey, VerifyError> {
        let data = std::fs::read(path)
            .map_err(|e| VerifyError(format!("cannot read trusted key {}: {e}", path.display())))?;
        Self::from_bytes(&path.display().to_string(), &data)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// `/.well-known/revoked-subjects` response: `exp` required, typ checked when present.
    Feed,
    /// SSF/CAEP Security Event Token: `exp` optional (RFC 8417), `iat` required.
    Set,
}

#[derive(Debug, Clone)]
pub struct Verified {
    pub claims: Value,
    pub alg: Algorithm,
    pub key_label: String,
}

fn b64_json(part: &str) -> Result<Value, VerifyError> {
    let raw = URL_SAFE_NO_PAD
        .decode(part)
        .map_err(|_| VerifyError("token is not valid base64url".into()))?;
    serde_json::from_slice(&raw).map_err(|_| VerifyError("token part is not valid JSON".into()))
}

/// Verify a compact JWS against the trusted keys and return its claims.
pub fn verify_compact(
    token: &str,
    keys: &[TrustedKey],
    kind: TokenKind,
    expected_issuer: Option<&str>,
    now: u64,
    leeway: u64,
) -> Result<Verified, VerifyError> {
    let token = token.trim();
    if token.is_empty() {
        return err("empty token");
    }
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 || parts[2].is_empty() {
        return err("not a signed compact JWS (unsigned or malformed token rejected)");
    }
    let header_json = b64_json(parts[0])?;
    let alg_name = header_json.get("alg").and_then(|a| a.as_str()).unwrap_or("");
    let alg = match alg_name {
        "EdDSA" => Algorithm::EdDSA,
        "ES256" => Algorithm::ES256,
        "RS256" => Algorithm::RS256,
        other => return err(format!("unsupported or unsigned JWS alg '{other}'")),
    };
    if header_json.get("crit").is_some() {
        return err("JWS with 'crit' header rejected");
    }
    if kind == TokenKind::Feed {
        if let Some(typ) = header_json.get("typ").and_then(|t| t.as_str()) {
            let t = typ.trim_start_matches("application/");
            if t != FEED_TYP && t != "JWT" && t != "jwt" {
                return err(format!("unexpected feed typ '{typ}'"));
            }
        }
    }
    // Header must parse with jsonwebtoken too.
    decode_header(token).map_err(|e| VerifyError(format!("invalid JWS header: {e}")))?;
    let header_kid = header_json.get("kid").and_then(|k| k.as_str());

    let candidates: Vec<&TrustedKey> = keys
        .iter()
        .filter(|k| k.alg == alg)
        .filter(|k| match (&k.kid, header_kid) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        })
        .collect();
    if candidates.is_empty() {
        return err(format!(
            "no trusted key for alg {alg_name}{}",
            header_kid.map(|k| format!(" kid '{k}'")).unwrap_or_default()
        ));
    }

    let mut last = String::from("signature verification failed");
    for k in candidates {
        let mut v = Validation::new(alg);
        v.leeway = leeway;
        v.validate_aud = false;
        match kind {
            TokenKind::Feed => {
                v.required_spec_claims = ["exp".to_string(), "iat".to_string()].into_iter().collect();
                v.validate_exp = true;
            }
            TokenKind::Set => {
                v.required_spec_claims = ["iat".to_string()].into_iter().collect();
                v.validate_exp = true; // enforced only when present
            }
        }
        match decode::<Value>(token, &k.key, &v) {
            Ok(data) => {
                let claims = data.claims;
                // iat must not be in the future beyond leeway.
                match claims.get("iat").and_then(|i| i.as_u64()) {
                    Some(iat) if iat > now + leeway => {
                        return err("token iat is in the future");
                    }
                    Some(_) => {}
                    None => return err("token has no numeric iat"),
                }
                if kind == TokenKind::Set {
                    if let Some(exp) = claims.get("exp") {
                        if !exp.is_u64() && !exp.is_i64() {
                            return err("token exp is not numeric");
                        }
                    }
                }
                let iss = claims.get("iss").and_then(|i| i.as_str());
                if let Some(want) = expected_issuer {
                    if iss != Some(want) {
                        return err(format!(
                            "issuer mismatch: got {}",
                            iss.unwrap_or("<none>")
                        ));
                    }
                } else if iss.is_none() {
                    return err("token has no issuer");
                }
                return Ok(Verified { claims, alg, key_label: k.label.clone() });
            }
            Err(e) => {
                last = format!("verification failed with key {}: {e}", k.label);
                // Expiry / claim failures are final for this key only if the signature was valid;
                // trying other keys is harmless because they must also verify the signature.
                let msg = e.to_string();
                if msg.contains("ExpiredSignature") || msg.contains("ImmatureSignature") {
                    return err(format!("token expired or not yet valid: {msg}"));
                }
            }
        }
    }
    err(last)
}

/// Subjects named by a verified revoked-subjects feed payload.
pub fn feed_subjects(claims: &Value) -> Result<Vec<String>, VerifyError> {
    let entries = claims
        .get("entries")
        .and_then(|e| e.as_array())
        .ok_or_else(|| VerifyError("feed payload has no entries array".into()))?;
    let mut out = Vec::new();
    for e in entries {
        match e.get("subject").and_then(|s| s.as_str()) {
            Some(s) if !s.trim().is_empty() => out.push(s.to_string()),
            _ => return err("feed entry without a subject"),
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetOutcome {
    /// A revocation event naming these subjects.
    Revoke(Vec<String>),
    /// A valid SET that carries no revocation event we act on.
    Ignore(String),
}

fn subject_ids(subject: &Value, out: &mut Vec<String>) {
    match subject {
        Value::String(s) => out.push(s.clone()),
        Value::Object(m) => {
            for key in ["sub", "id", "email", "uri", "phone_number"] {
                if let Some(s) = m.get(key).and_then(|v| v.as_str()) {
                    out.push(s.to_string());
                }
            }
            // complex subject: members are themselves subject identifiers
            for (k, v) in m {
                if k != "format" && v.is_object() {
                    subject_ids(v, out);
                }
            }
            if let Some(aliases) = m.get("aliases").and_then(|a| a.as_array()) {
                for a in aliases {
                    subject_ids(a, out);
                }
            }
        }
        _ => {}
    }
}

/// Interpret a verified SET. Acts on CAEP session-revoked and on
/// credential-change events whose change_type is revoke/delete.
pub fn set_outcome(claims: &Value) -> Result<SetOutcome, VerifyError> {
    let events = claims
        .get("events")
        .and_then(|e| e.as_object())
        .ok_or_else(|| VerifyError("SET has no events object".into()))?;
    let mut subs = Vec::new();
    let mut acted = false;
    for (typ, ev) in events {
        let is_session = typ == CAEP_SESSION_REVOKED;
        let is_cred_revoke = typ == CAEP_CREDENTIAL_CHANGE
            && matches!(
                ev.get("change_type").and_then(|c| c.as_str()),
                Some("revoke") | Some("delete")
            );
        if !(is_session || is_cred_revoke) {
            continue;
        }
        acted = true;
        if let Some(s) = ev.get("subject") {
            subject_ids(s, &mut subs);
        }
        if let Some(s) = claims.get("sub") {
            subject_ids(s, &mut subs);
        }
        if let Some(s) = claims.get("sub_id") {
            subject_ids(s, &mut subs);
        }
    }
    if !acted {
        return Ok(SetOutcome::Ignore(format!(
            "no revocation event (events: {})",
            events.keys().cloned().collect::<Vec<_>>().join(",")
        )));
    }
    subs.retain(|s| !s.trim().is_empty());
    subs.sort();
    subs.dedup();
    if subs.is_empty() {
        return err("revocation event names no subject");
    }
    Ok(SetOutcome::Revoke(subs))
}
