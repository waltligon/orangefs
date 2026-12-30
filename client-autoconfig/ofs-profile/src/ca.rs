use crate::error::{ProfileError, Result};
use crate::jwk::sha256_prefixed;
use base64::Engine;
use x509_parser::prelude::*;

pub fn verify_ca_bundle(pem_bytes: &[u8], expected: &[String]) -> Result<Vec<String>> {
    if expected.is_empty() {
        return Err(ProfileError::msg("ca_bundle_sha256 must not be empty"));
    }
    let ders = pem_certificates(pem_bytes)?;
    if ders.is_empty() {
        return Err(ProfileError::msg("CA bundle contains no certificates"));
    }
    let mut hashes = Vec::new();
    for der in ders {
        let (_, cert) = X509Certificate::from_der(&der)
            .map_err(|e| ProfileError::msg(format!("CA certificate parse: {e}")))?;
        let is_ca = cert
            .basic_constraints()
            .ok()
            .flatten()
            .map(|bc| bc.value.ca)
            .unwrap_or(false);
        if !is_ca {
            return Err(ProfileError::msg(
                "CA bundle contains a certificate that is not a CA",
            ));
        }
        hashes.push(sha256_prefixed(&der));
    }
    for h in &hashes {
        if !expected.iter().any(|e| hashes_equal(e, h)) {
            return Err(ProfileError::msg(format!(
                "CA certificate hash {h} is not listed in ca_bundle_sha256"
            )));
        }
    }
    Ok(hashes)
}

fn pem_certificates(pem_bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
    let text = std::str::from_utf8(pem_bytes)
        .map_err(|_| ProfileError::msg("CA bundle is not UTF-8 PEM"))?;
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("-----BEGIN CERTIFICATE-----") {
        let after = &rest[start + "-----BEGIN CERTIFICATE-----".len()..];
        let end = after
            .find("-----END CERTIFICATE-----")
            .ok_or_else(|| ProfileError::msg("unterminated CERTIFICATE PEM"))?;
        let b64: String = after[..end].chars().filter(|c| !c.is_whitespace()).collect();
        let der = base64::engine::general_purpose::STANDARD
            .decode(b64.as_bytes())
            .map_err(|e| ProfileError::msg(format!("CA PEM base64: {e}")))?;
        out.push(der);
        rest = &after[end + "-----END CERTIFICATE-----".len()..];
    }
    Ok(out)
}

fn hashes_equal(a: &str, b: &str) -> bool {
    normalize_hash(a) == normalize_hash(b)
}

fn normalize_hash(s: &str) -> String {
    s.trim()
        .trim_start_matches("sha256:")
        .to_ascii_lowercase()
}
