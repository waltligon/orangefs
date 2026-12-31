//! Tests for per-mount hot add/remove diffing and cross-platform apply hooks.

use ofs_agent::apply::apply_diff;
use ofs_agent::config_out::{generate_checked, write_managed};
use ofs_profile::schema::ClientProfile;
use std::path::Path;

fn sample_profile(ttl: u64, mount_ids: &[&str]) -> ClientProfile {
    let raw = include_str!("../../ofs-profile/testdata/profile-payload.json");
    let mut p: ClientProfile = serde_json::from_str(raw).unwrap();
    p.security.credential_ttl_secs = ttl;
    let tmpl = p.mounts[0].clone();
    p.mounts = mount_ids
        .iter()
        .map(|id| {
            let mut m = tmpl.clone();
            m.id = (*id).to_string();
            m.root = format!("/{id}");
            m.label = Some(format!("Lab {id}"));
            m.read_only = *id == "ro";
            if let Some(ref mut w) = m.windows {
                w.drive = None;
                w.dir = Some((*id).to_string());
            }
            if let Some(ref mut mc) = m.mac {
                mc.dir = Some((*id).to_string());
            }
            m
        })
        .collect();
    p
}

fn gen(dir: &Path, ttl: u64, ids: &[&str]) -> ofs_agent::config_out::GeneratedConfig {
    let p = sample_profile(ttl, ids);
    generate_checked(
        &p,
        "https://org.example.org",
        "alice",
        &dir.join("certs/org.example.org"),
        &dir.join("device.key"),
        &dir.join("certs/org.example.org/alice.pem"),
        &dir.join("ca-bundle.pem"),
        &dir.join("managed-org.example.org.tab"),
    )
    .unwrap()
}

#[test]
fn hot_add_remove_modify_and_global_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let log_path = dir.join("actions.log");
    let helper_path = dir.join("helper.sh");
    std::fs::write(
        &helper_path,
        format!("#!/bin/sh\necho \"$*\" >> \"{}\"\n", log_path.display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&helper_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::env::set_var("ORANGEFS_MOUNT_HELPER", &helper_path);
    std::env::remove_var("ORANGEFS_AGENT_NO_RESTART");

    // 1. Initial write -> global_changed = true -> restart
    let d1 = write_managed(dir, "org.example.org", &gen(dir, 3600, &["data"])).unwrap();
    assert!(d1.global_changed);
    assert_eq!(d1.added.len(), 1);
    assert_eq!(d1.added[0].id, "data");
    apply_diff(dir, &d1);

    // 2. Hot-add "scratch" -> global_changed = false -> ONLY add, NO restart
    let d2 = write_managed(dir, "org.example.org", &gen(dir, 3600, &["data", "scratch"])).unwrap();
    assert!(!d2.global_changed);
    assert_eq!(d2.added.len(), 1);
    assert_eq!(d2.added[0].id, "scratch");
    assert!(d2.removed.is_empty());
    apply_diff(dir, &d2);

    // 3. Hot-remove "data" -> global_changed = false -> ONLY remove, NO restart
    let d3 = write_managed(dir, "org.example.org", &gen(dir, 3600, &["scratch"])).unwrap();
    assert!(!d3.global_changed);
    assert!(d3.added.is_empty());
    assert_eq!(d3.removed.len(), 1);
    assert_eq!(d3.removed[0].id, "data");
    apply_diff(dir, &d3);

    // 4. No-op re-apply -> is_empty() == true -> reload-creds ONLY
    let d4 = write_managed(dir, "org.example.org", &gen(dir, 3600, &["scratch"])).unwrap();
    assert!(d4.is_empty());
    apply_diff(dir, &d4);

    // 5. Global setting changed (credential_ttl_secs 3600 -> 1800) -> global_changed = true -> restart
    let d5 = write_managed(dir, "org.example.org", &gen(dir, 1800, &["scratch"])).unwrap();
    assert!(d5.global_changed);
    apply_diff(dir, &d5);

    let log = std::fs::read_to_string(&log_path).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 5, "actions: {lines:?}");
    assert_eq!(lines[0], "restart");
    assert!(lines[1].starts_with("add scratch scratch "), "got: {}", lines[1]);
    assert!(lines[2].starts_with("remove data data "), "got: {}", lines[2]);
    assert_eq!(lines[3], "reload-creds");
    assert_eq!(lines[4], "restart");

    assert!(dir.join("managed-org.example.org.linux.tab").exists());
    assert!(dir.join("mount-delta.json").exists());

    std::env::remove_var("ORANGEFS_MOUNT_HELPER");
}
