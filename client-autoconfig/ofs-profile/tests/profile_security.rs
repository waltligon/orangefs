use ofs_profile::http::MapFetcher;
use ofs_profile::oidf::Fetcher;
use ofs_profile::jwk::{thumbprint, JwkSet};
use ofs_profile::jws::{self, SigningKey, ENTITY_TYP, JWKS_TYP, PROFILE_TYP};
use ofs_profile::policy::LocalPolicy;
use ofs_profile::seq::SeqStore;
use ofs_profile::verify::{verify_join, VerifyRequest};
use ofs_profile::{now_unix, ClientProfile};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, PKCS_ECDSA_P256_SHA256,
};
use serde_json::json;

fn ca_pem() -> (String, String) {
    let mut params = CertificateParams::new(vec!["ofs-ca".into()]).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(DnType::CommonName, "ofs-test-ca");
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let cert = params.self_signed(&key).unwrap();
    let der = cert.der();
    let hash = ofs_profile::jwk::sha256_prefixed(der);
    (cert.pem(), hash)
}

struct Fixture {
    fetcher: MapFetcher,
    policy: LocalPolicy,
    profile_key: SigningKey,
    entity: String,
    anchor: String,
    ca_hash: String,
    ca_pem: String,
}

fn publish(seq: u64, mutate: impl FnOnce(&mut serde_json::Value)) -> Fixture {
    let now = now_unix();
    let entity = "https://fs.org-b.example".to_string();
    let anchor = "https://fed.example-federation.org".to_string();
    let anchor_key = SigningKey::generate_es256();
    let entity_key = SigningKey::generate_es256();
    let profile_key = SigningKey::generate_es256();
    let (ca_pem, ca_hash) = ca_pem();

    let anchor_jwks = JwkSet {
        keys: vec![anchor_key.to_jwk("anchor-1")],
    };
    let entity_jwks = JwkSet {
        keys: vec![entity_key.to_jwk("entity-1")],
    };
    let profile_jwks = JwkSet {
        keys: vec![profile_key.to_jwk("prof-1")],
    };

    let anchor_stmt = json!({
        "iss": anchor,
        "sub": anchor,
        "iat": now - 10,
        "exp": now + 86400,
        "jwks": anchor_jwks,
        "metadata": {
            "federation_entity": {
                "federation_fetch_endpoint": format!("{anchor}/fetch")
            }
        }
    });
    let entity_stmt = json!({
        "iss": entity,
        "sub": entity,
        "iat": now - 10,
        "exp": now + 86400,
        "jwks": entity_jwks,
        "authority_hints": [anchor],
        "metadata": {
            "orangefs_file_system": {
                "client_profile_uri": format!("{entity}/orangefs/profile.jwt"),
                "profile_signing_jwks_uri": format!("{entity}/orangefs/profile-jwks.jwt"),
                "enrollment_endpoint": "https://enroll.fs.org-b.example/v1",
                "file_system_names": ["scratch"],
                "organization_name": "Organization B Research Storage",
                "allowed_server_names": []
            }
        },
        "trust_marks": [{
            "trust_mark_type": "https://fed.example-federation.org/tm/shared-hpc",
            "trust_mark": "unused"
        }]
    });
    let subordinate = json!({
        "iss": anchor,
        "sub": entity,
        "iat": now - 10,
        "exp": now + 86400,
        "jwks": entity_jwks
    });
    let jwks_payload = json!({
        "iss": entity,
        "jwks": profile_jwks
    });
    let mut profile = json!({
        "iss": entity,
        "profile_id": "fs.org-b.example/main",
        "seq": seq,
        "iat": now - 10,
        "exp": now + 86400,
        "prev_hash": "sha256:00",
        "min_client_version": "2.11.0",
        "organization_name": "Organization B Research Storage",
        "servers": [
            { "uri": "tcp://meta1.fs.org-b.example:3334", "fs": "scratch", "fs_id": 1944989574 }
        ],
        "transport": { "mode": "open-lan" },
        "security": {
            "mode": "pki",
            "crypto_profile": "modern",
            "client_key_alg": "ecdsa-p256-sha256",
            "credential_ttl_secs": 300,
            "cert_ttl_secs": 28800,
            "agent_cert_ttl_secs": 900,
            "ca_bundle_sha256": [ca_hash]
        },
        "ca_bundle_uri": format!("{entity}/orangefs/ca-bundle.pem"),
        "identity": {
            "uid_authority": "lease",
            "uid_pool": [500000, 999999],
            "internal_issuers": ["https://login.org-b.example"]
        },
        "mounts": [
            { "id": "scratch", "fs": "scratch", "root": "/", "label": "Scratch",
              "windows": { "drive": "S:" }, "mac": { "dir": "Scratch" } }
        ],
        "encryption": [],
        "revocation": { "feeds": [], "ssf_stream": null }
    });
    mutate(&mut profile);

    let fetcher = MapFetcher::new();
    fetcher.insert(
        format!("{anchor}/.well-known/openid-federation"),
        jws::sign(&anchor_key, "anchor-1", ENTITY_TYP, &anchor_stmt).unwrap(),
    );
    fetcher.insert(
        format!("{entity}/.well-known/openid-federation"),
        jws::sign(&entity_key, "entity-1", ENTITY_TYP, &entity_stmt).unwrap(),
    );
    fetcher.insert(
        format!("{anchor}/fetch?sub=https%3A%2F%2Ffs.org-b.example"),
        jws::sign(&anchor_key, "anchor-1", ENTITY_TYP, &subordinate).unwrap(),
    );
    fetcher.insert(
        format!("{entity}/.well-known/orangefs-client"),
        serde_json::to_vec(&json!({"entity_id": entity})).unwrap(),
    );
    fetcher.insert(
        format!("{entity}/orangefs/profile-jwks.jwt"),
        jws::sign(&entity_key, "entity-1", JWKS_TYP, &jwks_payload).unwrap(),
    );
    fetcher.insert(
        format!("{entity}/orangefs/profile.jwt"),
        jws::sign(&profile_key, "prof-1", PROFILE_TYP, &profile).unwrap(),
    );
    fetcher.insert(format!("{entity}/orangefs/ca-bundle.pem"), ca_pem.clone());

    let policy = LocalPolicy {
        trust_anchors: vec![anchor.clone()],
        min_security_mode: "pki".into(),
        allow_user_join: true,
        ..LocalPolicy::default()
    };
    Fixture {
        fetcher,
        policy,
        profile_key,
        entity,
        anchor,
        ca_hash,
        ca_pem,
    }
}

