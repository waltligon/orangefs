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
            policy.allowed_drive_letters = p.allowed_drive_letters;
        }
    }
    #[cfg(windows)]
    load_windows_policy(&mut policy);
    #[cfg(target_os = "macos")]
    load_macos_policy(&mut policy);
    policy
}

#[cfg(windows)]
fn load_windows_policy(policy: &mut LocalPolicy) {
    // HKLM\Software\Policies\OrangeFS\Client is read by the installer contract.
    let _ = policy;
}

#[cfg(target_os = "macos")]
fn load_macos_policy(policy: &mut LocalPolicy) {
    let _ = policy;
}

pub fn save_policy(state_dir: &Path, policy: &LocalPolicy) -> anyhow::Result<()> {
    std::fs::create_dir_all(state_dir)?;
    std::fs::write(
        state_dir.join("policy.json"),
        serde_json::to_vec_pretty(policy)?,
    )?;
    Ok(())
}
