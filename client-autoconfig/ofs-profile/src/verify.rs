use crate::ca::verify_ca_bundle;
use crate::error::{ProfileError, Result};
use crate::jwk::{sha256_prefixed, thumbprint, JwkSet};
use crate::jws::{self, PROFILE_TYP};
use crate::oidf::{self, Fetcher, TrustResult};
use crate::policy::{apply_profile_policy, LocalPolicy};
use crate::schema::{parse_profile, ClientProfile, CLOCK_SKEW_SECS, MAX_PROFILE_LIFETIME_SECS};
use crate::seq::SeqStore;

#[derive(Debug, Clone)]
pub struct VerifiedProfile {
    pub profile: ClientProfile,
    pub entity_id: String,
    pub trust_anchor: String,
    pub organization_name: String,
    pub trust_chain: Vec<String>,
    pub trust_marks: Vec<String>,
    pub warnings: Vec<String>,
    pub compact: String,
    pub payload_hash: String,
    pub jwks: JwkSet,
    pub enrollment_endpoint: String,
    pub ca_bundle_pem: Vec<u8>,
}

pub struct VerifyRequest<'a> {
    pub join_url: &'a str,
    pub policy: &'a LocalPolicy,
    pub seq_store: &'a mut SeqStore,
    pub now: i64,
    pub client_version: &'a str,
    pub pin: Option<&'a str>,
}

pub fn verify_join(fetcher: &dyn Fetcher, req: VerifyRequest<'_>) -> Result<VerifiedProfile> {
    let (entity_id, url_pin) = oidf::resolve_entity_id(fetcher, req.join_url)?;
    let pin = req.pin.map(|s| s.to_string()).or(url_pin);

    if let Some(pin) = pin.as_deref() {
        return verify_pinned(fetcher, &entity_id, pin, req);
    }

    let anchors = if req.policy.trust_anchors.is_empty() {
        return Err(ProfileError::msg(
            "federated join needs a configured trust anchor, or a pin for a non-federated organization",
        ));
    } else {
        req.policy.trust_anchors.clone()
    };
    let trust = oidf::build_trust_chain(
        fetcher,
        &entity_id,
        &anchors,
        &req.policy.trust_anchor_jwk_sha256,
        req.now,
    )?;
    if let Some(required) = &req.policy.required_trust_mark {
        if !trust.trust_marks.iter().any(|m| m == required) {
            return Err(ProfileError::msg(format!(
                "required trust mark {required} is not present"
            )));
        }
    }
    finish_profile(fetcher, trust, req)
}