fn verify(fx: &Fixture, store: &mut SeqStore) -> ofs_profile::Result<ofs_profile::VerifiedProfile> {
    verify_join(
        &fx.fetcher,
        VerifyRequest {
            join_url: &fx.entity,
            policy: &fx.policy,
            seq_store: store,
            now: now_unix(),
            client_version: "2.11.0",
            pin: None,
        },
    )
}

#[test]
fn verifies_federated_profile() {
    let fx = publish(42, |_| {});
    let mut store = SeqStore::default();
    let v = verify(&fx, &mut store).expect("verify");
    assert_eq!(v.profile.seq, 42);
    assert_eq!(v.organization_name, "Organization B Research Storage");
    assert_eq!(v.trust_anchor, fx.anchor);
    assert_eq!(store.pins["fs.org-b.example/main"].highest_seq, 42);
}

#[test]
fn rejects_tampered_profile() {
    let fx = publish(1, |_| {});
    let url = format!("{}/orangefs/profile.jwt", fx.entity);
    let mut token = String::from_utf8(fx.fetcher.get(&url).unwrap()).unwrap();
    token.replace_range(token.len() - 4.., "AAAA");
    fx.fetcher.insert(url, token);
    let mut store = SeqStore::default();
    let err = verify(&fx, &mut store).unwrap_err().to_string();
    assert!(err.contains("signature") || err.contains("JWS") || err.contains("failed"), "{err}");
}

