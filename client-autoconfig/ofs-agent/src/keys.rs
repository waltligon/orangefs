use anyhow::{anyhow, Result};
use ofs_profile::b64;
use ofs_profile::jwk::{self, Jwk};
use p256::ecdsa::{signature::Signer, Signature, SigningKey};
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey, EncodePublicKey, LineEnding};
use sha2::{Digest, Sha256};
use std::path::Path;

pub struct DeviceKey {
    pub signing: SigningKey,
}

impl DeviceKey {
    pub fn generate() -> Self {
        Self {
            signing: SigningKey::random(&mut rand::thread_rng()),
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let pem = std::fs::read_to_string(path)?;
        let secret = p256::SecretKey::from_pkcs8_pem(&pem)
            .map_err(|e| anyhow!("device key: {e}"))?;
        Ok(Self {
            signing: SigningKey::from(secret),
        })
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let pem = self
            .signing
            .to_pkcs8_pem(LineEnding::LF)
            .map_err(|e| anyhow!("pkcs8: {e}"))?;
        std::fs::write(path, pem.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    pub fn jwk(&self) -> Jwk {
        jwk::p256_jwk(self.signing.verifying_key(), "device")
    }

    pub fn public_pem(&self) -> Result<String> {
        self.signing
            .verifying_key()
            .to_public_key_pem(LineEnding::LF)
            .map_err(|e| anyhow!("public pem: {e}"))
    }

    pub fn csr_pem(&self) -> Result<String> {
        let key_pem = self
            .signing
            .to_pkcs8_pem(LineEnding::LF)
            .map_err(|e| anyhow!("pkcs8: {e}"))?;
        let key = rcgen::KeyPair::from_pem(&key_pem).map_err(|e| anyhow!("rcgen key: {e}"))?;
        let mut params = rcgen::CertificateParams::new(vec!["device".into()])
            .map_err(|e| anyhow!("csr params: {e}"))?;
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "device");
        let csr = params
            .serialize_request(&key)
            .map_err(|e| anyhow!("csr: {e}"))?;
        csr.pem().map_err(|e| anyhow!("csr pem: {e}"))
    }

    pub fn dpop(&self, method: &str, url: &str, access_token: &str) -> Result<String> {
        let jwk = self.jwk();
        let header = serde_json::json!({
            "typ": "dpop+jwt",
            "alg": "ES256",
            "kid": "device",
            "jwk": {
                "kty": jwk.kty,
                "crv": jwk.crv,
                "x": jwk.x,
                "y": jwk.y
            }
        });
        let payload = serde_json::json!({
            "htm": method,
            "htu": url,
            "iat": ofs_profile::now_unix(),
            "jti": hex::encode(rand::random::<[u8; 12]>()),
            "ath": b64::encode(&Sha256::digest(access_token.as_bytes()))
        });
        let h = b64::encode(&serde_json::to_vec(&header)?);
        let p = b64::encode(&serde_json::to_vec(&payload)?);
        let input = format!("{h}.{p}");
        let sig: Signature = self.signing.sign(input.as_bytes());
        Ok(format!("{input}.{}", b64::encode(&sig.to_bytes())))
    }
}
