use crate::b64;
use crate::error::{ProfileError, Result};
use p256::ecdsa::VerifyingKey as P256Verifying;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p384::ecdsa::VerifyingKey as P384Verifying;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Jwk {
    pub kty: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crv: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "use")]
    pub use_: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct JwkSet {
    pub keys: Vec<Jwk>,
}

impl JwkSet {
    pub fn find(&self, kid: &str) -> Option<&Jwk> {
        self.keys.iter().find(|k| k.kid.as_deref() == Some(kid))
    }
}

/// RFC 7638 JWK thumbprint, SHA-256, base64url.
pub fn thumbprint(jwk: &Jwk) -> Result<String> {
    let canon = match jwk.kty.as_str() {
        "EC" => {
            let crv = jwk.crv.as_deref().ok_or_else(|| ProfileError::msg("EC JWK missing crv"))?;
            let x = jwk.x.as_deref().ok_or_else(|| ProfileError::msg("EC JWK missing x"))?;
            let y = jwk.y.as_deref().ok_or_else(|| ProfileError::msg("EC JWK missing y"))?;
            format!(r#"{{"crv":"{crv}","kty":"EC","x":"{x}","y":"{y}"}}"#)
        }
        "OKP" => {
            let crv = jwk.crv.as_deref().ok_or_else(|| ProfileError::msg("OKP JWK missing crv"))?;
            let x = jwk.x.as_deref().ok_or_else(|| ProfileError::msg("OKP JWK missing x"))?;
            format!(r#"{{"crv":"{crv}","kty":"OKP","x":"{x}"}}"#)
        }
        other => return Err(ProfileError::msg(format!("unsupported JWK kty {other}"))),
    };
    let digest = Sha256::digest(canon.as_bytes());
    Ok(format!("sha256:{}", b64::encode(&digest)))
}

pub fn thumbprint_hex(jwk: &Jwk) -> Result<String> {
    let t = thumbprint(jwk)?;
    Ok(t)
}

pub fn p256_jwk(vk: &P256Verifying, kid: &str) -> Jwk {
    let pt = p256::PublicKey::from(vk).to_encoded_point(false);
    Jwk {
        kty: "EC".into(),
        crv: Some("P-256".into()),
        kid: Some(kid.into()),
        alg: Some("ES256".into()),
        use_: Some("sig".into()),
        x: Some(b64::encode(pt.x().unwrap())),
        y: Some(b64::encode(pt.y().unwrap())),
        n: None,
        e: None,
    }
}

pub fn p384_jwk(vk: &P384Verifying, kid: &str) -> Jwk {
    let pt = p384::elliptic_curve::sec1::ToEncodedPoint::to_encoded_point(
        &p384::PublicKey::from(vk),
        false,
    );
    Jwk {
        kty: "EC".into(),
        crv: Some("P-384".into()),
        kid: Some(kid.into()),
        alg: Some("ES384".into()),
        use_: Some("sig".into()),
        x: Some(b64::encode(pt.x().unwrap())),
        y: Some(b64::encode(pt.y().unwrap())),
        n: None,
        e: None,
    }
}

pub fn ed25519_jwk(vk: &ed25519_dalek::VerifyingKey, kid: &str) -> Jwk {
    Jwk {
        kty: "OKP".into(),
        crv: Some("Ed25519".into()),
        kid: Some(kid.into()),
        alg: Some("EdDSA".into()),
        use_: Some("sig".into()),
        x: Some(b64::encode(vk.as_bytes())),
        y: None,
        n: None,
        e: None,
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

pub fn sha256_prefixed(data: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(data))
}
