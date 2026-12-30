use crate::b64;
use crate::error::{ProfileError, Result};
use crate::jwk::{self, Jwk, JwkSet};
use ed25519_dalek::{Signature as EdSignature, Signer, Verifier};
use p256::ecdsa::signature::hazmat::{PrehashSigner, PrehashVerifier};
use p256::ecdsa::{Signature as P256Sig, SigningKey as P256Signing, VerifyingKey as P256Verifying};
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey};
use p384::ecdsa::{Signature as P384Sig, SigningKey as P384Signing, VerifyingKey as P384Verifying};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha384};

pub const PROFILE_TYP: &str = "orangefs-client-profile+jwt";
pub const JWKS_TYP: &str = "orangefs-profile-jwks+jwt";
pub const ENTITY_TYP: &str = "entity-statement+jwt";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JwsHeader {
    pub alg: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typ: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crit: Option<Vec<String>>,
}

#[derive(Clone)]
pub enum SigningKey {
    Es256(P256Signing),
    Es384(P384Signing),
    EdDsa(ed25519_dalek::SigningKey),
}

impl SigningKey {
    pub fn generate_es256() -> Self {
        Self::Es256(P256Signing::random(&mut rand::thread_rng()))
    }

    pub fn generate_eddsa() -> Self {
        Self::EdDsa(ed25519_dalek::SigningKey::generate(&mut rand::thread_rng()))
    }

    pub fn alg(&self) -> &'static str {
        match self {
            Self::Es256(_) => "ES256",
            Self::Es384(_) => "ES384",
            Self::EdDsa(_) => "EdDSA",
        }
    }

    pub fn to_jwk(&self, kid: &str) -> Jwk {
        match self {
            Self::Es256(k) => jwk::p256_jwk(k.verifying_key(), kid),
            Self::Es384(k) => jwk::p384_jwk(k.verifying_key(), kid),
            Self::EdDsa(k) => jwk::ed25519_jwk(&k.verifying_key(), kid),
        }
    }

    pub fn to_pkcs8_pem(&self) -> Result<String> {
        match self {
            Self::Es256(k) => k
                .to_pkcs8_pem(Default::default())
                .map(|s| s.to_string())
                .map_err(|e| ProfileError::msg(format!("pkcs8: {e}"))),
            Self::Es384(_) | Self::EdDsa(_) => {
                Err(ProfileError::msg("pkcs8 export implemented for ES256"))
            }
        }
    }

    pub fn from_es256_pkcs8_pem(pem: &str) -> Result<Self> {
        let k = P256Signing::from_pkcs8_pem(pem)
            .map_err(|e| ProfileError::msg(format!("pkcs8: {e}")))?;
        Ok(Self::Es256(k))
    }
}

pub fn sign(key: &SigningKey, kid: &str, typ: &str, payload: &serde_json::Value) -> Result<String> {
    let header = JwsHeader {
        alg: key.alg().into(),
        kid: Some(kid.into()),
        typ: Some(typ.into()),
        crit: None,
    };
    let h = b64::encode(serde_json::to_vec(&header)?.as_slice());
    let p = b64::encode(serde_json::to_vec(payload)?.as_slice());
    let signing_input = format!("{h}.{p}");
    let sig = sign_bytes(key, signing_input.as_bytes())?;
    Ok(format!("{signing_input}.{}", b64::encode(&sig)))
}

fn sign_bytes(key: &SigningKey, input: &[u8]) -> Result<Vec<u8>> {
    match key {
        SigningKey::Es256(k) => {
            let digest = Sha256::digest(input);
            let sig: P256Sig = k
                .sign_prehash(&digest)
                .map_err(|e| ProfileError::msg(format!("es256 sign: {e}")))?;
            Ok(sig.to_bytes().to_vec())
        }
        SigningKey::Es384(k) => {
            let digest = Sha384::digest(input);
            let sig: P384Sig = k
                .sign_prehash(&digest)
                .map_err(|e| ProfileError::msg(format!("es384 sign: {e}")))?;
            Ok(sig.to_bytes().to_vec())
        }
        SigningKey::EdDsa(k) => Ok(k.sign(input).to_bytes().to_vec()),
    }
}

pub struct VerifiedJws {
    pub header: JwsHeader,
    pub payload: serde_json::Value,
    pub compact: String,
}

pub fn parse_compact(token: &str) -> Result<(JwsHeader, serde_json::Value, String, String)> {
    let parts: Vec<&str> = token.trim().split('.').collect();
    if parts.len() != 3 {
        return Err(ProfileError::msg("JWS must have three compact parts"));
    }
    let header: JwsHeader = serde_json::from_slice(&b64::decode(parts[0])?)?;
    if header.crit.is_some() {
        return Err(ProfileError::msg("crit headers are not accepted"));
    }
    let payload: serde_json::Value = serde_json::from_slice(&b64::decode(parts[1])?)?;
    Ok((
        header,
        payload,
        format!("{}.{}", parts[0], parts[1]),
        parts[2].to_string(),
    ))
}

