#![cfg(unix)]
use ofs_agent::protect::harden_state_tree;
use std::os::unix::fs::{symlink, PermissionsExt};

#[test]
fn harden_removes_planted_links_and_tightens_private_dirs() {
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("victim"), b"keep").unwrap();
    std::fs::create_dir_all(r.join("users/u1")).unwrap();
    std::fs::create_dir_all(r.join("certs/h/acct")).unwrap();
    std::fs::write(r.join("certs/h/acct/orangefs-cert-key.pem"), b"k").unwrap();
    std::fs::set_permissions(r.join("users/u1"), std::fs::Permissions::from_mode(0o777)).unwrap();
    symlink(outside.path(), r.join("managed.d")).unwrap();
    symlink(outside.path().join("victim"), r.join("users/u1/state.json")).unwrap();
    let removed = harden_state_tree(r).unwrap();
    assert_eq!(removed.len(), 2, "{removed:?}");
    assert!(!r.join("managed.d").exists());
    assert!(std::fs::symlink_metadata(r.join("users/u1/state.json")).is_err());
    assert_eq!(std::fs::read(outside.path().join("victim")).unwrap(), b"keep");
    let mode = |p: &str| std::fs::metadata(r.join(p)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode("users/u1"), 0o700);
    assert_eq!(mode("certs/h/acct/orangefs-cert-key.pem"), 0o600);
}

#[test]
fn harden_refuses_a_linked_root() {
    let base = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    let root = base.path().join("state");
    symlink(target.path(), &root).unwrap();
    assert!(harden_state_tree(&root).is_err());
}
