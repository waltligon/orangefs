use crate::config::IssuerConfig;
use anyhow::{anyhow, Result};
use ofs_profile::jwk::JwkSet;
use ofs_profile::jws;

pub struct AccessToken {
    pub issuer: String,
    pub sub: String,
    pub aud: String,
    pub exp: i64,
}

pub fn verify_access_token(
    token: &str,
    issuers: &[IssuerConfig],
    audience: &str,
    now: i64,
) -> Result<AccessToken> {
    let (_, payload, _, _) = jws::parse_compact(token).map_err(|e| anyhow!("{e}"))?;
    let iss = payload
        .get("iss")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("token missing iss"))?
        .to_string();
    let issuer = issuers
        .iter()
        .find(|i| i.issuer == iss)
        .ok_or_else(|| anyhow!("token issuer {iss} is not accepted"))?;
    let jwks_bytes = fetch(&issuer.jwks_uri)?;
    let jwks: JwkSet = if let Ok(set) = serde_json::from_slice::<JwkSet>(&jwks_bytes) {
        set
    } else {
        let v: serde_json::Value = serde_json::from_slice(&jwks_bytes)?;
        serde_json::from_value(v.get("jwks").cloned().unwrap_or(v))?
    };
    jws::verify_with_jwks(token, &jwks, None).map_err(|e| anyhow!("{e}"))?;
    let sub = payload
        .get("sub")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("token missing sub"))?
        .to_string();
    let aud = match payload.get("aud") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str())
            .find(|s| *s == audience)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    };
    if aud != audience {
        return Err(anyhow!("token audience mismatch"));
    }
    let exp = payload.get("exp").and_then(|v| v.as_i64()).unwrap_or(0);
    if now >= exp + 60 {
        return Err(anyhow!("token expired"));
    }
    Ok(AccessToken {
        issuer: iss,
        sub,
        aud,
        exp,
    })
}

fn fetch(url: &str) -> Result<Vec<u8>> {
    let out = std::process::Command::new("curl")
        .args(["-fsSL", "--max-time", "15", url])
        .output()?;
    if !out.status.success() {
        return Err(anyhow!("fetch {url} failed"));
    }
    Ok(out.stdout)
}
