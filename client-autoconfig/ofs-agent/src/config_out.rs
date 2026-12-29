use anyhow::Result;
use ofs_profile::schema::ClientProfile;
use std::path::{Path, PathBuf};

pub struct GeneratedConfig {
    pub windows: String,
    pub mac: String,
}

pub fn generate(
    profile: &ClientProfile,
    entity_id: &str,
    username: &str,
    cert_dir: &Path,
    key_path: &Path,
    cert_path: &Path,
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
    windows.push_str("user-mode certificate\n");
    windows.push_str(&format!(
        "cert-dir-prefix {}\n",
        cert_dir.display()
    ));
    windows.push_str("security-mode certificate\n");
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
            "mount {point} {server}/{} root={} label={} security-mode=cert\n",
            mount.fs, mount.root, label
        ));
    }

    let mut mac = String::new();
    mac.push_str(&format!(
        "# managed from signed profile {} seq {}\n",
        profile.profile_id, profile.seq
    ));
    mac.push_str("listen = 127.0.0.1:0\n");
    mac.push_str("mount_base = __HOME__/OrangeFS\n");
    mac.push_str("security_mode = certificate\n");
    mac.push_str(&format!("client_key = {}\n", key_path.display()));
    mac.push_str(&format!("client_cert = {}\n", cert_path.display()));
    mac.push_str(&format!("cred_ttl = {}\n", profile.security.credential_ttl_secs));
    mac.push_str(&format!("# lease username {username}\n"));
    for mount in &profile.mounts {
        let name = mount
            .mac
            .as_ref()
            .and_then(|m| m.dir.clone())
            .unwrap_or_else(|| mount.id.clone());
        mac.push_str(&format!("\n[export {name}]\n"));
        mac.push_str("backend = orangefs\n");
        mac.push_str(&format!("fs = {}\n", mount.fs));
        mac.push_str(&format!("root = {}\n", mount.root));
        if mount.read_only {
            mac.push_str("read_only = true\n");
        }
    }
    let _ = host;
    GeneratedConfig { windows, mac }
}

pub fn write_managed(
    state_dir: &Path,
    entity_host: &str,
    generated: &GeneratedConfig,
) -> Result<(PathBuf, PathBuf)> {
    let win_dir = state_dir.join("managed.d");
    std::fs::create_dir_all(&win_dir)?;
    let win = win_dir.join(format!("{entity_host}.cfg"));
    std::fs::write(&win, &generated.windows)?;
    let mac = state_dir.join(format!("managed-{entity_host}.conf"));
    std::fs::write(&mac, &generated.mac)?;
    Ok((win, mac))
}
