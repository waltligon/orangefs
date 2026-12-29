use ofs_agent::config_out::generate;
use ofs_profile::schema::ClientProfile;
use std::path::Path;

fn sample_profile() -> ClientProfile {
    serde_json::from_str(include_str!("../../ofs-profile/testdata/profile-payload.json")).unwrap()
}

#[test]
fn windows_config_matches_security_branch_keywords() {
    let p = sample_profile();
    let g = generate(
        &p,
        "https://fs.org-b.example",
        "f7dimjpxwwr7",
        Path::new(r"C:\ProgramData\OrangeFS\certs\fs.org-b.example"),
        Path::new(r"C:\ProgramData\OrangeFS\device.key"),
        Path::new(r"C:\ProgramData\OrangeFS\certs\fs.org-b.example\orangefs-cert.pem"),
        Path::new(r"C:\ProgramData\OrangeFS\ca-bundle.pem"),
        Path::new(r"C:\ProgramData\OrangeFS\managed.tab"),
    );
    assert!(g.windows.contains("user-mode certificate"));
    assert!(g.windows.contains("security-mode certificate"));
    assert!(g.windows.contains("security-mode=certificate"));
    assert!(!g.windows.contains("security-mode=cert\n"));
    assert!(g.windows.contains("%USERNAME%"));
    assert!(g.windows.contains("orangefs-cert.pem"));
    assert!(g.windows.contains("orangefs-cert-key.pem"));
    assert!(g.windows.contains(
        r"cert-dir-prefix C:\ProgramData\OrangeFS\certs\fs.org-b.example\%USERNAME%\orangefs-cert.pem"
    ));
    assert!(g.windows.contains("ca-file"));
    assert!(!g.windows.contains("BEGIN PRIVATE KEY"));
}

#[test]
fn windows_quotes_paths_that_contain_spaces() {
    let p = sample_profile();
    let g = generate(
        &p,
        "https://fs.org-b.example",
        "f7dimjpxwwr7",
        Path::new(r"C:\Program Files\OrangeFS\certs\org"),
        Path::new(r"C:\Program Files\OrangeFS\device.key"),
        Path::new(r"C:\Program Files\OrangeFS\cert.pem"),
        Path::new(r"C:\Program Files\OrangeFS\ca-bundle.pem"),
        Path::new(r"C:\Program Files\OrangeFS\managed.tab"),
    );
    assert!(g.windows.contains("cert-dir-prefix \"C:\\Program Files\\OrangeFS\\certs\\org\\%USERNAME%\\orangefs-cert.pem\""));
    assert!(g.windows.contains("ca-file \"C:\\Program Files\\OrangeFS\\ca-bundle.pem\""));
}

#[test]
fn mac_config_uses_accepted_keys_and_a_tabfile_endpoint() {
    let p = sample_profile();
    let g = generate(
        &p,
        "https://fs.org-b.example",
        "f7dimjpxwwr7",
        Path::new("/Library/Application Support/OrangeFS/certs"),
        Path::new("/Library/Application Support/OrangeFS/device.key"),
        Path::new("/Library/Application Support/OrangeFS/certs/cert.pem"),
        Path::new("/Library/Application Support/OrangeFS/ca-bundle.pem"),
        Path::new("/Library/Application Support/OrangeFS/managed-fs.org-b.example.tab"),
    );
    assert!(g.mac.contains("client_cert ="));
    assert!(g.mac.contains("client_key ="));
    assert!(g.mac.contains("tabfile ="));
    assert!(!g.mac.contains("security_mode"));
    assert!(!g.mac.contains("root ="));
    assert!(g.mac_tab.contains("tcp://meta1.fs.org-b.example:3334/scratch"));
    assert!(g.mac.contains("\"/Library/Application Support/OrangeFS/device.key\""));
}
