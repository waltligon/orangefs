//! Windows file-system protections: junction refusal, atomic writes, the
//! DPAPI wrap, and (elevated only) state-tree hardening and the device key.
//! Set OFS_EXPECT_ADMIN=1 when running elevated.
#![cfg(windows)]

use ofs_agent::config_out::{write_atomic, write_managed, GeneratedConfig};
use ofs_agent::protect::{dpapi_protect, dpapi_unprotect, harden_state_tree, refuse_link};
use std::path::Path;
use std::process::Command;

fn junction(link: &Path, target: &Path) {
    let out = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .unwrap();
    assert!(out.status.success(), "mklink /J: {}", String::from_utf8_lossy(&out.stderr));
}

fn elevated() -> bool {
    std::env::var("OFS_EXPECT_ADMIN").as_deref() == Ok("1")
}

fn sample() -> GeneratedConfig {
    GeneratedConfig {
        windows: "# managed\n".into(),
        mac: "# m\n".into(),
        mac_tab: String::new(),
        linux_tab: String::new(),
        mounts: Vec::new(),
    }
}

#[test]
fn junctions_are_refused_and_not_followed() {
    let base = tempfile::tempdir().unwrap();
    let outside = base.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let state = base.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    junction(&state.join("managed.d"), &outside);
    assert!(refuse_link(&state.join("managed.d")).is_err());
    assert!(write_managed(&state, "fs.org-b.example", &sample()).is_err());
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "write followed the junction");
    // A junction in place of a file being replaced is not followed either.
    std::fs::remove_dir(state.join("managed.d")).unwrap();
    junction(&state.join("ca-bundle.pem"), &outside);
    let _ = write_atomic(&state.join("ca-bundle.pem"), b"x");
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "atomic write followed the junction");
}

#[test]
fn atomic_write_replaces_content() {
    let base = tempfile::tempdir().unwrap();
    let f = base.path().join("a.cfg");
    write_atomic(&f, b"one").unwrap();
    write_atomic(&f, b"two").unwrap();
    assert_eq!(std::fs::read(&f).unwrap(), b"two");
    assert_eq!(std::fs::read_dir(base.path()).unwrap().count(), 1, "temp file left behind");
}

#[test]
fn dpapi_round_trip_and_tamper() {
    let secret = b"-----BEGIN PRIVATE KEY-----\ntest\n-----END PRIVATE KEY-----\n";
    let blob = dpapi_protect(secret).unwrap();
    assert!(!blob.windows(secret.len()).any(|w| w == secret), "blob holds plaintext");
    assert_eq!(dpapi_unprotect(&blob).unwrap(), secret);
    let mut bad = blob.clone();
    let n = bad.len();
    bad[n - 5] ^= 0xff;
    assert!(dpapi_unprotect(&bad).is_err(), "tampered blob accepted");
}

#[test]
fn harden_state_tree_removes_junctions_without_following() {
    let base = tempfile::tempdir().unwrap();
    let outside = base.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("keep.txt"), b"keep").unwrap();
    let root = base.path().join("OrangeFS");
    std::fs::create_dir_all(root.join("certs").join("fs.example")).unwrap();
    junction(&root.join("certs").join("fs.example").join("planted"), &outside);
    let r = harden_state_tree(&root);
    if elevated() {
        let removed = r.unwrap();
        assert!(removed.iter().any(|p| p.ends_with("planted")), "{removed:?}");
        assert!(!root.join("certs").join("fs.example").join("planted").exists());
        // Root DACL: protected, Users read-only.
        let out = Command::new("icacls").arg(&root).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        eprintln!("{text}");
        assert!(text.contains("Users:(OI)(CI)(RX)"), "Users should have read and traverse only: {text}");
    } else {
        // Without elevation the owner cannot be set to Administrators.
        assert!(r.is_err(), "hardening succeeded without elevation");
    }
    assert_eq!(std::fs::read(outside.join("keep.txt")).unwrap(), b"keep", "junction target touched");
}

#[test]
fn device_key_is_kept_only_wrapped() {
    if !elevated() {
        eprintln!("skipped: needs elevation (ACL owner Administrators)");
        return;
    }
    let base = tempfile::tempdir().unwrap();
    let path = base.path().join("users").join("S-1-5-21-test").join("device.key");
    let key = ofs_agent::keys::DeviceKey::generate();
    key.save(&path).unwrap();
    assert!(!path.exists(), "plaintext device key written");
    assert!(ofs_agent::keys::DeviceKey::exists(&path));
    let again = ofs_agent::keys::DeviceKey::load(&path).unwrap();
    assert_eq!(again.pem().unwrap(), key.pem().unwrap());
}
