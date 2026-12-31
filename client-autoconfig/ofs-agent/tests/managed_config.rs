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

use ofs_agent::config_out::{generate_checked, write_managed, GeneratedConfig};
use ofs_agent::join::{host_of, safe_file_name};

fn profile_with(edit: impl FnOnce(&mut serde_json::Value)) -> ClientProfile {
    let mut v: serde_json::Value =
        serde_json::from_str(include_str!("../../ofs-profile/testdata/profile-payload.json")).unwrap();
    edit(&mut v);
    serde_json::from_value(v).unwrap()
}

fn checked(p: &ClientProfile) -> anyhow::Result<GeneratedConfig> {
    generate_checked(
        p,
        "https://fs.org-b.example",
        "f7dimjpxwwr7",
        Path::new(r"C:\ProgramData\OrangeFS\certs\fs.org-b.example"),
        Path::new(r"C:\ProgramData\OrangeFS\device.key"),
        Path::new(r"C:\ProgramData\OrangeFS\certs\fs.org-b.example\u.pem"),
        Path::new(r"C:\ProgramData\OrangeFS\ca-bundle.pem"),
        Path::new(r"C:\ProgramData\OrangeFS\managed.tab"),
    )
}

#[test]
fn profile_fields_cannot_inject_config_lines() {
    let cases: Vec<Box<dyn Fn(&mut serde_json::Value)>> = vec![
        Box::new(|v| v["mounts"][0]["label"] = "x\ninclude-dir C:\\Users\\Public".into()),
        Box::new(|v| v["mounts"][0]["label"] = "x\" debug-file=C:\\Windows\\x".into()),
        Box::new(|v| v["mounts"][0]["fs"] = "scratch\nuser-mode list".into()),
        Box::new(|v| v["mounts"][0]["root"] = "/a b".into()),
        Box::new(|v| v["profile_id"] = "id\nkek-file C:\\x".into()),
        Box::new(|v| v["servers"][0]["uri"] = "tcp://meta1.fs.org-b.example:3334/\ndebug-stderr".into()),
        Box::new(|v| v["mounts"][0]["mac"]["dir"] = "S]\n[export x".into()),
    ];
    for edit in cases {
        let p = profile_with(|v| edit(v));
        assert!(checked(&p).is_err(), "unsafe profile was accepted");
    }
}

#[test]
fn label_with_space_is_one_quoted_token() {
    let p = profile_with(|v| v["mounts"][0]["label"] = "Scratch Data".into());
    let g = checked(&p).unwrap();
    assert!(g.windows.contains("\"label=Scratch Data\""), "{}", g.windows);
    assert!(!g.windows.contains("label=\"Scratch"));
}

#[test]
fn entity_and_lease_names_cannot_leave_the_state_dir() {
    assert_eq!(host_of("https://fs.org-b.example/"), "fs.org-b.example");
    let h = host_of("https://..\\..\\Windows");
    assert!(!h.contains('\\') && !h.contains("..") && !h.starts_with('.'), "{h}");
    assert!(safe_file_name("f7dimjpxwwr7", "u").is_ok());
    for bad in ["", "..", "../x", "a\\b", "a/b", ".hidden", "a b", "x:y"] {
        assert!(safe_file_name(bad, "u").is_err(), "{bad}");
    }
}

#[cfg(unix)]
#[test]
fn managed_write_refuses_a_planted_link() {
    let base = std::env::temp_dir().join(format!("ofs-managed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("elsewhere")).unwrap();
    std::os::unix::fs::symlink(base.join("elsewhere"), base.join("managed.d")).unwrap();
    let g = checked(&profile_with(|_| {})).unwrap();
    assert!(write_managed(&base, "fs.org-b.example", &g).is_err());
    std::fs::remove_file(base.join("managed.d")).unwrap();
    assert!(write_managed(&base, "fs.org-b.example", &g).unwrap().global_changed);
    assert!(write_managed(&base, "fs.org-b.example", &g).unwrap().is_empty(), "unchanged write must not ask for a restart");
    let _ = std::fs::remove_dir_all(&base);
}
