use ofs_profile::policy::{apply_profile_policy, confine_root, LocalPolicy};
use ofs_profile::schema::ClientProfile;

fn profile() -> ClientProfile {
    serde_json::from_str(include_str!("../testdata/profile-payload.json")).unwrap()
}

#[test]
fn refuses_parent_directory_mount_roots() {
    assert!(confine_root("/projects/../etc").is_err());
    assert!(confine_root("relative").is_err());
    assert!(confine_root("/projects/eureka").is_ok());
}

#[test]
fn refuses_security_downgrade_below_policy() {
    let mut p = profile();
    p.security.mode = "key".into();
    let policy = LocalPolicy {
        min_security_mode: "pki".into(),
        ..LocalPolicy::default()
    };
    let err = apply_profile_policy(&p, "https://fs.org-b.example", &policy, &[])
        .unwrap_err()
        .to_string();
    assert!(err.contains("MinSecurityMode") || err.contains("key-mode"), "{err}");
}

#[test]
fn refuses_none_mode_and_long_certificates() {
    let mut p = profile();
    p.security.mode = "none".into();
    let policy = LocalPolicy::default();
    assert!(apply_profile_policy(&p, "https://fs.org-b.example", &policy, &[]).is_err());
    let mut p = profile();
    p.security.cert_ttl_secs = 90000;
    assert!(apply_profile_policy(&p, "https://fs.org-b.example", &policy, &[]).is_err());
}

#[test]
fn refuses_foreign_server_hosts() {
    let mut p = profile();
    p.servers[0].uri = "tcp://files.other-org.example:3334".into();
    let policy = LocalPolicy::default();
    let err = apply_profile_policy(&p, "https://fs.org-b.example", &policy, &[])
        .unwrap_err()
        .to_string();
    assert!(err.contains("entity domain") || err.contains("server host"), "{err}");
}