fn verify_pinned(
    fetcher: &dyn Fetcher,
    entity_id: &str,
    pin: &str,
    req: VerifyRequest<'_>,
) -> Result<VerifiedProfile> {
    // Non-federated: fetch the profile JWKS and require the pin to match a key.
    let jwks_url = format!(
        "{}/orangefs/profile-jwks.jwt",
        entity_id.trim_end_matches('/')
    );
    let jwks_token = String::from_utf8(fetcher.get(&jwks_url)?)
        .map_err(|_| ProfileError::msg("profile JWKS is not UTF-8"))?;
    let (_, payload, _, _) = jws::parse_compact(jwks_token.trim())?;
    let jwks: JwkSet = serde_json::from_value(
        payload
            .get("jwks")
            .cloned()
            .unwrap_or(payload.clone()),
    )?;
    let mut matched = false;
    for key in &jwks.keys {
        let t = thumbprint(key)?;
        if pin_eq(pin, &t) {
            matched = true;
        }
    }
    if !matched {
        return Err(ProfileError::msg(
            "pinned key thumbprint does not match the profile JWKS",
        ));
    }
    // Verify the JWKS JWS with the pinned key itself.
    jws::verify_with_jwks(jwks_token.trim(), &jwks, None)?;
    let metadata = crate::schema::OrangeFsMetadata {
        client_profile_uri: format!(
            "{}/orangefs/profile.jwt",
            entity_id.trim_end_matches('/')
        ),
        profile_signing_jwks_uri: jwks_url,
        enrollment_endpoint: format!(
            "{}/v1",
            entity_id.trim_end_matches('/')
        ),
        file_system_names: vec![],
        organization_name: None,
        allowed_server_names: vec!["localhost".into(), "127.0.0.1".into()],
    };
    // Prefer metadata from a self-published entity configuration when present.
    let trust = if let Ok(bytes) = fetcher.get(&oidf::well_known_url(entity_id)) {
        if let Ok(token) = String::from_utf8(bytes) {
            if let Ok(stmt) = oidf::parse_entity_statement(token.trim(), req.now) {
                if let Ok(meta) = oidf::orangefs_metadata(&stmt) {
                    TrustResult {
                        entity_id: entity_id.into(),
                        trust_anchor: format!("pin:{pin}"),
                        metadata: meta,
                        organization_name: stmt
                            .metadata
                            .get("orangefs_file_system")
                            .and_then(|m| m.get("organization_name"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string()),
                        chain: vec![entity_id.into()],
                        trust_marks: vec![],
                        entity_jwks: stmt.jwks,
                    }
                } else {
                    pinned_trust(entity_id, pin, metadata, jwks.clone())
                }
            } else {
                pinned_trust(entity_id, pin, metadata, jwks.clone())
            }
        } else {
            pinned_trust(entity_id, pin, metadata, jwks.clone())
        }
    } else {
        pinned_trust(entity_id, pin, metadata, jwks)
    };
    finish_profile(fetcher, trust, req)
}

fn pinned_trust(
    entity_id: &str,
    pin: &str,
    metadata: crate::schema::OrangeFsMetadata,
    jwks: JwkSet,
) -> TrustResult {
    TrustResult {
        entity_id: entity_id.into(),
        trust_anchor: format!("pin:{pin}"),
        metadata,
        organization_name: None,
        chain: vec![entity_id.into()],
        trust_marks: vec![],
        entity_jwks: jwks,
    }
}

fn finish_profile(
    fetcher: &dyn Fetcher,
    trust: TrustResult,
    req: VerifyRequest<'_>,
) -> Result<VerifiedProfile> {
    let jwks_token = String::from_utf8(fetcher.get(&trust.metadata.profile_signing_jwks_uri)?)
        .map_err(|_| ProfileError::msg("profile JWKS is not UTF-8"))?;
    // Signed JWKS: verify with entity keys when federated, otherwise with the JWKS itself.
    let jwks_verified = jws::verify_with_jwks(jwks_token.trim(), &trust.entity_jwks, None)
        .or_else(|_| {
            let (_, payload, _, _) = jws::parse_compact(jwks_token.trim())?;
            let jwks: JwkSet = serde_json::from_value(
                payload.get("jwks").cloned().unwrap_or(payload),
            )?;
            jws::verify_with_jwks(jwks_token.trim(), &jwks, None)
        })?;
    let jwks: JwkSet = serde_json::from_value(
        jwks_verified
            .payload
            .get("jwks")
            .cloned()
            .unwrap_or(jwks_verified.payload.clone()),
    )?;
    if let Some(iss) = jwks_verified.payload.get("iss").and_then(|v| v.as_str()) {
        if iss != trust.entity_id {
            return Err(ProfileError::msg("profile JWKS iss must equal the entity ID"));
        }
    }

    let profile_token = String::from_utf8(fetcher.get(&trust.metadata.client_profile_uri)?)
        .map_err(|_| ProfileError::msg("profile JWS is not UTF-8"))?;
    let verified = jws::verify_with_jwks(profile_token.trim(), &jwks, Some(PROFILE_TYP))?;
    let profile = parse_profile(&verified.payload)?;
    if profile.iss != trust.entity_id {
        return Err(ProfileError::msg(
            "profile iss must equal the verified entity ID",
        ));
    }
    if profile.iat > req.now + CLOCK_SKEW_SECS {
        return Err(ProfileError::msg("profile iat is in the future"));
    }
    if req.now >= profile.exp {
        return Err(ProfileError::msg("profile has expired"));
    }
    if profile.exp - profile.iat > MAX_PROFILE_LIFETIME_SECS + CLOCK_SKEW_SECS {
        return Err(ProfileError::msg("profile lifetime exceeds 30 days"));
    }
    if crate::schema::version_less(req.client_version, profile.min_client_version.as_deref().unwrap_or("0"))
        && profile.min_client_version.is_some()
    {
        return Err(ProfileError::msg("client is older than min_client_version"));
    }

    let mut allowed = trust.metadata.allowed_server_names.clone();
    allowed.extend(profile.allowed_server_names.clone());
    let mut warnings = apply_profile_policy(&profile, &trust.entity_id, req.policy, &allowed)?;

    let ca_bundle_pem = fetcher.get(&profile.ca_bundle_uri)?;
    verify_ca_bundle(&ca_bundle_pem, &profile.security.ca_bundle_sha256)?;

    let payload_bytes = {
        let parts: Vec<&str> = verified.compact.split('.').collect();
        crate::b64::decode(parts[1])?
    };
    let payload_hash = sha256_prefixed(&payload_bytes);
    let mut thumbprints = Vec::new();
    for k in &jwks.keys {
        thumbprints.push(thumbprint(k)?);
    }
    req.seq_store.check_and_update(
        &trust.entity_id,
        &trust.trust_anchor,
        &profile.profile_id,
        profile.seq,
        &thumbprints,
        &payload_hash,
    )?;

    if profile.transport.mode == "fvpn-required" {
        warnings.push(format!(
            "Federated VPN tunnel to {} is required before mounts",
            profile.transport.vpn_gateway.clone().unwrap_or_default()
        ));
    }

    let organization_name = trust
        .organization_name
        .or(profile.organization_name.clone())
        .unwrap_or_else(|| trust.entity_id.clone());

    Ok(VerifiedProfile {
        profile,
        entity_id: trust.entity_id,
        trust_anchor: trust.trust_anchor,
        organization_name,
        trust_chain: trust.chain,
        trust_marks: trust.trust_marks,
        warnings,
        compact: verified.compact,
        payload_hash,
        jwks,
        enrollment_endpoint: trust.metadata.enrollment_endpoint,
        ca_bundle_pem,
    })
}

fn pin_eq(a: &str, b: &str) -> bool {
    let na = a.trim().trim_start_matches("sha256:").to_ascii_lowercase();
    let nb = b.trim().trim_start_matches("sha256:").to_ascii_lowercase();
    na == nb
}
