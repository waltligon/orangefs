use anyhow::{anyhow, Result};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DnType, IsCa, KeyPair,
    KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
};
use std::path::Path;
use std::time::{Duration, SystemTime};
use x509_parser::prelude::*;

pub struct Ca {
    pub cert_pem: String,
    key_pem: String,
}

impl Ca {
    pub fn load_or_create(cert_path: &Path, key_path: &Path) -> Result<Self> {
        if cert_path.exists() && key_path.exists() {
            return Ok(Self {
                cert_pem: std::fs::read_to_string(cert_path)?,
                key_pem: std::fs::read_to_string(key_path)?,
            });
        }
        if let Some(parent) = cert_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut params = CertificateParams::new(vec!["OrangeFS Enrollment CA".into()])?;
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params
            .distinguished_name
            .push(DnType::CommonName, "OrangeFS Enrollment CA");
        params
            .distinguished_name
            .push(DnType::OrganizationName, "OrangeFS");
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let cert = params.self_signed(&key)?;
        let cert_pem = cert.pem();
        let key_pem = key.serialize_pem();
        std::fs::write(cert_path, &cert_pem)?;
        std::fs::write(key_path, &key_pem)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(key_path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(Self { cert_pem, key_pem })
    }

    pub fn sign_csr(
        &self,
        csr_b64_or_pem: &str,
        username: &str,
        ttl_secs: u64,
    ) -> Result<(String, Vec<u8>)> {
        let pem = if csr_b64_or_pem.contains("BEGIN") {
            csr_b64_or_pem.to_string()
        } else {
            format!(
                "-----BEGIN CERTIFICATE REQUEST-----\n{csr_b64_or_pem}\n-----END CERTIFICATE REQUEST-----\n"
            )
        };
        let csr = CertificateSigningRequestParams::from_pem(&pem)
            .map_err(|e| anyhow!("CSR parse: {e}"))?;
        let spki = csr_spki(&pem)?;
        let mut params = csr.params.clone();
        params.distinguished_name = rcgen::DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, username);
        params
            .distinguished_name
            .push(DnType::OrganizationName, "OrangeFS");
        let now = SystemTime::now();
        params.not_before = now.into();
        params.not_after = (now + Duration::from_secs(ttl_secs)).into();
        params.is_ca = IsCa::NoCa;
        let issuer_key = KeyPair::from_pem(&self.key_pem)?;
        let issuer = rcgen::CertificateParams::from_ca_cert_pem(&self.cert_pem)?;
        let issuer_cert = issuer.self_signed(&issuer_key)?;
        let cert = params.signed_by(&csr.public_key, &issuer_cert, &issuer_key)?;
        Ok((cert.pem(), spki))
    }
}

fn csr_spki(pem: &str) -> Result<Vec<u8>> {
    let der = pem_block(pem, "CERTIFICATE REQUEST")?;
    let (_, csr) = X509CertificationRequest::from_der(&der)
        .map_err(|e| anyhow!("CSR DER: {e}"))?;
    Ok(csr.certification_request_info.subject_pki.raw.to_vec())
}

fn pem_block(pem: &str, label: &str) -> Result<Vec<u8>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let start = pem
        .find(&begin)
        .ok_or_else(|| anyhow!("PEM missing {label}"))?;
    let after = &pem[start + begin.len()..];
    let stop = after
        .find(&end)
        .ok_or_else(|| anyhow!("PEM unterminated {label}"))?;
    let b64: String = after[..stop].chars().filter(|c| !c.is_whitespace()).collect();
    Ok(base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        b64,
    )?)
}