#[test]
fn rejects_alg_none() {
    let fx = publish(1, |_| {});
    let header = ofs_profile::b64::encode(br#"{"alg":"none","kid":"prof-1","typ":"orangefs-client-profile+jwt"}"#);
    let payload = ofs_profile::b64::encode(br#"{"iss":"https://fs.org-b.example"}"#);
    fx.fetcher.insert(
        format!("{}/orangefs/profile.jwt", fx.entity),
        format!("{header}.{payload}."),
    );
    let mut store = SeqStore::default();
    assert!(verify(&fx, &mut store).is_err());
}

#[test]
fn rejects_wrong_typ() {
    let fx = publish(1, |_| {});
    // Re-sign with the right key but the wrong typ: fetch original payload by verifying is hard,
    // so publish a fresh token with typ entity-statement.
    let now = now_unix();
    let payload = json!({"iss": fx.entity, "profile_id": "x", "seq": 1, "iat": now, "exp": now+10});
    let token = jws::sign(&fx.profile_key, "prof-1", ENTITY_TYP, &payload).unwrap();
    fx.fetcher
        .insert(format!("{}/orangefs/profile.jwt", fx.entity), token);
    let mut store = SeqStore::default();
    let err = verify(&fx, &mut store).unwrap_err().to_string();
    assert!(err.contains("typ"), "{err}");
}

#[test]
fn rejects_rollback_seq() {
    let fx = publish(5, |_| {});
    let mut store = SeqStore::default();
    verify(&fx, &mut store).unwrap();
    let fx2 = publish(4, |_| {});
    // seq store is keyed by profile_id; a lower seq must fail even with a valid signature
    // Re-publish seq 4 onto the first fixture's fetcher by verifying against a new fixture
    // that shares the store after seq 5 was recorded. Use the second fixture's documents
    // but the store already has seq 5 for the same profile_id.
    let err = verify(&fx2, &mut store).unwrap_err().to_string();
    assert!(err.contains("lower") || err.contains("seq"), "{err}");
}

#[test]
fn rejects_expired_profile() {
    let fx = publish(1, |p| {
        p["iat"] = json!(now_unix() - 1000);
        p["exp"] = json!(now_unix() - 10);
    });
    let mut store = SeqStore::default();
    let err = verify(&fx, &mut store).unwrap_err().to_string();
    assert!(err.contains("expired"), "{err}");
}

#[test]
fn rejects_iss_mismatch() {
    let fx = publish(1, |p| {
        p["iss"] = json!("https://evil.example");
    });
    let mut store = SeqStore::default();
    let err = verify(&fx, &mut store).unwrap_err().to_string();
    assert!(err.contains("iss"), "{err}");
}

#[test]
fn rejects_unknown_security_mode() {
    let fx = publish(1, |p| {
        p["security"]["mode"] = json!("compat");
    });
    let mut store = SeqStore::default();
    let err = verify(&fx, &mut store).unwrap_err().to_string();
    assert!(err.contains("unknown security.mode"), "{err}");
}

#[test]
fn rejects_security_downgrade() {
    let fx = publish(1, |p| {
        p["security"]["mode"] = json!("key");
    });
    let mut store = SeqStore::default();
    let err = verify(&fx, &mut store).unwrap_err().to_string();
    assert!(err.contains("MinSecurityMode") || err.contains("key-mode"), "{err}");
}

#[test]
fn rejects_mount_escape() {
    let fx = publish(1, |p| {
        p["mounts"][0]["root"] = json!("/projects/../../etc");
    });
    let mut store = SeqStore::default();
    let err = verify(&fx, &mut store).unwrap_err().to_string();
    assert!(err.contains(".."), "{err}");
}

#[test]
fn rejects_foreign_server() {
    let fx = publish(1, |p| {
        p["servers"][0]["uri"] = json!("tcp://evil.example:3334");
    });
    let mut store = SeqStore::default();
    let err = verify(&fx, &mut store).unwrap_err().to_string();
    assert!(err.contains("entity domain") || err.contains("server host"), "{err}");
}

#[test]
fn rejects_ca_hash_mismatch() {
    let fx = publish(1, |p| {
        p["security"]["ca_bundle_sha256"] = json!(["sha256:deadbeef"]);
    });
    let mut store = SeqStore::default();
    let err = verify(&fx, &mut store).unwrap_err().to_string();
    assert!(err.contains("ca_bundle") || err.contains("hash"), "{err}");
}

#[test]
fn rejects_missing_trust_anchor() {
    let fx = publish(1, |_| {});
    let mut policy = fx.policy.clone();
    policy.trust_anchors.clear();
    let mut store = SeqStore::default();
    let err = verify_join(
        &fx.fetcher,
        VerifyRequest {
            join_url: &fx.entity,
            policy: &policy,
            seq_store: &mut store,
            now: now_unix(),
            client_version: "2.11.0",
            pin: None,
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("trust anchor") || err.contains("pin"), "{err}");
}

#[test]
fn well_known_pointer_resolves() {
    let fx = publish(7, |_| {});
    let mut store = SeqStore::default();
    let v = verify_join(
        &fx.fetcher,
        VerifyRequest {
            join_url: &fx.entity,
            policy: &fx.policy,
            seq_store: &mut store,
            now: now_unix(),
            client_version: "2.11.0",
            pin: None,
        },
    )
    .unwrap();
    assert_eq!(v.profile.seq, 7);
}

#[test]
fn profile_schema_round_trip() {
    let raw = include_str!("../testdata/profile-payload.json");
    let p: ClientProfile = serde_json::from_str(raw).unwrap();
    assert_eq!(p.profile_id, "fs.org-b.example/main");
    assert_eq!(p.security.mode, "pki");
}

#[test]
fn jwk_thumbprint_is_stable() {
    let key = SigningKey::generate_es256();
    let jwk = key.to_jwk("k");
    let a = thumbprint(&jwk).unwrap();
    let b = thumbprint(&jwk).unwrap();
    assert_eq!(a, b);
    assert!(a.starts_with("sha256:"));
}

#[test]
fn lifetime_over_30_days_rejected() {
    let fx = publish(1, |p| {
        let now = now_unix();
        p["iat"] = json!(now);
        p["exp"] = json!(now + 40 * 24 * 3600);
    });
    let mut store = SeqStore::default();
    let err = verify(&fx, &mut store).unwrap_err().to_string();
    assert!(err.contains("30 days"), "{err}");
}

// silence unused warnings in fixture fields used by later assertions
#[allow(dead_code)]
fn _use(fx: &Fixture) {
    let _ = (&fx.ca_hash, &fx.ca_pem);
}