pub fn verify_with_jwks(
    token: &str,
    jwks: &JwkSet,
    expected_typ: Option<&str>,
) -> Result<VerifiedJws> {
    let (header, payload, signing_input, sig_b64) = parse_compact(token)?;
    match header.alg.as_str() {
        "ES256" | "ES384" | "EdDSA" => {}
        other => {
            return Err(ProfileError::msg(format!(
                "algorithm {other} is not accepted"
            )))
        }
    }
    if let Some(typ) = expected_typ {
        if header.typ.as_deref() != Some(typ) {
            return Err(ProfileError::msg(format!(
                "typ must be {typ}, got {:?}",
                header.typ
            )));
        }
    }
    let kid = header
        .kid
        .as_deref()
        .ok_or_else(|| ProfileError::msg("JWS header missing kid"))?;
    let jwk = jwks
        .find(kid)
        .ok_or_else(|| ProfileError::msg(format!("kid {kid} is not in the JWKS")))?;
    let sig = b64::decode(&sig_b64)?;
    verify_bytes(&header.alg, jwk, signing_input.as_bytes(), &sig)?;
    Ok(VerifiedJws {
        header,
        payload,
        compact: token.trim().to_string(),
    })
}

fn verify_bytes(alg: &str, jwk: &Jwk, input: &[u8], sig: &[u8]) -> Result<()> {
    match alg {
        "ES256" => {
            if jwk.kty != "EC" || jwk.crv.as_deref() != Some("P-256") {
                return Err(ProfileError::msg("ES256 requires an EC P-256 key"));
            }
            let vk = p256_verifying(jwk)?;
            let sig = P256Sig::from_slice(sig)
                .map_err(|_| ProfileError::msg("ES256 signature length"))?;
            let digest = Sha256::digest(input);
            vk.verify_prehash(&digest, &sig)
                .map_err(|_| ProfileError::msg("ES256 signature verification failed"))
        }
        "ES384" => {
            if jwk.kty != "EC" || jwk.crv.as_deref() != Some("P-384") {
                return Err(ProfileError::msg("ES384 requires an EC P-384 key"));
            }
            let vk = p384_verifying(jwk)?;
            let sig = P384Sig::from_slice(sig)
                .map_err(|_| ProfileError::msg("ES384 signature length"))?;
            let digest = Sha384::digest(input);
            vk.verify_prehash(&digest, &sig)
                .map_err(|_| ProfileError::msg("ES384 signature verification failed"))
        }
        "EdDSA" => {
            if jwk.kty != "OKP" || jwk.crv.as_deref() != Some("Ed25519") {
                return Err(ProfileError::msg("EdDSA requires an OKP Ed25519 key"));
            }
            let x = b64::decode(jwk.x.as_deref().unwrap_or(""))?;
            let bytes: [u8; 32] = x
                .try_into()
                .map_err(|_| ProfileError::msg("Ed25519 public key length"))?;
            let vk = ed25519_dalek::VerifyingKey::from_bytes(&bytes)
                .map_err(|_| ProfileError::msg("Ed25519 public key"))?;
            let sig_bytes: [u8; 64] = sig
                .try_into()
                .map_err(|_| ProfileError::msg("EdDSA signature length"))?;
            vk.verify(input, &EdSignature::from_bytes(&sig_bytes))
                .map_err(|_| ProfileError::msg("EdDSA signature verification failed"))
        }
        other => Err(ProfileError::msg(format!("algorithm {other} is not accepted"))),
    }
}

fn p256_verifying(jwk: &Jwk) -> Result<P256Verifying> {
    let x = b64::decode(jwk.x.as_deref().unwrap_or(""))?;
    let y = b64::decode(jwk.y.as_deref().unwrap_or(""))?;
    if x.len() != 32 || y.len() != 32 {
        return Err(ProfileError::msg("P-256 coordinate length"));
    }
    let mut uncompressed = vec![0x04];
    uncompressed.extend_from_slice(&x);
    uncompressed.extend_from_slice(&y);
    P256Verifying::from_sec1_bytes(&uncompressed)
        .map_err(|_| ProfileError::msg("invalid P-256 public key"))
}

fn p384_verifying(jwk: &Jwk) -> Result<P384Verifying> {
    let x = b64::decode(jwk.x.as_deref().unwrap_or(""))?;
    let y = b64::decode(jwk.y.as_deref().unwrap_or(""))?;
    if x.len() != 48 || y.len() != 48 {
        return Err(ProfileError::msg("P-384 coordinate length"));
    }
    let mut uncompressed = vec![0x04];
    uncompressed.extend_from_slice(&x);
    uncompressed.extend_from_slice(&y);
    P384Verifying::from_sec1_bytes(&uncompressed)
        .map_err(|_| ProfileError::msg("invalid P-384 public key"))
}

pub fn allowed_algs() -> &'static [&'static str] {
    &["ES256", "ES384", "EdDSA"]
}
