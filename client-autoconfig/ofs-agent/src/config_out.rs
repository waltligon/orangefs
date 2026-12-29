use anyhow::Result;
use ofs_profile::schema::ClientProfile;
use std::path::{Path, PathBuf};

pub struct GeneratedConfig {
    pub windows: String,
    pub mac: String,
    pub mac_tab: String,
}

fn quote_win(s: &str) -> String {
    if s.chars().any(|c| c.is_whitespace()) {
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
            "mount {} {}/{} root={} label={} security-mode=certificate\n",
            quote_win(&point),
            server,
            mount.fs,
            mount.root,
            quote_win(&label)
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
        mac_tab.push_str(&format!(
            "{server}/{} {local} pvfs2 defaults 0 0\n",
            mount.fs
        ));
        mac.push_str(&format!("\n[export {name}]\n"));
        mac.push_str("backend = orangefs\n");
        mac.push_str(&format!(
            "tabfile = {}\n",
            quote_mac(&tab_path.display().to_string())
        ));
        mac.push_str(&format!("fs = {local}\n"));
        if mount.read_only {
            mac.push_str("read_only = true\n");
        }
    }
    let _ = host;
    GeneratedConfig {
        windows,
        mac,
        mac_tab,
    }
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
    let tab = state_dir.join(format!("managed-{entity_host}.tab"));
    std::fs::write(&tab, &generated.mac_tab)?;
    Ok((win, mac))
}
