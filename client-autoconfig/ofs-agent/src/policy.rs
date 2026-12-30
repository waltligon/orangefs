use ofs_profile::policy::LocalPolicy;
use std::path::Path;

pub fn load_policy(state_dir: &Path) -> LocalPolicy {
    let mut policy = LocalPolicy::default();
    if let Ok(v) = std::env::var("ORANGEFS_PROFILE_URL") {
        policy.profile_urls.push(v);
    }
    if let Ok(v) = std::env::var("ORANGEFS_TRUST_ANCHOR") {
        policy.trust_anchors.push(v);
    }
    if let Ok(v) = std::env::var("ORANGEFS_TRUST_ANCHOR_JWK_SHA256") {
        policy.trust_anchor_jwk_sha256.push(v);
    }
    if let Ok(v) = std::env::var("ORANGEFS_MIN_SECURITY_MODE") {
        policy.min_security_mode = v;
    }
    if let Ok(v) = std::env::var("ORANGEFS_AUTO_JOIN") {
        policy.auto_join = v == "1" || v.eq_ignore_ascii_case("true");
    }
    if let Ok(v) = std::env::var("ORANGEFS_ALLOW_USER_JOIN") {
        policy.allow_user_join = !(v == "0" || v.eq_ignore_ascii_case("false"));
    }
    let file = state_dir.join("policy.json");
    if let Ok(text) = std::fs::read_to_string(file) {
        if let Ok(p) = serde_json::from_str::<LocalPolicy>(&text) {
            merge(&mut policy, p);
        }
    }
    #[cfg(windows)]
    load_windows_policy(&mut policy);
    #[cfg(target_os = "macos")]
    load_macos_policy(&mut policy);
    policy
}

fn merge(policy: &mut LocalPolicy, p: LocalPolicy) {
    if !p.trust_anchors.is_empty() {
        policy.trust_anchors = p.trust_anchors;
    }
    if !p.trust_anchor_jwk_sha256.is_empty() {
        policy.trust_anchor_jwk_sha256 = p.trust_anchor_jwk_sha256;
    }
    if !p.profile_urls.is_empty() {
        policy.profile_urls = p.profile_urls;
    }
    if !p.min_security_mode.is_empty() {
        policy.min_security_mode = p.min_security_mode;
    }
    policy.auto_join = p.auto_join;
    policy.allow_user_join = p.allow_user_join;
    if !p.allowed_drive_letters.is_empty() {
        policy.allowed_drive_letters = p.allowed_drive_letters;
    }
}

#[cfg(windows)]
fn load_windows_policy(policy: &mut LocalPolicy) {
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_MULTI_SZ, RRF_RT_REG_SZ,
    };
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    let sub = wide(r"Software\Policies\OrangeFS\Client");
    unsafe {
        let mut buf = vec![0u16; 2048];
        let mut len = (buf.len() * 2) as u32;
        if RegGetValueW(
            HKEY_LOCAL_MACHINE,
            sub.as_ptr(),
            wide("MinSecurityMode").as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut _,
            &mut len,
        ) == 0
        {
            policy.min_security_mode = String::from_utf16_lossy(&buf)
                .trim_end_matches('\0')
                .to_string();
        }
        let mut dword = 0u32;
        let mut dlen = 4u32;
        if RegGetValueW(
            HKEY_LOCAL_MACHINE,
            sub.as_ptr(),
            wide("AutoJoin").as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut dword as *mut _ as *mut _,
            &mut dlen,
        ) == 0
        {
            policy.auto_join = dword != 0;
        }
        dlen = 4;
        if RegGetValueW(
            HKEY_LOCAL_MACHINE,
            sub.as_ptr(),
            wide("AllowUserJoin").as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut dword as *mut _ as *mut _,
            &mut dlen,
        ) == 0
        {
            policy.allow_user_join = dword != 0;
        }
        len = (buf.len() * 2) as u32;
        if RegGetValueW(
            HKEY_LOCAL_MACHINE,
            sub.as_ptr(),
            wide("ProfileUrls").as_ptr(),
            RRF_RT_REG_MULTI_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut _,
            &mut len,
        ) == 0
        {
            policy.profile_urls = multi_sz(&buf);
        }
        len = (buf.len() * 2) as u32;
        if RegGetValueW(
            HKEY_LOCAL_MACHINE,
            sub.as_ptr(),
            wide("TrustAnchors").as_ptr(),
            RRF_RT_REG_MULTI_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut _,
            &mut len,
        ) == 0
        {
            policy.trust_anchors = multi_sz(&buf);
        }
    }
}

#[cfg(windows)]
fn multi_sz(buf: &[u16]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    for &c in buf {
        if c == 0 {
            if cur.is_empty() {
                break;
            }
            out.push(String::from_utf16_lossy(&cur));
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn load_macos_policy(policy: &mut LocalPolicy) {
    // Managed preferences domain org.orangefs.client, including the
    // machine-level Managed Preferences copy delivered by MDM.
    for path in [
        "/Library/Managed Preferences/org.orangefs.client.plist",
        "/Library/Preferences/org.orangefs.client.plist",
    ] {
        if let Ok(text) = std::fs::read_to_string(path) {
            apply_plist_text(policy, &text);
        }
    }
    if let Ok(out) = std::process::Command::new("defaults")
        .args(["read", "/Library/Managed Preferences/org.orangefs.client"])
        .output()
    {
        if out.status.success() {
            apply_plist_text(policy, &String::from_utf8_lossy(&out.stdout));
        }
    }
}

#[cfg(target_os = "macos")]
fn apply_plist_text(policy: &mut LocalPolicy, text: &str) {
    if text.contains("MinSecurityMode") {
        if text.contains("pki") {
            policy.min_security_mode = "pki".into();
        }
    }
    if text.contains("AllowUserJoin") && text.contains("false") {
        policy.allow_user_join = false;
    }
    if text.contains("AutoJoin") && (text.contains("true") || text.contains("1")) {
        policy.auto_join = true;
    }
    for line in text.lines() {
        let line = line.trim().trim_matches(|c| c == '"' || c == ',' || c == ';');
        if line.starts_with("https://") {
            if line.contains("fed.") || line.contains("trust") {
                if !policy.trust_anchors.iter().any(|a| a == line) {
                    policy.trust_anchors.push(line.to_string());
                }
            } else if !policy.profile_urls.iter().any(|a| a == line) {
                policy.profile_urls.push(line.to_string());
            }
        }
        if line.starts_with("sha256:") {
            policy.trust_anchor_jwk_sha256.push(line.to_string());
        }
    }
}

pub fn save_policy(state_dir: &Path, policy: &LocalPolicy) -> anyhow::Result<()> {
    std::fs::create_dir_all(state_dir)?;
    std::fs::write(
        state_dir.join("policy.json"),
        serde_json::to_vec_pretty(policy)?,
    )?;
    Ok(())
}
