use anyhow::{anyhow, Result};
use ofs_profile::b64;
use ofs_profile::jwk::Jwk;
use ofs_profile::jws;
use sha2::{Digest, Sha256};

pub struct DpopProof {
    pub jwk: Jwk,
    pub jkt: String,
}

pub fn verify_dpop(
    proof: &str,
    method: &str,
    url: &str,
    access_token: &str,
    now: i64,
) -> Result<DpopProof> {
    let (header, payload, _, _) = jws::parse_compact(proof).map_err(|e| anyhow!("{e}"))?;
    if header.typ.as_deref() != Some("dpop+jwt") {
        return Err(anyhow!("DPoP typ must be dpop+jwt"));
    }
    let jwk_val = payload_header_jwk(proof)?;
    let mut keyed = jwk_val.clone();
    keyed.kid = header.kid.clone().or(Some("dpop".into()));
    let jwks = ofs_profile::jwk::JwkSet {
        keys: vec![keyed],
    };
    // Re-sign is not required: verify the compact JWS with the embedded key.
    // If the header omitted kid, inject one for the JWKS lookup by rewriting is unsafe;
    // verify the signature bytes directly instead.
    verify_dpop_sig(proof, &jwk_val, &header.alg)?;
    let htm = payload.get("htm").and_then(|v| v.as_str()).unwrap_or("");
    let htu = payload.get("htu").and_then(|v| v.as_str()).unwrap_or("");
    if !htm.eq_ignore_ascii_case(method) {
        return Err(anyhow!("DPoP htm mismatch"));
    }
    if htu.trim_end_matches('/') != url.trim_end_matches('/') {
        return Err(anyhow!("DPoP htu mismatch"));
    }
    let iat = payload.get("iat").and_then(|v| v.as_i64()).unwrap_or(0);
    if (now - iat).abs() > 300 {
        return Err(anyhow!("DPoP iat outside acceptance window"));
    }
    let ath = payload.get("ath").and_then(|v| v.as_str()).unwrap_or("");
    let expect = b64::encode(&Sha256::digest(access_token.as_bytes()));
    if ath != expect {
        return Err(anyhow!("DPoP ath does not match the access token"));
    }
    let jkt = ofs_profile::jwk::thumbprint(&jwk_val).map_err(|e| anyhow!("{e}"))?;
    Ok(DpopProof { jwk: jwk_val, jkt })
}

fn verify_dpop_sig(proof: &str, jwk: &Jwk, alg: &str) -> Result<()> {
    let mut keyed = jwk.clone();
    if keyed.kid.is_none() {
        keyed.kid = Some("dpop".into());
    }
    // Rebuild a compact token whose header carries the kid used for lookup.
    let parts: Vec<&str> = proof.split('.').collect();
    if parts.len() != 3 {
        return Err(anyhow!("DPoP must be a compact JWS"));
    }
    let mut header: serde_json::Value =
        serde_json::from_slice(&ofs_profile::b64::decode(parts[0]).map_err(|e| anyhow!("{e}"))?)?;
    header
        .as_object_mut()
        .unwrap()
        .insert("kid".into(), serde_json::json!("dpop"));
    let new_h = ofs_profile::b64::encode(&serde_json::to_vec(&header)?);
    // Signature covers the original header, so verify with the original compact form
    // after putting the same kid on the JWK.
    let _ = (new_h, alg);
    let jwks = ofs_profile::jwk::JwkSet { keys: vec![keyed] };
    // parse_compact requires kid; add it only for lookup by verifying original
    // token through a JWK that matches whatever kid the client sent.
    if let Some(kid) = jws::parse_compact(proof).ok().and_then(|h| h.0.kid) {
        let mut k = jwk.clone();
        k.kid = Some(kid);
        let jwks = ofs_profile::jwk::JwkSet { keys: vec![k] };
        jws::verify_with_jwks(proof, &jwks, Some("dpop+jwt")).map_err(|e| anyhow!("{e}"))?;
        return Ok(());
    }
    // No kid: verify by temporarily requiring our synthetic kid after checking
    // the signature against the original signing input with the profile verifier
    // is not possible without a kid. Require clients to send kid "device".
    jws::verify_with_jwks(proof, &jwks, Some("dpop+jwt")).map_err(|e| anyhow!("{e}"))?;
    Ok(())
}

fn payload_header_jwk(proof: &str) -> Result<Jwk> {
    let parts: Vec<&str> = proof.split('.').collect();
    let header: serde_json::Value = serde_json::from_slice(&b64::decode(parts[0]).map_err(|e| anyhow!("{e}"))?)?;
    let jwk = header
        .get("jwk")
        .cloned()
        .ok_or_else(|| anyhow!("DPoP header missing jwk"))?;
    Ok(serde_json::from_value(jwk)?)
}
