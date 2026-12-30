use crate::config::EnrollConfig;
use anyhow::Result;
use ofs_profile::jwk::JwkSet;
use ofs_profile::jws::{self, SigningKey, ENTITY_TYP, JWKS_TYP, PROFILE_TYP};
use serde_json::json;
use std::path::Path;

pub struct Published {
    pub seq: u64,
    pub prev_hash: String,
}

pub fn publish(cfg: &EnrollConfig, ca_pem: &str, profile_src: &serde_json::Value) -> Result<Published> {
    let dir = cfg.data_dir.join("www");
    std::fs::create_dir_all(dir.join("orangefs"))?;
    std::fs::create_dir_all(dir.join(".well-known"))?;

    let key_path = cfg.data_dir.join("profile-signing.pem");
    let kid_path = cfg.data_dir.join("profile-kid");
    let (key, kid) = load_or_create_profile_key(&key_path, &kid_path)?;
    let entity_key_path = cfg.data_dir.join("entity-signing.pem");
    let entity_kid_path = cfg.data_dir.join("entity-kid");
    let (entity_key, entity_kid) = load_or_create_profile_key(&entity_key_path, &entity_kid_path)?;

    let seq_path = cfg.data_dir.join("profile-seq");
    let prev_hash_path = cfg.data_dir.join("profile-prev-hash");
    let seq = std::fs::read_to_string(&seq_path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
        + 1;
    let prev_hash = std::fs::read_to_string(&prev_hash_path).unwrap_or_else(|_| "sha256:00".into());

    let now = ofs_profile::now_unix();
    let mut profile = profile_src.clone();
    if let Some(obj) = profile.as_object_mut() {
        obj.insert("iss".into(), json!(cfg.entity_id));
        obj.insert("profile_id".into(), json!(cfg.profile_id));
        obj.insert("seq".into(), json!(seq));
        obj.insert("iat".into(), json!(now));
        obj.insert("exp".into(), json!(now + cfg.profile_ttl_secs));
        obj.insert("prev_hash".into(), json!(prev_hash.trim()));
        obj.insert("organization_name".into(), json!(cfg.organization_name));
        let der = pem_der(ca_pem)?;
        let hash = ofs_profile::jwk::sha256_prefixed(&der);
        if let Some(sec) = obj.get_mut("security").and_then(|s| s.as_object_mut()) {
            sec.insert("ca_bundle_sha256".into(), json!([hash]));
        }
        obj.insert(
            "ca_bundle_uri".into(),
            json!(format!("{}/orangefs/ca-bundle.pem", cfg.entity_id.trim_end_matches('/'))),
        );
    }

    let profile_jwt = jws::sign(&key, &kid, PROFILE_TYP, &profile)?;
    let payload_hash = ofs_profile::jwk::sha256_prefixed(&serde_json::to_vec(&profile)?);
    std::fs::write(dir.join("orangefs/profile.jwt"), &profile_jwt)?;
    std::fs::write(dir.join("orangefs/ca-bundle.pem"), ca_pem)?;

    let jwks = JwkSet {
        keys: vec![key.to_jwk(&kid)],
    };
    let jwks_payload = json!({ "iss": cfg.entity_id, "jwks": jwks });
    // Self-signed so a pinned non-federated join can verify the JWKS with
    // the pinned profile key. Federated clients also accept this JWKS.
    let jwks_jwt = jws::sign(&key, &kid, JWKS_TYP, &jwks_payload)?;
    std::fs::write(dir.join("orangefs/profile-jwks.jwt"), jwks_jwt)?;

    let entity_jwks = JwkSet {
        keys: vec![entity_key.to_jwk(&entity_kid)],
    };
    let mut entity_stmt = json!({
        "iss": cfg.entity_id,
        "sub": cfg.entity_id,
        "iat": now,
        "exp": now + cfg.profile_ttl_secs,
        "jwks": entity_jwks,
        "metadata": {
            "orangefs_file_system": {
                "client_profile_uri": format!("{}/orangefs/profile.jwt", cfg.entity_id.trim_end_matches('/')),
                "profile_signing_jwks_uri": format!("{}/orangefs/profile-jwks.jwt", cfg.entity_id.trim_end_matches('/')),
                "enrollment_endpoint": cfg.enrollment_audience,
                "file_system_names": profile.get("servers").and_then(|s| s.as_array()).map(|a| {
                    a.iter().filter_map(|e| e.get("fs").and_then(|v| v.as_str()).map(|s| s.to_string())).collect::<Vec<_>>()
                }).unwrap_or_default(),
                "organization_name": cfg.organization_name,
                "allowed_server_names": ["localhost", "127.0.0.1"]
            },
            "federation_entity": {
                "federation_fetch_endpoint": format!("{}/fetch", cfg.entity_id.trim_end_matches('/'))
            }
        }
    });
    if let Some(anchor) = &cfg.trust_anchor_id {
        entity_stmt
            .as_object_mut()
            .unwrap()
            .insert("authority_hints".into(), json!([anchor]));
    }
    let entity_jwt = jws::sign(&entity_key, &entity_kid, ENTITY_TYP, &entity_stmt)?;
    std::fs::write(dir.join(".well-known/openid-federation"), entity_jwt)?;
    std::fs::write(
        dir.join(".well-known/orangefs-client"),
        serde_json::to_vec_pretty(&json!({"entity_id": cfg.entity_id}))?,
    )?;

    std::fs::write(&seq_path, seq.to_string())?;
    std::fs::write(&prev_hash_path, &payload_hash)?;
    Ok(Published {
        seq,
        prev_hash: payload_hash,
    })
}

fn load_or_create_profile_key(key_path: &Path, kid_path: &Path) -> Result<(SigningKey, String)> {
    if key_path.exists() && kid_path.exists() {
        let pem = std::fs::read_to_string(key_path)?;
        let kid = std::fs::read_to_string(kid_path)?.trim().to_string();
        return Ok((SigningKey::from_es256_pkcs8_pem(&pem)?, kid));
    }
    let key = SigningKey::generate_es256();
    let kid = format!("prof-{}", &hex::encode(rand::random::<[u8; 4]>()));
    std::fs::write(key_path, key.to_pkcs8_pem()?)?;
    std::fs::write(kid_path, &kid)?;
    Ok((key, kid))
}

fn pem_der(pem: &str) -> Result<Vec<u8>> {
    let start = pem
        .find("-----BEGIN CERTIFICATE-----")
        .ok_or_else(|| anyhow::anyhow!("CA PEM missing"))?;
    let after = &pem[start + "-----BEGIN CERTIFICATE-----".len()..];
    let end = after
        .find("-----END CERTIFICATE-----")
        .ok_or_else(|| anyhow::anyhow!("CA PEM unterminated"))?;
    let b64: String = after[..end].chars().filter(|c| !c.is_whitespace()).collect();
    Ok(base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        b64,
    )?)
}
