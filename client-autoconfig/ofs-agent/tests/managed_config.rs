use ofs_agent::config_out::generate;
use ofs_profile::schema::ClientProfile;
use std::path::Path;

fn sample_profile() -> ClientProfile {
    serde_json::from_str(include_str!("../../ofs-profile/testdata/profile-payload.json")).unwrap()
}

#[test]
fn windows_managed_config_uses_certificate_mode_and_managed_mounts() {
    let p = sample_profile();
    let g = generate(
        &p,
        "https://fs.org-b.example",
        "f7dimjpxwwr7",
        Path::new(r"C:\ProgramData\OrangeFS\certs\fs.org-b.example"),
        Path::new(r"C:\ProgramData\OrangeFS\device.key"),
        Path::new(r"C:\ProgramData\OrangeFS\certs\fs.org-b.example\f7dimjpxwwr7.pem"),
    );
    assert!(g.windows.contains("user-mode certificate"));
    assert!(g.windows.contains("cert-dir-prefix"));
    assert!(g.windows.contains("security-mode=cert"));
    assert!(g.windows.contains("tcp://meta1.fs.org-b.example:3334/scratch"));
    assert!(!g.windows.contains("BEGIN PRIVATE KEY"));
}

#[test]
fn mac_managed_config_names_cert_and_export() {
    let p = sample_profile();
    let g = generate(
        &p,
        "https://fs.org-b.example",
        "f7dimjpxwwr7",
        Path::new("/Library/Application Support/OrangeFS/certs"),
        Path::new("/Library/Application Support/OrangeFS/device.key"),
        Path::new("/Library/Application Support/OrangeFS/certs/f7dimjpxwwr7.pem"),
    );
    assert!(g.mac.contains("security_mode = certificate"));
    assert!(g.mac.contains("client_cert ="));
    assert!(g.mac.contains("[export Scratch]"));
    assert!(g.mac.contains("cred_ttl = 300"));
}
