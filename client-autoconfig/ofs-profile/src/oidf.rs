use crate::error::{ProfileError, Result};
use crate::jwk::{thumbprint, JwkSet};
use crate::jws::{self, ENTITY_TYP};
use crate::schema::{OrangeFsMetadata, CLOCK_SKEW_SECS};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntityStatement {
    pub iss: String,
    pub sub: String,
    pub iat: i64,
    pub exp: i64,
    pub jwks: JwkSet,
    #[serde(default)]
    pub authority_hints: Vec<String>,
    #[serde(default)]
    pub metadata: serde_json::Value,
    #[serde(default)]
    pub trust_marks: Vec<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct TrustResult {
    pub entity_id: String,
    pub trust_anchor: String,
    pub metadata: OrangeFsMetadata,
    pub organization_name: Option<String>,
    pub chain: Vec<String>,
    pub trust_marks: Vec<String>,
    pub entity_jwks: JwkSet,
}

pub trait Fetcher {
    fn get(&self, url: &str) -> Result<Vec<u8>>;
}

pub fn well_known_url(entity_id: &str) -> String {
    format!(
        "{}/.well-known/openid-federation",
        entity_id.trim_end_matches('/')
    )
}

pub fn orangefs_pointer_url(base: &str) -> String {
    format!(
        "{}/.well-known/orangefs-client",
        base.trim_end_matches('/')
    )
}

pub fn parse_entity_statement(token: &str, now: i64) -> Result<EntityStatement> {
    let (header, payload, _, _) = jws::parse_compact(token)?;
    if header.alg != "ES256" && header.alg != "ES384" && header.alg != "EdDSA" {
        return Err(ProfileError::msg("entity statement alg is not accepted"));
    }
    let stmt: EntityStatement = serde_json::from_value(payload)?;
    if stmt.iss != stmt.sub {
        // Subordinate statements have iss != sub; entity configurations are self-issued.
    }
    if stmt.iat > now + CLOCK_SKEW_SECS {
        return Err(ProfileError::msg("entity statement iat is in the future"));
    }
    if now >= stmt.exp + CLOCK_SKEW_SECS {
        return Err(ProfileError::msg("entity statement has expired"));
    }
    // Self-signed entity configuration: verify with its own jwks.
    if stmt.iss == stmt.sub {
        jws::verify_with_jwks(token, &stmt.jwks, Some(ENTITY_TYP))
            .or_else(|_| jws::verify_with_jwks(token, &stmt.jwks, None))?;
    }
    Ok(stmt)
}

pub fn orangefs_metadata(stmt: &EntityStatement) -> Result<OrangeFsMetadata> {
    let meta = stmt
        .metadata
        .get("orangefs_file_system")
        .ok_or_else(|| ProfileError::msg("entity metadata missing orangefs_file_system"))?;
    Ok(serde_json::from_value(meta.clone())?)
}

pub fn resolve_entity_id(fetcher: &dyn Fetcher, join_url: &str) -> Result<(String, Option<String>)> {
    let url = join_url.trim();
    let pin = extract_pin(url);
    let cleaned = strip_join_prefix(url)
        .split('?')
        .next()
        .unwrap_or("")
        .to_string();
    // Direct entity ID
    if cleaned.contains("/.well-known/") {
        return Ok((cleaned, pin));
    }
    let pointer_url = orangefs_pointer_url(&cleaned);
    if let Ok(bytes) = fetcher.get(&pointer_url) {
        if let Ok(ptr) = serde_json::from_slice::<crate::schema::WellKnownPointer>(&bytes) {
            return Ok((ptr.entity_id, pin));
        }
        if let Ok(s) = String::from_utf8(bytes) {
            let s = s.trim();
            if s.starts_with("https://") || s.starts_with("http://") {
                return Ok((s.to_string(), pin));
            }
        }
    }
    Ok((cleaned.trim_end_matches('/').to_string(), pin))
}

fn strip_join_prefix(url: &str) -> String {
    let u = url.trim();
    if let Some(rest) = u.strip_prefix("orangefs://join?") {
        for part in rest.split('&') {
            if let Some(v) = part.strip_prefix("url=") {
                return urlencoding_decode(v);
            }
        }
    }
    if let Some(rest) = u.strip_prefix("orangefs://join/") {
        return rest.to_string();
    }
    u.to_string()
}

fn extract_pin(url: &str) -> Option<String> {
    let q = url.split('?').nth(1)?;
    for part in q.split('&') {
        if let Some(v) = part.strip_prefix("pin=") {
            return Some(urlencoding_decode(v));
        }
    }
    None
}

fn urlencoding_decode(s: &str) -> String {
    url::form_urlencoded::parse(format!("x={s}").as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| s.to_string())
}

pub fn build_trust_chain(
    fetcher: &dyn Fetcher,
    entity_id: &str,
    anchors: &[String],
    anchor_pins: &[String],
    now: i64,
) -> Result<TrustResult> {
    if anchors.is_empty() {
        return Err(ProfileError::msg(
            "no trust anchor configured; federated join requires a trust anchor",
        ));
    }
    let leaf_token = String::from_utf8(fetcher.get(&well_known_url(entity_id))?)
        .map_err(|_| ProfileError::msg("entity configuration is not UTF-8"))?;
    let leaf = parse_entity_statement(leaf_token.trim(), now)?;
    if leaf.iss != entity_id || leaf.sub != entity_id {
        return Err(ProfileError::msg(
            "entity configuration iss/sub must equal the entity ID",
        ));
    }
    let mut chain = vec![entity_id.to_string()];
    let mut current = leaf.clone();
    let mut current_id = entity_id.to_string();
    let mut hops = 0;
    let anchor = loop {
        if anchors.iter().any(|a| a.trim_end_matches('/') == current_id) {
            break current_id.clone();
        }
        hops += 1;
        if hops > 5 {
            return Err(ProfileError::msg("trust chain is too long"));
        }
        let hint = current
            .authority_hints
            .first()
            .cloned()
            .ok_or_else(|| {
                ProfileError::msg(format!(
                    "entity {current_id} does not chain to a configured trust anchor"
                ))
            })?;
        let superior_token = String::from_utf8(fetcher.get(&well_known_url(&hint))?)
            .map_err(|_| ProfileError::msg("superior entity configuration is not UTF-8"))?;
        let superior = parse_entity_statement(superior_token.trim(), now)?;
        if superior.iss != hint || superior.sub != hint {
            return Err(ProfileError::msg(
                "superior entity configuration iss/sub mismatch",
            ));
        }
        let fetch = fetch_endpoint(&superior).unwrap_or_else(|| format!("{hint}/fetch"));
        let sub_url = format!("{fetch}?sub={}", urlencoding_encode(&current_id));
        let sub_token = String::from_utf8(fetcher.get(&sub_url)?)
            .map_err(|_| ProfileError::msg("subordinate statement is not UTF-8"))?;
        let verified = jws::verify_with_jwks(sub_token.trim(), &superior.jwks, Some(ENTITY_TYP))
            .or_else(|_| jws::verify_with_jwks(sub_token.trim(), &superior.jwks, None))?;
        let sub_stmt: EntityStatement = serde_json::from_value(verified.payload)?;
        if sub_stmt.iss != hint || sub_stmt.sub != current_id {
            return Err(ProfileError::msg(
                "subordinate statement iss/sub does not match the chain",
            ));
        }
        if now >= sub_stmt.exp + CLOCK_SKEW_SECS {
            return Err(ProfileError::msg("subordinate statement has expired"));
        }
        // The subordinate statement's jwks must include the leaf signing keys.
        for k in &current.jwks.keys {
            let kid = k.kid.clone().unwrap_or_default();
            if sub_stmt.jwks.find(&kid).is_none() {
                return Err(ProfileError::msg(
                    "subordinate statement jwks does not match the subject entity",
                ));
            }
        }
        chain.push(hint.clone());
        current = superior;
        current_id = hint;
    };

    if !anchor_pins.is_empty() {
        let anchor_token = String::from_utf8(fetcher.get(&well_known_url(&anchor))?)
            .map_err(|_| ProfileError::msg("trust anchor entity configuration is not UTF-8"))?;
        let anchor_stmt = parse_entity_statement(anchor_token.trim(), now)?;
        let mut matched = false;
        for key in &anchor_stmt.jwks.keys {
            let t = thumbprint(key)?;
            if anchor_pins.iter().any(|p| pin_eq(p, &t)) {
                matched = true;
            }
        }
        if !matched {
            return Err(ProfileError::msg(
                "trust anchor JWK thumbprint does not match TrustAnchorJwkSha256",
            ));
        }
    }

    let metadata = orangefs_metadata(&leaf)?;
    let organization_name = metadata
        .organization_name
        .clone()
        .or_else(|| leaf.metadata.get("organization_name").and_then(|v| v.as_str()).map(|s| s.to_string()));
    let trust_marks = leaf
        .trust_marks
        .iter()
        .filter_map(|m| {
            m.get("trust_mark_type")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .collect();
    Ok(TrustResult {
        entity_id: entity_id.to_string(),
        trust_anchor: anchor,
        metadata,
        organization_name,
        chain,
        trust_marks,
        entity_jwks: leaf.jwks,
    })
}

fn fetch_endpoint(stmt: &EntityStatement) -> Option<String> {
    stmt.metadata
        .get("federation_entity")
        .and_then(|f| f.get("federation_fetch_endpoint"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn urlencoding_encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn pin_eq(a: &str, b: &str) -> bool {
    let na = a.trim().trim_start_matches("sha256:").to_ascii_lowercase();
    let nb = b.trim().trim_start_matches("sha256:").to_ascii_lowercase();
    na == nb
}

pub fn verify_trust_mark(
    fetcher: &dyn Fetcher,
    mark_jwt: &str,
    expected_type: &str,
    now: i64,
) -> Result<()> {
    let verified_payload = {
        let (_, payload, _, _) = jws::parse_compact(mark_jwt)?;
        payload
    };
    let iss = verified_payload
        .get("iss")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ProfileError::msg("trust mark missing iss"))?;
    let typ = verified_payload
        .get("trust_mark_type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if typ != expected_type {
        return Err(ProfileError::msg("trust mark type mismatch"));
    }
    let exp = verified_payload.get("exp").and_then(|v| v.as_i64()).unwrap_or(0);
    if now >= exp + CLOCK_SKEW_SECS {
        return Err(ProfileError::msg("trust mark expired"));
    }
    let issuer_token = String::from_utf8(fetcher.get(&well_known_url(iss))?)
        .map_err(|_| ProfileError::msg("trust mark issuer configuration is not UTF-8"))?;
    let issuer = parse_entity_statement(issuer_token.trim(), now)?;
    jws::verify_with_jwks(mark_jwt, &issuer.jwks, None)?;
    Ok(())
}
