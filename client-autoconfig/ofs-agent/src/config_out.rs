use anyhow::Result;
use ofs_profile::schema::ClientProfile;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MountEntry {
    pub id: String,
    pub name: String,
    pub point: String,
    pub uri: String,
    pub root: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ManagedDiff {
    pub global_changed: bool,
    pub added: Vec<MountEntry>,
    pub removed: Vec<MountEntry>,
    pub modified: Vec<(MountEntry, MountEntry)>,
}

impl ManagedDiff {
    pub fn is_empty(&self) -> bool {
        !self.global_changed
            && self.added.is_empty()
            && self.removed.is_empty()
            && self.modified.is_empty()
    }
}

pub struct GeneratedConfig {
    pub windows: String,
    pub mac: String,
    pub mac_tab: String,
    pub linux_tab: String,
    pub mounts: Vec<MountEntry>,
}

/// Quote one Windows config token. The client parser treats a quote only
/// at the start of a token, so a whole token such as `label=My Data` is
/// quoted, never just the value. Callers must pass values through
/// `check_value` first: the parser has no escape for an embedded quote.
fn quote_win(s: &str) -> String {
    if s.chars().any(|c| c.is_whitespace()) || s.starts_with('\'') {
        format!("\"{s}\"")
    } else {
        s.to_string()
    }
}

fn quote_mac(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

pub fn generate(
    profile: &ClientProfile,
    entity_id: &str,
    username: &str,
    cert_dir: &Path,
    key_path: &Path,
    cert_path: &Path,
    ca_path: &Path,
    tab_path: &Path,
) -> GeneratedConfig {
    let host = entity_id
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let mut windows = String::new();
    windows.push_str(&format!(
        "# managed from signed profile {} seq {}\n",
        profile.profile_id, profile.seq
    ));
    windows.push_str("# user-mode, security-mode and cert-dir-prefix are global in the\n");
    windows.push_str("# current Windows client, so one managed organization is active.\n");
    windows.push_str("user-mode certificate\n");
    windows.push_str("security-mode certificate\n");
    windows.push_str("signing-alg ecdsa-p256-sha256\n");
    windows.push_str(&format!(
        "security-timeout {}\n",
        profile.security.credential_ttl_secs
    ));
    // The Windows client expands %USERNAME% and then loads cert-dir-prefix
    // as the certificate file itself. key-file is the matching key path.
    let win_cert_dir = format!(
        "{}\\%USERNAME%",
        cert_dir.display().to_string().trim_end_matches(['\\', '/'])
    );
    windows.push_str(&format!(
        "cert-dir-prefix {}\n",
        quote_win(&format!("{win_cert_dir}\\orangefs-cert.pem"))
    ));
    windows.push_str(&format!(
        "key-file {}\n",
        quote_win(&format!("{win_cert_dir}\\orangefs-cert-key.pem"))
    ));
    windows.push_str(&format!(
        "ca-file {}\n",
        quote_win(&ca_path.display().to_string())
    ));
    for mount in &profile.mounts {
        let server = profile
            .servers
            .iter()
            .find(|s| s.fs == mount.fs)
            .map(|s| s.uri.as_str())
            .unwrap_or("tcp://localhost:3334");
        let label = mount.label.clone().unwrap_or_else(|| mount.id.clone());
        let point = mount
            .windows
            .as_ref()
            .and_then(|w| w.drive.clone())
            .unwrap_or_else(|| {
                let dir = mount
                    .windows
                    .as_ref()
                    .and_then(|w| w.dir.clone())
                    .unwrap_or_else(|| label.clone());
                format!("C:\\Users\\%USERNAME%\\OrangeFS\\{dir}")
            });
        windows.push_str(&format!(
            "mount {} {} {} {} security-mode=certificate\n",
            quote_win(&point),
            quote_win(&format!("{server}/{}", mount.fs)),
            quote_win(&format!("root={}", mount.root)),
            quote_win(&format!("label={label}"))
        ));
    }

    let mut mac = String::new();
    mac.push_str(&format!(
        "# managed from signed profile {} seq {}\n",
        profile.profile_id, profile.seq
    ));
    mac.push_str("listen = 127.0.0.1:0\n");
    mac.push_str("mount_base = __HOME__/OrangeFS\n");
    mac.push_str(&format!("client_key = {}\n", quote_mac(&key_path.display().to_string())));
    mac.push_str(&format!(
        "client_cert = {}\n",
        quote_mac(&cert_path.display().to_string())
    ));
    mac.push_str("signing_alg = ecdsa-p256-sha256\n");
    mac.push_str(&format!(
        "cred_ttl = {}\n",
        profile.security.credential_ttl_secs
    ));
    mac.push_str(&format!("# lease username {username}\n"));

    let mut mac_tab = String::new();
    let mut linux_tab = String::new();
    let mut mounts = Vec::new();
    let linux_base = std::env::var("ORANGEFS_LINUX_MOUNT_BASE")
        .unwrap_or_else(|_| "/mnt/orangefs".to_string());
    for mount in &profile.mounts {
        let server = profile
            .servers
            .iter()
            .find(|s| s.fs == mount.fs)
            .map(|s| s.uri.as_str())
            .unwrap_or("tcp://localhost:3334");
        let name = mount
            .mac
            .as_ref()
            .and_then(|m| m.dir.clone())
            .unwrap_or_else(|| mount.id.clone());
        let local = format!("/{name}");
        let uri = format!("{server}/{}", mount.fs);
        mac_tab.push_str(&format!("{uri} {local} pvfs2 defaults 0 0
"));
        let linux_point = format!("{}/{name}", linux_base.trim_end_matches('/'));
        let opts = if mount.read_only { "ro" } else { "defaults" };
        linux_tab.push_str(&format!("{uri} {linux_point} pvfs2 {opts} 0 0
"));
        mac.push_str(&format!("
[export {name}]
"));
        mac.push_str("backend = orangefs
");
        mac.push_str(&format!(
            "tabfile = {}
",
            quote_mac(&tab_path.display().to_string())
        ));
        mac.push_str(&format!("fs = {local}
"));
        if mount.read_only {
            mac.push_str("read_only = true
");
        }
        let point = if cfg!(windows) {
            let label = mount.label.clone().unwrap_or_else(|| mount.id.clone());
            mount
                .windows
                .as_ref()
                .and_then(|w| w.drive.clone())
                .unwrap_or_else(|| {
                    let dir = mount
                        .windows
                        .as_ref()
                        .and_then(|w| w.dir.clone())
                        .unwrap_or_else(|| label.clone());
                    format!("C:\\Users\\%USERNAME%\\OrangeFS\\{dir}")
                })
        } else if cfg!(target_os = "macos") {
            local.clone()
        } else {
            linux_point
        };
        mounts.push(MountEntry {
            id: mount.id.clone(),
            name,
            point,
            uri,
            root: mount.root.clone(),
            read_only: mount.read_only,
        });
    }
    let _ = host;
    GeneratedConfig {
        windows,
        mac,
        mac_tab,
        linux_tab,
        mounts,
    }
}

/// Reject a profile-derived value that could break out of its config line
/// or token: control characters (newline injects new keywords), quotes
/// (the Windows parser has no escape), and empty values.
fn check_value(what: &str, v: &str) -> Result<()> {
    if v.is_empty() || v.chars().any(|c| c.is_control() || c == '"') {
        anyhow::bail!("profile field {what} contains characters not allowed in client configuration");
    }
    Ok(())
}

/// A value that must be a single whitespace-free token (tab file fields,
/// mac section names, file-system names).
fn check_token(what: &str, v: &str) -> Result<()> {
    check_value(what, v)?;
    if v.chars().any(|c| c.is_whitespace() || c == '[' || c == ']' || c == '#' || c == '=') {
        anyhow::bail!("profile field {what} must be a single token");
    }
    Ok(())
}

/// Validate every profile-derived value, then generate. The agent uses this
/// for anything it writes to disk. A signed profile from a federated
/// organization must not be able to inject keywords such as `include-dir`,
/// `debug-file` or `user-mode` into a configuration read by a SYSTEM service.
#[allow(clippy::too_many_arguments)]
pub fn generate_checked(
    profile: &ClientProfile,
    entity_id: &str,
    username: &str,
    cert_dir: &Path,
    key_path: &Path,
    cert_path: &Path,
    ca_path: &Path,
    tab_path: &Path,
) -> Result<GeneratedConfig> {
    check_value("profile_id", &profile.profile_id)?;
    check_token("username", username)?;
    for p in [cert_dir, key_path, cert_path, ca_path, tab_path] {
        check_value("path", &p.display().to_string())?;
    }
    for s in &profile.servers {
        check_token("servers.uri", &s.uri)?;
        check_token("servers.fs", &s.fs)?;
    }
    for m in &profile.mounts {
        check_token("mounts.id", &m.id)?;
        check_token("mounts.fs", &m.fs)?;
        check_token("mounts.root", &m.root)?;
        if let Some(l) = &m.label {
            check_value("mounts.label", l)?;
        }
        if let Some(w) = &m.windows {
            if let Some(d) = &w.drive {
                check_token("mounts.windows.drive", d)?;
            }
            if let Some(d) = &w.dir {
                check_value("mounts.windows.dir", d)?;
            }
        }
        if let Some(mc) = &m.mac {
            if let Some(d) = &mc.dir {
                check_token("mounts.mac.dir", d)?;
            }
        }
    }
    Ok(generate(
        profile, entity_id, username, cert_dir, key_path, cert_path, ca_path, tab_path,
    ))
}

/// Write the managed files. Each file is written to a temporary name and
/// renamed into place, so the client never parses a half-written file.
/// Returns true when the Windows managed file changed; callers restart the
/// shared client service only then.
fn global_lines(cfg_text: &str) -> Vec<&str> {
    cfg_text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("mount "))
        .collect()
}

/// Compute the mount delta between a previous mount table and a new one.
pub fn diff_mounts(
    prev_global: Option<&str>,
    new_global: &str,
    prev_mounts: &[MountEntry],
    new_mounts: &[MountEntry],
) -> ManagedDiff {
    let global_changed = match prev_global {
        None => true,
        Some(pg) => global_lines(pg) != global_lines(new_global),
    };
    let mut prev_map: std::collections::BTreeMap<&str, &MountEntry> =
        prev_mounts.iter().map(|m| (m.id.as_str(), m)).collect();
    let mut added = Vec::new();
    let mut modified = Vec::new();
    for nm in new_mounts {
        match prev_map.remove(nm.id.as_str()) {
            None => added.push(nm.clone()),
            Some(pm) if pm != nm => modified.push((pm.clone(), nm.clone())),
            Some(_) => {}
        }
    }
    let removed: Vec<MountEntry> = prev_map.into_values().cloned().collect();
    ManagedDiff {
        global_changed,
        added,
        removed,
        modified,
    }
}

pub fn write_managed(
    state_dir: &Path,
    entity_host: &str,
    generated: &GeneratedConfig,
) -> Result<ManagedDiff> {
    crate::protect::refuse_link(state_dir)?;
    let win_dir = state_dir.join("managed.d");
    std::fs::create_dir_all(&win_dir)?;
    crate::protect::refuse_link(&win_dir)?;
    let win = win_dir.join(format!("{entity_host}.cfg"));
    let prev_win = std::fs::read_to_string(&win).ok();
    let mounts_json_path = state_dir.join(format!("managed-{entity_host}.mounts.json"));
    let prev_mounts: Vec<MountEntry> = std::fs::read(&mounts_json_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();

    let diff = diff_mounts(
        prev_win.as_deref(),
        &generated.windows,
        &prev_mounts,
        &generated.mounts,
    );

    write_atomic(&win, generated.windows.as_bytes())?;
    let mac = state_dir.join(format!("managed-{entity_host}.conf"));
    write_atomic(&mac, generated.mac.as_bytes())?;
    let tab = state_dir.join(format!("managed-{entity_host}.tab"));
    write_atomic(&tab, generated.mac_tab.as_bytes())?;
    let ltab = state_dir.join(format!("managed-{entity_host}.linux.tab"));
    write_atomic(&ltab, generated.linux_tab.as_bytes())?;
    write_atomic(&mounts_json_path, &serde_json::to_vec_pretty(&generated.mounts)?)?;
    let delta_path = state_dir.join("mount-delta.json");
    write_atomic(&delta_path, &serde_json::to_vec_pretty(&diff)?)?;
    Ok(diff)
}

/// Replace `path` without following a link planted at that name.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    crate::protect::refuse_link(path)?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}
